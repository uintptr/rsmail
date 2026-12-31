//! What a sync asks of an IMAP server. The [`MailStore`] trait keeps the sync logic
//! independent of the network, so tests can run it against an in-memory fake.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{Read, Write};
use std::str::FromStr;
use std::time::Duration;

use imap::extensions::idle::{SetReadTimeout, WaitOutcome};
use imap::types::{Flag, UnsolicitedResponse};
use imap_proto::types::{
    BodyContentCommon, BodyContentSinglePart, BodyParams, BodyStructure, ContentEncoding,
    MessageSection, NameAttribute, SectionPath,
};
use rusqlite::types::{FromSql, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use serde::Serialize;
use thiserror::Error;

use crate::mail::{ImapStream, MailError};
use crate::mime;

/// What every summary fetch asks for. `BODY.PEEK` reads without marking messages as seen.
const SUMMARY_QUERY: &str = "(UID FLAGS INTERNALDATE RFC822.SIZE BODYSTRUCTURE BODY.PEEK[HEADER])";

/// The special purpose of a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The inbox.
    Inbox,
    /// Unsent drafts.
    Drafts,
    /// Copies of sent mail.
    Sent,
    /// Archived mail.
    Archive,
    /// Every message (Gmail's All Mail).
    All,
    /// Starred or flagged mail.
    Flagged,
    /// Spam.
    Junk,
    /// Deleted mail.
    Trash,
}

/// Lower-case folder names that mark a role on servers without SPECIAL-USE attributes.
const ROLE_NAMES: &[(Role, &[&str])] = &[
    (Role::Drafts, &["drafts", "draft"]),
    (
        Role::Sent,
        &["sent", "sent mail", "sent items", "sent messages"],
    ),
    (Role::Archive, &["archive", "archives"]),
    (
        Role::Junk,
        &["junk", "spam", "junk e-mail", "junk email", "bulk mail"],
    ),
    (
        Role::Trash,
        &["trash", "deleted items", "deleted messages", "bin"],
    ),
];

impl Role {
    /// The name stored in the database and sent to the browser.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Drafts => "drafts",
            Self::Sent => "sent",
            Self::Archive => "archive",
            Self::All => "all",
            Self::Flagged => "flagged",
            Self::Junk => "junk",
            Self::Trash => "trash",
        }
    }

    fn from_attribute(attribute: &NameAttribute<'_>) -> Option<Self> {
        match attribute {
            NameAttribute::Drafts => Some(Self::Drafts),
            NameAttribute::Sent => Some(Self::Sent),
            NameAttribute::Archive => Some(Self::Archive),
            NameAttribute::All => Some(Self::All),
            NameAttribute::Flagged => Some(Self::Flagged),
            NameAttribute::Junk => Some(Self::Junk),
            NameAttribute::Trash => Some(Self::Trash),
            _ => None,
        }
    }
}

impl ToSql for Role {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.as_str()))
    }
}

/// Message flags, as a bit set stored in one integer column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Flags(u8);

impl Flags {
    /// `\Seen`: the message was read.
    pub const SEEN: Self = Self(1);
    /// `\Flagged`: starred.
    pub const FLAGGED: Self = Self(2);
    /// `\Answered`: replied to.
    pub const ANSWERED: Self = Self(4);
    /// `\Draft`.
    pub const DRAFT: Self = Self(8);

    /// Converts the flags of an IMAP response. Flags rsmail does not track are ignored.
    pub fn from_imap(flags: &[Flag<'_>]) -> Self {
        flags.iter().fold(Self::default(), |set, flag| match flag {
            Flag::Seen => set | Self::SEEN,
            Flag::Flagged => set | Self::FLAGGED,
            Flag::Answered => set | Self::ANSWERED,
            Flag::Draft => set | Self::DRAFT,
            _ => set,
        })
    }

    /// Whether every flag of `other` is set.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// The flags as an IMAP list for STORE, e.g. `(\Seen \Flagged)`.
    fn imap_list(self) -> String {
        let names = [
            (Self::SEEN, "\\Seen"),
            (Self::FLAGGED, "\\Flagged"),
            (Self::ANSWERED, "\\Answered"),
            (Self::DRAFT, "\\Draft"),
        ];
        let set: Vec<&str> = names
            .iter()
            .filter(|(flag, _)| self.contains(*flag))
            .map(|(_, name)| *name)
            .collect();
        format!("({})", set.join(" "))
    }

    /// The flags as the `imap` crate names them, for APPEND.
    fn to_imap(self) -> Vec<Flag<'static>> {
        [
            (Self::SEEN, Flag::Seen),
            (Self::FLAGGED, Flag::Flagged),
            (Self::ANSWERED, Flag::Answered),
            (Self::DRAFT, Flag::Draft),
        ]
        .into_iter()
        .filter(|(flag, _)| self.contains(*flag))
        .map(|(_, name)| name)
        .collect()
    }

    /// Sets or clears the flags of `other`.
    #[cfg(test)]
    pub fn set(&mut self, other: Self, on: bool) {
        if on {
            self.0 |= other.0;
        } else {
            self.0 &= !other.0;
        }
    }
}

// `|` on two flag sets gives their union, like Python's `set | set`.
impl std::ops::BitOr for Flags {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl ToSql for Flags {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.0))
    }
}

impl FromSql for Flags {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        u8::column_result(value).map(Self)
    }
}

/// A folder as the server lists it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteFolder {
    /// The name as the server spells it (modified UTF-7), used in commands.
    pub name: String,
    /// Separator between levels of the hierarchy, such as `/` or `.`.
    pub delimiter: Option<String>,
    /// The folder's special purpose, if any.
    pub role: Option<Role>,
    /// Whether the server says so itself (SPECIAL-USE; the inbox always counts), rather than
    /// the folder's name.
    pub marked: bool,
}

impl RemoteFolder {
    /// What the server puts between the folder and one inside it; `None` if there can be none.
    pub fn delimiter(&self) -> Option<&str> {
        self.delimiter
            .as_deref()
            .filter(|delimiter| !delimiter.is_empty())
    }

    /// The levels of the folder's name, outermost first, still encoded.
    pub fn segments(&self) -> Vec<&str> {
        match self.delimiter() {
            Some(delimiter) => self.name.split(delimiter).collect(),
            None => vec![self.name.as_str()],
        }
    }
}

/// What a server's folders are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FolderKind {
    /// They hold their messages: a deleted folder takes them with it.
    #[default]
    Folder,
    /// The same, on a server that cannot take single messages out of one: a message that
    /// moves away stays behind as well, marked `\Deleted`. It has neither MOVE nor UIDPLUS.
    Sticky,
    /// Labels on messages that are kept elsewhere (Gmail's All Mail).
    Label,
}

/// The state of a folder, from STATUS or when it is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FolderStatus {
    /// Changes when the server renumbers the folder's UIDs; stored UIDs are then invalid.
    pub uid_validity: u32,
    /// The UID the next new message will get, if the server says.
    pub uid_next: Option<u32>,
    /// How many messages the folder holds.
    pub messages: u32,
    /// How many are unread. Only STATUS reports it.
    pub unseen: Option<u32>,
    /// Grows with every change in the folder, flags included. Only on servers with
    /// CONDSTORE.
    pub highest_modseq: Option<u64>,
}

/// How much of its storage allowance a mailbox uses, as its server reports it (QUOTA).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Quota {
    /// Bytes in use.
    pub used: u64,
    /// Bytes allowed; never 0.
    pub limit: u64,
}

impl Quota {
    /// Reads the STORAGE resource out of a GETQUOTAROOT answer. Its numbers count units of
    /// 1024 bytes.
    ///
    /// # Returns
    ///
    /// The first quota root's storage, or `None` when no root limits storage (a limit of
    /// 0 would mean nothing can be stored, which no real mailbox has).
    fn from_quota_root(response: &imap::types::QuotaRootResponse) -> Option<Self> {
        response
            .quotas()
            .iter()
            .flat_map(|quota| &quota.resources)
            .find(|resource| {
                resource.name == imap::types::QuotaResourceName::Storage && resource.limit > 0
            })
            .map(|storage| Self {
                used: storage.usage.saturating_mul(1024),
                limit: storage.limit.saturating_mul(1024),
            })
    }
}

/// How a wait for changes ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The server reported a change in the folder.
    Changed,
    /// Nothing happened before the timeout.
    TimedOut,
    /// The server cannot report changes (no IDLE); the caller has to poll.
    Unsupported,
}

/// An IMAP body section number, such as `1.2`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Section {
    /// The body of a message that is not multipart (`TEXT`).
    Text,
    /// A numbered part of a multipart message.
    Part(Vec<u32>),
}

impl Section {
    fn path(&self) -> SectionPath {
        match self {
            Self::Text => SectionPath::Full(MessageSection::Text),
            Self::Part(numbers) => SectionPath::Part(numbers.clone(), None),
        }
    }
}

// `Display` gives the IMAP spelling, used in commands and stored in the database.
impl fmt::Display for Section {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text => formatter.write_str("TEXT"),
            Self::Part(numbers) => {
                for (index, number) in numbers.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(".")?;
                    }
                    write!(formatter, "{number}")?;
                }
                Ok(())
            }
        }
    }
}

/// A section number that is not `TEXT` or dotted part numbers.
#[derive(Debug, Error)]
#[error("not an IMAP section: {0:?}")]
pub struct BadSection(String);

// The reverse of `Display`: reads a section back from the database or a URL.
impl FromStr for Section {
    type Err = BadSection;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text == "TEXT" {
            return Ok(Self::Text);
        }
        text.split('.')
            .map(|number| number.parse::<u32>().ok().filter(|number| *number > 0))
            .collect::<Option<Vec<u32>>>()
            .map(Self::Part)
            .ok_or_else(|| BadSection(text.to_owned()))
    }
}

/// A leaf of a message's MIME tree, from its BODYSTRUCTURE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// Where the part's content is.
    pub section: Section,
    /// Lower-case MIME type, such as `text/plain`.
    pub mime_type: String,
    /// The charset parameter, for text parts.
    pub charset: Option<String>,
    /// Lower-case Content-Transfer-Encoding, such as `base64`.
    pub encoding: String,
    /// The file name, decoded.
    pub filename: Option<String>,
    /// The Content-ID, without its angle brackets: HTML shows the part as `cid:<id>`.
    pub content_id: Option<String>,
    /// Whether the part is an attachment rather than a candidate for the message body.
    pub attachment: bool,
    /// Size of the encoded content in bytes.
    pub size: u32,
}

/// What a sync needs to know about a message before downloading its body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    /// The message's UID in the open folder.
    pub uid: u32,
    /// Its flags.
    pub flags: Flags,
    /// When the server received it, as Unix time.
    pub internal_date: Option<i64>,
    /// Size of the whole message in bytes.
    pub size: u32,
    /// The raw header block.
    pub header: Vec<u8>,
    /// The leaves of its MIME tree, in order.
    pub parts: Vec<Part>,
}

/// For each UID, the content of each requested section, in request order; `None` where
/// the server sent nothing.
pub type SectionContents = HashMap<u32, Vec<Option<Vec<u8>>>>;

/// The server operations a sync uses. One store is one logged-in IMAP session with at most
/// one folder open.
pub trait MailStore {
    /// Lists the folders that can be opened.
    ///
    /// # Errors
    ///
    /// Returns the IMAP failure.
    fn folders(&mut self) -> Result<Vec<RemoteFolder>, MailError>;

    /// Reads a folder's counters without opening it, to tell whether it changed.
    ///
    /// # Errors
    ///
    /// Returns `MailError::FolderUnavailable` if the server refuses, and other IMAP
    /// failures.
    fn status(&mut self, folder: &str) -> Result<FolderStatus, MailError>;

    /// Opens `folder` read-only.
    ///
    /// # Errors
    ///
    /// Returns `MailError::FolderUnavailable` if the server refuses to open the folder,
    /// e.g. because it was deleted meanwhile, and other IMAP failures.
    fn examine(&mut self, folder: &str) -> Result<FolderStatus, MailError>;

    /// The flags of the open folder's messages with UIDs from 1 to `upto`. A stored message
    /// missing from the answer was expunged.
    ///
    /// # Errors
    ///
    /// Returns the IMAP failure.
    fn flags(&mut self, upto: u32) -> Result<Vec<(u32, Flags)>, MailError>;

    /// Like [`MailStore::flags`], but only messages changed after mod-sequence `since`
    /// (CONDSTORE). Expunged messages are not reported.
    ///
    /// # Errors
    ///
    /// Returns the IMAP failure.
    fn changed_flags(&mut self, upto: u32, since: u64) -> Result<Vec<(u32, Flags)>, MailError>;

    /// The UIDs above `after` in the open folder, ascending.
    ///
    /// # Errors
    ///
    /// Returns the IMAP failure.
    fn uids_after(&mut self, after: u32) -> Result<Vec<u32>, MailError>;

    /// Whether the open folder holds a message that is not marked `\Deleted`, as those are
    /// that moved out of a [`FolderKind::Sticky`] folder.
    ///
    /// # Errors
    ///
    /// Returns the IMAP failure.
    fn holds_mail(&mut self) -> Result<bool, MailError>;

    /// What the server's folders are.
    fn folder_kind(&self) -> FolderKind;

    /// Headers, flags and MIME structure of the messages `uids`. Messages that were
    /// expunged meanwhile are missing from the answer.
    ///
    /// # Errors
    ///
    /// Returns the IMAP failure.
    fn summaries(&mut self, uids: &[u32]) -> Result<Vec<Summary>, MailError>;

    /// The still-encoded content of `sections` of each message in `uids`, in the order of
    /// `sections`. A section the server did not send is `None`.
    ///
    /// # Errors
    ///
    /// Returns the IMAP failure.
    fn sections(
        &mut self,
        uids: &[u32],
        sections: &[Section],
    ) -> Result<SectionContents, MailError>;

    /// Sets (`on`) or clears `flags` on messages `uids` of `folder`. Like every write, it
    /// leaves the store's open folder read-only again.
    ///
    /// # Errors
    ///
    /// Returns `MailError::FolderUnavailable` if the server refuses to open the folder, and
    /// other IMAP failures.
    fn set_flags(
        &mut self,
        folder: &str,
        uids: &[u32],
        flags: Flags,
        on: bool,
    ) -> Result<(), MailError>;

    /// Moves messages `uids` of `folder` to the folder `to`, where they get new UIDs.
    ///
    /// # Errors
    ///
    /// Returns `MailError::FolderUnavailable` if the server refuses to open the folder, and
    /// other IMAP failures (e.g. an unknown target).
    fn move_messages(&mut self, folder: &str, uids: &[u32], to: &str) -> Result<(), MailError>;

    /// Deletes messages `uids` of `folder` for good: flags them `\Deleted` and expunges
    /// them, only them, where the server can (UIDPLUS).
    ///
    /// # Errors
    ///
    /// Returns `MailError::FolderUnavailable` if the server refuses to open the folder, and
    /// other IMAP failures.
    fn delete_messages(&mut self, folder: &str, uids: &[u32]) -> Result<(), MailError>;

    /// Adds a message to `folder` with `flags`: a sent message to Sent, a draft to Drafts.
    ///
    /// # Arguments
    ///
    /// * `folder` - The folder's name on the server
    /// * `content` - The whole message, header and body, with CRLF line ends
    /// * `flags` - Flags the new message gets
    ///
    /// # Errors
    ///
    /// Returns the IMAP failure, e.g. an unknown folder.
    fn append(&mut self, folder: &str, content: &[u8], flags: Flags) -> Result<(), MailError>;

    /// The UIDs of the messages of `folder` whose Message-ID is `message_id` (given
    /// without angle brackets). Opens the folder read-only.
    ///
    /// # Errors
    ///
    /// Returns `MailError::FolderUnavailable` if the server refuses to open the folder, and
    /// other IMAP failures.
    fn find_message_id(&mut self, folder: &str, message_id: &str) -> Result<Vec<u32>, MailError>;

    /// Creates a folder.
    ///
    /// # Arguments
    ///
    /// * `folder` - Its whole name as the server spells it, with the folders it is in
    ///
    /// # Errors
    ///
    /// Returns `MailError::FolderRefused` if the server refuses, and other IMAP failures.
    fn create_folder(&mut self, folder: &str) -> Result<(), MailError>;

    /// Renames the folder `from` to `to`, both whole names, which can also move it into
    /// another folder. The folders inside it follow.
    ///
    /// # Errors
    ///
    /// Returns `MailError::FolderRefused` if the server refuses, and other IMAP failures.
    fn rename_folder(&mut self, from: &str, to: &str) -> Result<(), MailError>;

    /// Deletes a folder, and with it the messages it still holds. The folders inside it
    /// stay.
    ///
    /// # Errors
    ///
    /// Returns `MailError::FolderRefused` if the server refuses, and other IMAP failures.
    fn delete_folder(&mut self, folder: &str) -> Result<(), MailError>;

    /// Adds `folder` to the server's list of subscribed folders, or (`on` is false) takes
    /// it off. rsmail shows every folder, but some mail apps show only those on the list. A
    /// server that will not is ignored.
    ///
    /// # Errors
    ///
    /// Returns other IMAP failures, such as a dropped connection.
    fn set_subscribed(&mut self, folder: &str, on: bool) -> Result<(), MailError>;

    /// Waits until the server reports a change in `folder` (IDLE), at most `timeout`.
    ///
    /// # Errors
    ///
    /// Returns the IMAP failure, also when the connection drops while waiting.
    fn wait_for_change(&mut self, folder: &str, timeout: Duration) -> Result<Change, MailError>;

    /// How much of its storage allowance the mailbox uses: the quota of the inbox.
    ///
    /// # Returns
    ///
    /// `None` when the server has no QUOTA extension, sets no storage limit, or will not
    /// say.
    ///
    /// # Errors
    ///
    /// Returns other IMAP failures, such as a dropped connection.
    fn quota(&mut self) -> Result<Option<Quota>, MailError>;

    /// Ends the session politely.
    ///
    /// # Errors
    ///
    /// Returns the IMAP failure.
    fn logout(&mut self) -> Result<(), MailError>;
}

/// Turns a refusal to open or inspect a folder into `MailError::FolderUnavailable`.
fn unavailable(folder: &str, error: imap::Error) -> MailError {
    match error {
        // `_` binds nothing, so `error` is still whole inside this arm.
        imap::Error::No(_) | imap::Error::Bad(_) => MailError::FolderUnavailable {
            folder: folder.to_owned(),
            reason: error.to_string(),
        },
        other => other.into(),
    }
}

/// Turns a refusal to change the folders into `MailError::FolderRefused`, in the server's
/// words.
fn refused(error: imap::Error) -> MailError {
    let reason = match error {
        imap::Error::No(no) => no.information,
        imap::Error::Bad(bad) => bad.information,
        other => return other.into(),
    };
    // A response code the `imap` crate does not know is left in the text:
    // "[ALREADYEXISTS] Duplicate folder name".
    let words = reason
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .map_or(reason.as_str(), |(_, words)| words);
    MailError::FolderRefused(words.trim().trim_end_matches('.').to_owned())
}

/// Converts the flags of FETCH responses, keeping only UIDs up to `upto` (servers may add
/// updates about other messages).
fn fetched_flags(fetches: &imap::types::Fetches, upto: u32) -> Vec<(u32, Flags)> {
    fetches
        .iter()
        .filter_map(|fetch| Some((fetch.uid?, Flags::from_imap(fetch.flags()))))
        .filter(|(uid, _)| *uid <= upto)
        .collect()
}

/// Writes a folder name as an IMAP quoted string. The `imap` crate quotes it for MOVE but
/// not for COPY, where a name with a space ("Deleted Messages") would break the command.
fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Writes UIDs as an IMAP set with ranges: `[1, 2, 3, 7]` becomes `1:3,7`.
fn uid_set(uids: &[u32]) -> String {
    let mut sorted = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    // One slice per run of UIDs without a gap.
    sorted
        .chunk_by(|a, b| a.checked_add(1) == Some(*b))
        .filter_map(|run| match run {
            [] => None,
            [only] => Some(only.to_string()),
            [first, .., last] => Some(format!("{first}:{last}")),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Finds a parameter by name, ignoring case (Gmail sends `NAME`, Dovecot `name`).
fn param<'a>(params: &'a BodyParams<'_>, name: &str) -> Option<&'a str> {
    params
        .as_ref()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_ref())
}

/// A file name from the disposition or type parameters, in RFC 2231 (`filename*`) or
/// RFC 2047 (`=?utf-8?...`) form.
fn filename(common: &BodyContentCommon<'_>) -> Option<String> {
    let disposition = common
        .disposition
        .as_ref()
        .map(|disposition| &disposition.params);
    let candidates = [
        (disposition, "filename*", true),
        (disposition, "filename", false),
        (Some(&common.ty.params), "name*", true),
        (Some(&common.ty.params), "name", false),
    ];
    candidates.into_iter().find_map(|(params, name, extended)| {
        let value = param(params?, name)?;
        Some(if extended {
            mime::decode_extended_param(value)
        } else {
            mime::decode_words(value)
        })
    })
}

fn encoding_name(encoding: &ContentEncoding<'_>) -> String {
    match encoding {
        ContentEncoding::SevenBit => "7bit".to_owned(),
        ContentEncoding::EightBit => "8bit".to_owned(),
        ContentEncoding::Binary => "binary".to_owned(),
        ContentEncoding::Base64 => "base64".to_owned(),
        ContentEncoding::QuotedPrintable => "quoted-printable".to_owned(),
        ContentEncoding::Other(name) => name.to_ascii_lowercase(),
    }
}

fn leaf(common: &BodyContentCommon<'_>, other: &BodyContentSinglePart<'_>, path: &[u32]) -> Part {
    let mime_type = format!("{}/{}", common.ty.ty, common.ty.subtype).to_ascii_lowercase();
    let filename = filename(common);
    let disposed_as_attachment = common
        .disposition
        .as_ref()
        .is_some_and(|disposition| disposition.ty.eq_ignore_ascii_case("attachment"));
    let readable = matches!(mime_type.as_str(), "text/plain" | "text/html");
    Part {
        section: if path.is_empty() {
            Section::Text
        } else {
            Section::Part(path.to_vec())
        },
        charset: param(&common.ty.params, "charset").map(str::to_owned),
        encoding: encoding_name(&other.transfer_encoding),
        attachment: !readable || disposed_as_attachment || filename.is_some(),
        filename,
        content_id: other.id.as_deref().and_then(mime::content_id),
        mime_type,
        size: other.octets,
    }
}

/// Appends the leaves of `structure` to `parts`. `path` is the section number of
/// `structure` itself (empty for the whole message).
fn collect_parts(structure: &BodyStructure<'_>, path: &mut Vec<u32>, parts: &mut Vec<Part>) {
    match structure {
        BodyStructure::Multipart { bodies, .. } => {
            for (number, body) in (1..).zip(bodies) {
                path.push(number);
                collect_parts(body, path, parts);
                path.pop();
            }
        }
        BodyStructure::Basic { common, other, .. } | BodyStructure::Text { common, other, .. } => {
            parts.push(leaf(common, other, path));
        }
        // A forwarded message is shown as one attachment; its own parts are not body text.
        BodyStructure::Message { common, other, .. } => {
            let mut part = leaf(common, other, path);
            part.attachment = true;
            parts.push(part);
        }
    }
}

/// The role a folder's name suggests ("Sent", "Spam", ...), with the name's place in the list
/// of names for that role. Only top-level folders and children of INBOX qualify.
fn suggested_role(folder: &RemoteFolder) -> Option<(Role, usize)> {
    let own = match folder.segments().as_slice() {
        [own] => mime::decode_folder_name(own),
        [parent, own] if parent.eq_ignore_ascii_case("INBOX") => mime::decode_folder_name(own),
        _ => return None,
    }
    .to_lowercase();
    ROLE_NAMES.iter().find_map(|(role, names)| {
        let place = names.iter().position(|name| *name == own)?;
        Some((*role, place))
    })
}

/// The special folder that `folder` could take the place of, were it added to `listed`: where
/// the server does not mark that one, the better name gets the role, and of two that are as
/// good the one listed first.
pub fn displaced<'a>(
    listed: &'a [RemoteFolder],
    folder: &RemoteFolder,
) -> Option<&'a RemoteFolder> {
    let (role, place) = suggested_role(folder)?;
    listed
        .iter()
        .filter(|other| other.role == Some(role) && !other.marked)
        .find(|other| suggested_role(other).is_some_and(|(_, taken)| place <= taken))
}

/// Undoes the escaping of a quoted string, which `imap-proto` leaves in folder names. The
/// `imap` crate escapes names it sends, so they would not match those the server lists.
fn unescaped(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        let escaped = (character == '\\')
            .then(|| characters.next_if(|next| matches!(next, '\\' | '"')))
            .flatten();
        plain.push(escaped.unwrap_or(character));
    }
    plain
}

/// Gives folders without a SPECIAL-USE role the one their name suggests, for servers that do
/// not mark them. Each role goes to one folder at most: the one whose name comes first in the
/// list of names, wherever the server lists it.
fn fill_missing_roles(folders: &mut [RemoteFolder]) {
    for (role, _) in ROLE_NAMES {
        if folders.iter().any(|folder| folder.role == Some(*role)) {
            continue;
        }
        let candidate = folders
            .iter_mut()
            .filter(|folder| folder.role.is_none())
            .filter_map(|folder| {
                let (_, place) =
                    suggested_role(folder).filter(|(suggested, _)| suggested == role)?;
                Some((place, folder))
            })
            .min_by_key(|(place, _)| *place);
        if let Some((_, folder)) = candidate {
            folder.role = Some(*role);
        }
    }
}

/// An IMAP extension rsmail uses where the server has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Extension {
    /// The server reports changes as they happen (IDLE).
    Idle,
    /// Folders report HIGHESTMODSEQ and FETCH takes CHANGEDSINCE, once enabled.
    Condstore,
    /// Moves messages in one command; otherwise a move is COPY, then delete.
    Move,
    /// UID EXPUNGE can remove chosen messages only.
    Uidplus,
    /// The server can tell how full the mailbox is.
    Quota,
    /// Gmail's extensions: its folders are labels.
    Gmail,
}

/// The capabilities a server lists for each extension.
const EXTENSIONS: &[(Extension, &[&str])] = &[
    (Extension::Idle, &["IDLE"]),
    (Extension::Condstore, &["CONDSTORE", "ENABLE"]),
    (Extension::Move, &["MOVE"]),
    (Extension::Uidplus, &["UIDPLUS"]),
    // RFC 9208 servers list QUOTA=RES-STORAGE and the like as well; every one lists QUOTA.
    (Extension::Quota, &["QUOTA"]),
    (Extension::Gmail, &["X-GM-EXT-1"]),
];

/// A [`MailStore`] over a logged-in IMAP session.
///
/// Generic over the connection `S` (a TLS stream in production, a scripted one in tests).
pub struct ImapStore<S = ImapStream>
where
    S: Read + Write + SetReadTimeout,
{
    session: imap::Session<S>,
    /// What the server supports; CONDSTORE is enabled if it does.
    extensions: Vec<Extension>,
    /// The folder opened by the last EXAMINE.
    selected: Option<String>,
}

impl<S> ImapStore<S>
where
    S: Read + Write + SetReadTimeout,
{
    /// Wraps a logged-in session: reads the server's capabilities and enables CONDSTORE
    /// where the server offers it.
    ///
    /// # Errors
    ///
    /// Returns the IMAP failure.
    pub fn start(mut session: imap::Session<S>) -> Result<Self, MailError> {
        let capabilities = session.capabilities()?;
        let extensions: Vec<Extension> = EXTENSIONS
            .iter()
            .filter(|(_, names)| names.iter().all(|name| capabilities.has_str(name)))
            .map(|(extension, _)| *extension)
            .collect();
        tracing::debug!(?extensions, "IMAP capabilities");
        drop(capabilities);
        if extensions.contains(&Extension::Condstore) {
            session.run_command_and_check_ok("ENABLE CONDSTORE")?;
        }
        let mut store = Self {
            session,
            extensions,
            selected: None,
        };
        store.discard_unsolicited();
        Ok(store)
    }

    fn has(&self, extension: Extension) -> bool {
        self.extensions.contains(&extension)
    }

    /// Drops status updates the server sent on its own (EXISTS, EXPUNGE, ...). The sync
    /// asks for what it needs explicitly, so they would only pile up in memory.
    fn discard_unsolicited(&mut self) {
        let _ = self.session.take_all_unsolicited();
    }

    /// Closes the open folder, if any. It is open read-only, so CLOSE deletes nothing.
    fn close_open(&mut self) -> Result<(), MailError> {
        if self.selected.take().is_some() {
            self.session.close()?;
        }
        Ok(())
    }

    /// Runs `work` with `folder` open read-write, then makes it read-only again.
    ///
    /// Writes need SELECT. Everything else here expects a read-only folder, because
    /// `status` CLOSEs the open folder, and CLOSE on a read-write folder expunges: it would
    /// delete messages another client marked `\Deleted` but kept. EXAMINE right after
    /// switches back without expunging, also when `work` failed.
    fn write<F>(&mut self, folder: &str, work: F) -> Result<(), MailError>
    where
        F: FnOnce(&mut imap::Session<S>) -> imap::Result<()>,
    {
        self.session
            .select(folder)
            .map_err(|error| unavailable(folder, error))?;
        self.selected = None;
        let done = work(&mut self.session);
        let reopened = self.session.examine(folder);
        if reopened.is_ok() {
            self.selected = Some(folder.to_owned());
        }
        self.discard_unsolicited();
        done?;
        reopened.map_err(|error| unavailable(folder, error))?;
        Ok(())
    }
}

/// Flags the messages `set` `\Deleted` and expunges those only. Without UIDPLUS a plain
/// EXPUNGE would also remove what other clients flagged, so they are left flagged.
fn delete_set<S>(session: &mut imap::Session<S>, set: &str, uidplus: bool) -> imap::Result<()>
where
    S: Read + Write,
{
    session.uid_store(set, "+FLAGS.SILENT (\\Deleted)")?;
    if uidplus {
        session.uid_expunge(set)?;
    }
    Ok(())
}

impl<S> MailStore for ImapStore<S>
where
    S: Read + Write + SetReadTimeout,
{
    fn folders(&mut self) -> Result<Vec<RemoteFolder>, MailError> {
        let names = self.session.list(Some(""), Some("*"))?;
        let mut folders: Vec<RemoteFolder> = names
            .iter()
            .filter(|name| !name.attributes().contains(&NameAttribute::NoSelect))
            .map(|name| {
                let role = if name.name().eq_ignore_ascii_case("INBOX") {
                    Some(Role::Inbox)
                } else {
                    name.attributes().iter().find_map(Role::from_attribute)
                };
                RemoteFolder {
                    name: unescaped(name.name()),
                    delimiter: name.delimiter().map(unescaped),
                    role,
                    marked: role.is_some(),
                }
            })
            .collect();
        drop(names);
        self.discard_unsolicited();
        fill_missing_roles(&mut folders);
        Ok(folders)
    }

    fn status(&mut self, folder: &str) -> Result<FolderStatus, MailError> {
        // STATUS on the open folder may be stale on some servers (RFC 3501 advises
        // against it), so close it first.
        if self.selected.as_deref() == Some(folder) {
            self.close_open()?;
        }
        // The `imap` crate looks for the name in the answer, where these are still escaped, and
        // would not find it. Opening the folder gives the same counters.
        if folder.contains(['"', '\\']) {
            return self.examine(folder);
        }
        let items = if self.has(Extension::Condstore) {
            "(MESSAGES UIDNEXT UIDVALIDITY UNSEEN HIGHESTMODSEQ)"
        } else {
            "(MESSAGES UIDNEXT UIDVALIDITY UNSEEN)"
        };
        let mailbox = self
            .session
            .status(folder, items)
            .map_err(|error| unavailable(folder, error))?;
        self.discard_unsolicited();
        let condstore = self.has(Extension::Condstore);
        Ok(FolderStatus {
            uid_validity: mailbox.uid_validity.unwrap_or(0),
            uid_next: mailbox.uid_next,
            messages: mailbox.exists,
            unseen: mailbox.unseen,
            highest_modseq: mailbox.highest_mod_seq.filter(|_| condstore),
        })
    }

    fn examine(&mut self, folder: &str) -> Result<FolderStatus, MailError> {
        let mailbox = self
            .session
            .examine(folder)
            .map_err(|error| unavailable(folder, error))?;
        self.selected = Some(folder.to_owned());
        self.discard_unsolicited();
        let condstore = self.has(Extension::Condstore);
        Ok(FolderStatus {
            uid_validity: mailbox.uid_validity.unwrap_or(0),
            uid_next: mailbox.uid_next,
            messages: mailbox.exists,
            // EXAMINE's UNSEEN is the first unread message's number, not a count.
            unseen: None,
            highest_modseq: mailbox.highest_mod_seq.filter(|_| condstore),
        })
    }

    fn flags(&mut self, upto: u32) -> Result<Vec<(u32, Flags)>, MailError> {
        if upto == 0 {
            return Ok(Vec::new());
        }
        let fetches = self.session.uid_fetch(format!("1:{upto}"), "(UID FLAGS)")?;
        let flags = fetched_flags(&fetches, upto);
        drop(fetches);
        self.discard_unsolicited();
        Ok(flags)
    }

    fn changed_flags(&mut self, upto: u32, since: u64) -> Result<Vec<(u32, Flags)>, MailError> {
        if upto == 0 {
            return Ok(Vec::new());
        }
        let fetches = self.session.uid_fetch(
            format!("1:{upto}"),
            format!("(UID FLAGS) (CHANGEDSINCE {since})"),
        )?;
        let flags = fetched_flags(&fetches, upto);
        drop(fetches);
        self.discard_unsolicited();
        Ok(flags)
    }

    fn uids_after(&mut self, after: u32) -> Result<Vec<u32>, MailError> {
        // "N:*" always includes the highest UID, even when it is below N, hence the filter.
        let first = after.saturating_add(1);
        let found = self.session.uid_search(format!("UID {first}:*"))?;
        self.discard_unsolicited();
        let mut uids: Vec<u32> = found.into_iter().filter(|uid| *uid > after).collect();
        uids.sort_unstable();
        Ok(uids)
    }

    fn holds_mail(&mut self) -> Result<bool, MailError> {
        let found = self.session.uid_search("UNDELETED")?;
        self.discard_unsolicited();
        Ok(!found.is_empty())
    }

    fn folder_kind(&self) -> FolderKind {
        if self.has(Extension::Gmail) {
            FolderKind::Label
        } else if self.has(Extension::Move) || self.has(Extension::Uidplus) {
            FolderKind::Folder
        } else {
            FolderKind::Sticky
        }
    }

    fn summaries(&mut self, uids: &[u32]) -> Result<Vec<Summary>, MailError> {
        let wanted: HashSet<u32> = uids.iter().copied().collect();
        let fetches = self.session.uid_fetch(uid_set(uids), SUMMARY_QUERY)?;
        let summaries = fetches
            .iter()
            .filter_map(|fetch| {
                let uid = fetch.uid.filter(|uid| wanted.contains(uid))?;
                let mut parts = Vec::new();
                if let Some(structure) = fetch.bodystructure() {
                    collect_parts(structure, &mut Vec::new(), &mut parts);
                }
                Some(Summary {
                    uid,
                    flags: Flags::from_imap(fetch.flags()),
                    internal_date: fetch.internal_date().map(|date| date.timestamp()),
                    size: fetch.size.unwrap_or(0),
                    header: fetch.header().map_or_default(<[u8]>::to_vec),
                    parts,
                })
            })
            .collect();
        drop(fetches);
        self.discard_unsolicited();
        Ok(summaries)
    }

    fn sections(
        &mut self,
        uids: &[u32],
        sections: &[Section],
    ) -> Result<SectionContents, MailError> {
        let wanted: HashSet<u32> = uids.iter().copied().collect();
        let items: Vec<String> = sections
            .iter()
            .map(|section| format!("BODY.PEEK[{section}]"))
            .collect();
        let query = format!("(UID {})", items.join(" "));
        let paths: Vec<SectionPath> = sections.iter().map(Section::path).collect();
        let fetches = self.session.uid_fetch(uid_set(uids), query)?;
        let contents = fetches
            .iter()
            .filter_map(|fetch| {
                let uid = fetch.uid.filter(|uid| wanted.contains(uid))?;
                let data = paths
                    .iter()
                    .map(|path| fetch.section(path).map(<[u8]>::to_vec))
                    .collect();
                Some((uid, data))
            })
            .collect();
        drop(fetches);
        self.discard_unsolicited();
        Ok(contents)
    }

    fn set_flags(
        &mut self,
        folder: &str,
        uids: &[u32],
        flags: Flags,
        on: bool,
    ) -> Result<(), MailError> {
        if uids.is_empty() {
            return Ok(());
        }
        let sign = if on { '+' } else { '-' };
        let change = format!("{sign}FLAGS.SILENT {}", flags.imap_list());
        self.write(folder, |session| {
            session.uid_store(uid_set(uids), &change).map(drop)
        })
    }

    fn move_messages(&mut self, folder: &str, uids: &[u32], to: &str) -> Result<(), MailError> {
        if uids.is_empty() {
            return Ok(());
        }
        let set = uid_set(uids);
        let moves = self.has(Extension::Move);
        let uidplus = self.has(Extension::Uidplus);
        self.write(folder, |session| {
            if moves {
                return session.uid_mv(&set, to);
            }
            session.uid_copy(&set, quoted(to))?;
            delete_set(session, &set, uidplus)
        })
    }

    fn delete_messages(&mut self, folder: &str, uids: &[u32]) -> Result<(), MailError> {
        if uids.is_empty() {
            return Ok(());
        }
        let set = uid_set(uids);
        let uidplus = self.has(Extension::Uidplus);
        self.write(folder, |session| delete_set(session, &set, uidplus))
    }

    fn append(&mut self, folder: &str, content: &[u8], flags: Flags) -> Result<(), MailError> {
        let appended = self
            .session
            .append(folder, content)
            .flags(flags.to_imap())
            .finish();
        // An APPEND to the open folder makes the server announce the new message.
        self.discard_unsolicited();
        appended
            .map(drop)
            .map_err(|error| unavailable(folder, error))
    }

    fn find_message_id(&mut self, folder: &str, message_id: &str) -> Result<Vec<u32>, MailError> {
        if self.selected.as_deref() != Some(folder) {
            self.examine(folder)?;
        }
        // HEADER matches a substring, so the bare id finds "<id>".
        let found = self
            .session
            .uid_search(format!("HEADER Message-ID {}", quoted(message_id)))?;
        self.discard_unsolicited();
        let mut uids: Vec<u32> = found.into_iter().collect();
        uids.sort_unstable();
        Ok(uids)
    }

    fn create_folder(&mut self, folder: &str) -> Result<(), MailError> {
        let created = self.session.create(folder).map_err(refused);
        self.discard_unsolicited();
        created
    }

    fn rename_folder(&mut self, from: &str, to: &str) -> Result<(), MailError> {
        // Not while it, or a folder inside it, is open.
        self.close_open()?;
        let renamed = self.session.rename(from, to).map_err(refused);
        self.discard_unsolicited();
        renamed
    }

    fn delete_folder(&mut self, folder: &str) -> Result<(), MailError> {
        self.close_open()?;
        let deleted = self.session.delete(folder).map_err(refused);
        self.discard_unsolicited();
        deleted
    }

    fn set_subscribed(&mut self, folder: &str, on: bool) -> Result<(), MailError> {
        let changed = if on {
            self.session.subscribe(folder)
        } else {
            self.session.unsubscribe(folder)
        };
        self.discard_unsolicited();
        match changed {
            Err(error @ (imap::Error::No(_) | imap::Error::Bad(_))) => {
                tracing::debug!(folder, on, "the server keeps no such subscription: {error}");
                Ok(())
            }
            other => Ok(other?),
        }
    }

    fn wait_for_change(&mut self, folder: &str, timeout: Duration) -> Result<Change, MailError> {
        if !self.has(Extension::Idle) {
            return Ok(Change::Unsupported);
        }
        if self.selected.as_deref() != Some(folder) {
            self.examine(folder)?;
        }
        // A new message, an expunge or a flag change ends the wait; status chatter does
        // not. Without keepalive the wait returns at the timeout instead of silently
        // restarting.
        let mut ended_by = None;
        let outcome = self
            .session
            .idle()
            .timeout(timeout)
            .keepalive(false)
            .wait_while(|response| match response {
                UnsolicitedResponse::Ok { .. }
                | UnsolicitedResponse::Recent(_)
                | UnsolicitedResponse::Flags(_) => {
                    tracing::debug!(?response, "ignored during IDLE");
                    true
                }
                other => {
                    ended_by = Some(other);
                    false
                }
            })?;
        self.discard_unsolicited();
        tracing::debug!(folder, ?outcome, ?ended_by, "IDLE ended");
        match (outcome, ended_by) {
            // The server is closing the connection; the caller reconnects.
            (_, Some(UnsolicitedResponse::Bye { information, .. })) => Err(MailError::Goodbye(
                information.unwrap_or_else(|| "no reason given".to_owned()),
            )),
            (WaitOutcome::MailboxChanged, _) => Ok(Change::Changed),
            (WaitOutcome::TimedOut, _) => Ok(Change::TimedOut),
        }
    }

    fn quota(&mut self) -> Result<Option<Quota>, MailError> {
        if !self.has(Extension::Quota) {
            return Ok(None);
        }
        let quota = match self.session.get_quota_root("INBOX") {
            Ok(response) => Quota::from_quota_root(&response),
            // The server will not tell, e.g. because no quota applies to the inbox.
            Err(imap::Error::No(_) | imap::Error::Bad(_)) => None,
            Err(error) => return Err(error.into()),
        };
        self.discard_unsolicited();
        Ok(quota)
    }

    fn logout(&mut self) -> Result<(), MailError> {
        Ok(self.session.logout()?)
    }
}

/// An in-memory server for tests.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};

    use super::*;

    /// A stored message: its header, and its parts with their encoded content.
    #[derive(Debug, Clone)]
    pub(crate) struct FakeMessage {
        pub uid: u32,
        pub flags: Flags,
        pub header: String,
        pub parts: Vec<(Part, Vec<u8>)>,
        /// The folder's mod-sequence when the message last changed.
        pub modseq: u64,
    }

    impl FakeMessage {
        /// An HTML message that is not multipart.
        pub(crate) fn html(uid: u32, message_id: &str, subject: &str, html: &str) -> Self {
            let mut message = Self::text(uid, message_id, subject, html);
            if let Some((part, _)) = message.parts.first_mut() {
                part.mime_type = "text/html".to_owned();
            }
            message
        }

        /// A multipart message: HTML that shows the image `cid:logo@x` (section 1), that
        /// image (2), and a PDF attachment (3), the last two base64-encoded.
        pub(crate) fn with_image_and_pdf(uid: u32, message_id: &str) -> Self {
            let part = |number: u32, mime_type: &str, encoding: &str| Part {
                section: Section::Part(vec![number]),
                mime_type: mime_type.to_owned(),
                charset: None,
                encoding: encoding.to_owned(),
                filename: None,
                content_id: None,
                attachment: true,
                size: 0,
            };
            let html = r#"<p>Our logo:</p><img src="cid:logo@x" alt="logo">"#;
            let mut message = Self::text(uid, message_id, "Logo and report", "");
            message.parts = vec![
                (
                    Part {
                        charset: Some("utf-8".to_owned()),
                        attachment: false,
                        ..part(1, "text/html", "7bit")
                    },
                    html.as_bytes().to_vec(),
                ),
                (
                    Part {
                        content_id: Some("logo@x".to_owned()),
                        ..part(2, "image/png", "base64")
                    },
                    // "\x89PNG" in base64.
                    b"iVBORw==\r\n".to_vec(),
                ),
                (
                    Part {
                        filename: Some("report.pdf".to_owned()),
                        ..part(3, "application/pdf", "base64")
                    },
                    // "%PDF-1" in base64.
                    b"JVBERi0x\r\n".to_vec(),
                ),
            ];
            message
        }

        /// A plain-text message that is not multipart.
        pub(crate) fn text(uid: u32, message_id: &str, subject: &str, body: &str) -> Self {
            Self {
                uid,
                flags: Flags::default(),
                header: format!(
                    "Message-ID: <{message_id}>\r\nFrom: Ann <ann@example.com>\r\n\
                     To: joe@example.com\r\nSubject: {subject}\r\n\
                     Date: Tue, 15 Dec 2026 10:00:00 +0000\r\n\r\n"
                ),
                parts: vec![(
                    Part {
                        section: Section::Text,
                        mime_type: "text/plain".to_owned(),
                        charset: Some("utf-8".to_owned()),
                        encoding: "7bit".to_owned(),
                        filename: None,
                        content_id: None,
                        attachment: false,
                        size: u32::try_from(body.len()).unwrap_or(u32::MAX),
                    },
                    body.as_bytes().to_vec(),
                )],
                modseq: 0,
            }
        }
    }

    /// A folder and its messages.
    #[derive(Debug, Clone)]
    pub(crate) struct FakeFolder {
        pub name: String,
        pub role: Option<Role>,
        pub uid_validity: u32,
        pub messages: Vec<FakeMessage>,
        /// The highest mod-sequence, reported when the store has CONDSTORE.
        pub modseq: u64,
        /// The highest UID of a message that is gone: no other message gets it.
        pub gone: u32,
    }

    impl FakeFolder {
        pub(crate) fn new(name: &str, role: Option<Role>) -> Self {
            Self {
                name: name.to_owned(),
                role,
                uid_validity: 1,
                messages: Vec::new(),
                modseq: 1,
                gone: 0,
            }
        }

        /// Changes a message's flags the way a server would: the mod-sequence grows.
        pub(crate) fn set_flags(&mut self, uid: u32, flags: Flags) {
            self.modseq = self.modseq.saturating_add(1);
            if let Some(message) = self.messages.iter_mut().find(|message| message.uid == uid) {
                message.flags = flags;
                message.modseq = self.modseq;
            }
        }

        /// Delivers a message: the mod-sequence grows.
        pub(crate) fn deliver(&mut self, mut message: FakeMessage) {
            self.modseq = self.modseq.saturating_add(1);
            message.modseq = self.modseq;
            self.messages.push(message);
        }

        /// The UID the next message gets.
        fn next_uid(&self) -> u32 {
            let highest = self.messages.iter().map(|message| message.uid).max();
            highest.unwrap_or(0).max(self.gone).saturating_add(1)
        }

        /// Expunges a message: the mod-sequence grows.
        pub(crate) fn expunge(&mut self, uid: u32) {
            self.modseq = self.modseq.saturating_add(1);
            self.gone = self.gone.max(uid);
            self.messages.retain(|message| message.uid != uid);
        }

        fn status(&self, condstore: bool) -> FolderStatus {
            FolderStatus {
                uid_validity: self.uid_validity,
                uid_next: Some(self.next_uid()),
                messages: u32::try_from(self.messages.len()).unwrap_or(u32::MAX),
                unseen: Some(
                    u32::try_from(
                        self.messages
                            .iter()
                            .filter(|message| !message.flags.contains(Flags::SEEN))
                            .count(),
                    )
                    .unwrap_or(u32::MAX),
                ),
                highest_modseq: condstore.then_some(self.modseq),
            }
        }
    }

    /// The server. `section_fetches` counts body downloads, so tests can check that a
    /// message already stored is not downloaded again; `examines` counts folder openings
    /// and `flag_fetches` fetches of every stored message's flags. Folders named in `refused` are listed but cannot be opened, and a summary
    /// fetch that includes a UID in `unparsable` fails as if the server's answer could not
    /// be parsed. With `condstore` the folders report mod-sequences. `idle` scripts what
    /// waits for changes return, in order; once it is empty the server has no IDLE.
    #[derive(Debug, Clone, Default)]
    pub(crate) struct FakeStore {
        pub folders: Vec<FakeFolder>,
        pub refused: Vec<String>,
        pub unparsable: Vec<u32>,
        pub section_fetches: usize,
        pub examines: usize,
        pub flag_fetches: usize,
        /// How many writes reached the store.
        pub writes: usize,
        /// Writes fail, as on a read-only mailbox.
        pub refuse_writes: bool,
        /// What comes of creating, renaming or deleting a folder, instead of the change.
        pub folder_failure: Option<fn() -> MailError>,
        /// Writes panic, to stand for rsmail being stopped in the middle of one.
        pub crash_writes: bool,
        pub condstore: bool,
        pub idle: Vec<Change>,
        /// What the server reports as the mailbox's quota.
        pub quota: Option<Quota>,
        /// The folders subscribed to.
        pub subscribed: Vec<String>,
        /// What every new folder's name has to start with, as on a server that keeps all
        /// folders under the inbox.
        pub prefix: String,
        /// Whether the folders are labels.
        pub folder_kind: FolderKind,
        /// How many more changes to a folder are made, but lose the connection before the
        /// answer.
        pub lost_answers: usize,
        /// Set when an answer is lost: the server says nothing from then on.
        pub silence: Option<Arc<AtomicBool>>,
        /// What the server makes of the name of a folder it creates or renames: that name
        /// with the first of these replaced by the second.
        pub respelling: Option<(String, String)>,
        open: Option<usize>,
    }

    impl FakeStore {
        pub(crate) fn new(folders: Vec<FakeFolder>) -> Self {
            Self {
                folders,
                ..Self::default()
            }
        }

        /// Like [`FakeStore::find`], for a write: counts it, or fails when writes are
        /// refused.
        fn writable(&mut self, name: &str) -> Result<usize, MailError> {
            let index = self.find(name)?;
            assert!(!self.crash_writes, "stopped in the middle of a write");
            if self.refuse_writes {
                return Err(MailError::FolderUnavailable {
                    folder: name.to_owned(),
                    reason: "NO Mailbox is read-only".to_owned(),
                });
            }
            self.writes = self.writes.saturating_add(1);
            Ok(index)
        }

        /// Fails when the server is not to change its folders.
        fn changeable(&self) -> Result<(), MailError> {
            self.folder_failure.map_or(Ok(()), |failure| Err(failure()))
        }

        /// The name the server gives a folder that is to be called `name`.
        fn respelled(&self, name: &str) -> String {
            match &self.respelling {
                Some((from, to)) => name.replacen(from, to, 1),
                None => name.to_owned(),
            }
        }

        /// Fails when the connection is to drop once the server has made a change.
        fn answer(&mut self) -> Result<(), MailError> {
            if self.lost_answers == 0 {
                return Ok(());
            }
            self.lost_answers = self.lost_answers.saturating_sub(1);
            if let Some(silence) = &self.silence {
                silence.store(true, Ordering::SeqCst);
            }
            Err(MailError::Imap(imap::Error::ConnectionLost))
        }

        fn find(&self, name: &str) -> Result<usize, MailError> {
            self.folders
                .iter()
                .position(|folder| folder.name == name)
                .filter(|_| !self.refused.iter().any(|refused| refused == name))
                .ok_or_else(|| MailError::FolderUnavailable {
                    folder: name.to_owned(),
                    reason: "NO [NONEXISTENT] Unknown folder".to_owned(),
                })
        }

        fn open_messages(&self) -> &[FakeMessage] {
            self.open
                .and_then(|index| self.folders.get(index))
                .map_or(&[], |folder| folder.messages.as_slice())
        }

        fn wanted<'a>(&'a self, uids: &'a [u32]) -> impl Iterator<Item = &'a FakeMessage> {
            self.open_messages()
                .iter()
                .filter(move |message| uids.contains(&message.uid))
        }
    }

    impl MailStore for FakeStore {
        fn folders(&mut self) -> Result<Vec<RemoteFolder>, MailError> {
            Ok(self
                .folders
                .iter()
                .map(|folder| RemoteFolder {
                    name: folder.name.clone(),
                    delimiter: Some("/".to_owned()),
                    role: folder.role,
                    marked: false,
                })
                .collect())
        }

        fn status(&mut self, name: &str) -> Result<FolderStatus, MailError> {
            let index = self.find(name)?;
            Ok(self.folders[index].status(self.condstore))
        }

        fn examine(&mut self, name: &str) -> Result<FolderStatus, MailError> {
            let index = self.find(name)?;
            self.open = Some(index);
            self.examines = self.examines.saturating_add(1);
            Ok(FolderStatus {
                unseen: None,
                ..self.folders[index].status(self.condstore)
            })
        }

        fn flags(&mut self, upto: u32) -> Result<Vec<(u32, Flags)>, MailError> {
            self.flag_fetches = self.flag_fetches.saturating_add(1);
            Ok(self
                .open_messages()
                .iter()
                .filter(|message| message.uid <= upto)
                .map(|message| (message.uid, message.flags))
                .collect())
        }

        fn changed_flags(&mut self, upto: u32, since: u64) -> Result<Vec<(u32, Flags)>, MailError> {
            Ok(self
                .open_messages()
                .iter()
                .filter(|message| message.uid <= upto && message.modseq > since)
                .map(|message| (message.uid, message.flags))
                .collect())
        }

        fn uids_after(&mut self, after: u32) -> Result<Vec<u32>, MailError> {
            let mut uids: Vec<u32> = self
                .open_messages()
                .iter()
                .map(|message| message.uid)
                .filter(|uid| *uid > after)
                .collect();
            uids.sort_unstable();
            Ok(uids)
        }

        fn holds_mail(&mut self) -> Result<bool, MailError> {
            Ok(!self.open_messages().is_empty())
        }

        fn folder_kind(&self) -> FolderKind {
            self.folder_kind
        }

        fn summaries(&mut self, uids: &[u32]) -> Result<Vec<Summary>, MailError> {
            if uids.iter().any(|uid| self.unparsable.contains(uid)) {
                return Err(MailError::Imap(imap::Error::Parse(
                    imap::error::ParseError::Invalid(Vec::new()),
                )));
            }
            Ok(self
                .wanted(uids)
                .map(|message| Summary {
                    uid: message.uid,
                    flags: message.flags,
                    internal_date: Some(1_800_000_000),
                    size: 1000,
                    header: message.header.as_bytes().to_vec(),
                    parts: message.parts.iter().map(|(part, _)| part.clone()).collect(),
                })
                .collect())
        }

        fn sections(
            &mut self,
            uids: &[u32],
            sections: &[Section],
        ) -> Result<SectionContents, MailError> {
            let contents = self
                .wanted(uids)
                .map(|message| {
                    let data = sections
                        .iter()
                        .map(|section| {
                            message
                                .parts
                                .iter()
                                .find(|(part, _)| &part.section == section)
                                .map(|(_, content)| content.clone())
                        })
                        .collect();
                    (message.uid, data)
                })
                .collect();
            self.section_fetches = self.section_fetches.saturating_add(1);
            Ok(contents)
        }

        fn set_flags(
            &mut self,
            name: &str,
            uids: &[u32],
            flags: Flags,
            on: bool,
        ) -> Result<(), MailError> {
            let index = self.writable(name)?;
            let folder = &mut self.folders[index];
            for uid in uids {
                let current = folder
                    .messages
                    .iter()
                    .find(|message| message.uid == *uid)
                    .map(|message| message.flags);
                if let Some(mut changed) = current {
                    changed.set(flags, on);
                    folder.set_flags(*uid, changed);
                }
            }
            Ok(())
        }

        fn move_messages(&mut self, name: &str, uids: &[u32], to: &str) -> Result<(), MailError> {
            let from = self.writable(name)?;
            let to = self.find(to)?;
            let moved: Vec<FakeMessage> = self.folders[from]
                .messages
                .iter()
                .filter(|message| uids.contains(&message.uid))
                .cloned()
                .collect();
            for message in moved {
                self.folders[from].expunge(message.uid);
                let target = &mut self.folders[to];
                let uid = target.next_uid();
                target.deliver(FakeMessage { uid, ..message });
            }
            Ok(())
        }

        fn delete_messages(&mut self, name: &str, uids: &[u32]) -> Result<(), MailError> {
            let index = self.writable(name)?;
            for uid in uids {
                self.folders[index].expunge(*uid);
            }
            Ok(())
        }

        fn append(&mut self, name: &str, content: &[u8], flags: Flags) -> Result<(), MailError> {
            let index = self.writable(name)?;
            let text = String::from_utf8_lossy(content);
            let (header, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
            let folder = &mut self.folders[index];
            let uid = folder.next_uid();
            // The whole body as one text part: enough for a sync to store it.
            let mut message = FakeMessage::text(uid, "", "", body);
            message.header = format!("{header}\r\n\r\n");
            message.flags = flags;
            folder.deliver(message);
            Ok(())
        }

        fn find_message_id(&mut self, name: &str, message_id: &str) -> Result<Vec<u32>, MailError> {
            let index = self.find(name)?;
            let wanted = format!("message-id: <{}>", message_id.to_lowercase());
            Ok(self.folders[index]
                .messages
                .iter()
                .filter(|message| message.header.to_lowercase().contains(&wanted))
                .map(|message| message.uid)
                .collect())
        }

        fn create_folder(&mut self, name: &str) -> Result<(), MailError> {
            self.changeable()?;
            if self.find(name).is_ok() {
                return Err(MailError::FolderRefused("Mailbox exists".to_owned()));
            }
            if !name.starts_with(&self.prefix) {
                return Err(MailError::FolderRefused("Invalid namespace".to_owned()));
            }
            let name = self.respelled(name);
            self.folders.push(FakeFolder::new(&name, None));
            self.answer()
        }

        fn rename_folder(&mut self, from: &str, to: &str) -> Result<(), MailError> {
            self.changeable()?;
            self.find(from)?;
            if !to.starts_with(&self.prefix) {
                return Err(MailError::FolderRefused("Invalid namespace".to_owned()));
            }
            let to = self.respelled(to);
            for folder in &mut self.folders {
                if let Some(rest) = folder.name.strip_prefix(from)
                    && (rest.is_empty() || rest.starts_with('/'))
                {
                    folder.name = format!("{to}{rest}");
                }
            }
            self.answer()
        }

        fn delete_folder(&mut self, name: &str) -> Result<(), MailError> {
            self.changeable()?;
            let index = self.find(name)?;
            self.folders.remove(index);
            self.open = None;
            self.answer()
        }

        fn set_subscribed(&mut self, name: &str, on: bool) -> Result<(), MailError> {
            self.subscribed.retain(|subscribed| subscribed != name);
            if on {
                self.subscribed.push(name.to_owned());
            }
            Ok(())
        }

        fn wait_for_change(&mut self, name: &str, _: Duration) -> Result<Change, MailError> {
            self.find(name)?;
            if self.idle.is_empty() {
                return Ok(Change::Unsupported);
            }
            Ok(self.idle.remove(0))
        }

        fn quota(&mut self) -> Result<Option<Quota>, MailError> {
            Ok(self.quota)
        }

        fn logout(&mut self) -> Result<(), MailError> {
            Ok(())
        }
    }

    /// A session on a fake server shared with the test: what it changes, the test sees,
    /// and what the test delivers, it sees.
    pub(crate) struct SharedStore(pub Arc<Mutex<FakeStore>>);

    impl SharedStore {
        fn server(&self) -> MutexGuard<'_, FakeStore> {
            self.0.lock().expect("fake server lock")
        }
    }

    impl MailStore for SharedStore {
        fn folders(&mut self) -> Result<Vec<RemoteFolder>, MailError> {
            self.server().folders()
        }

        fn status(&mut self, folder: &str) -> Result<FolderStatus, MailError> {
            self.server().status(folder)
        }

        fn examine(&mut self, folder: &str) -> Result<FolderStatus, MailError> {
            self.server().examine(folder)
        }

        fn flags(&mut self, upto: u32) -> Result<Vec<(u32, Flags)>, MailError> {
            self.server().flags(upto)
        }

        fn changed_flags(&mut self, upto: u32, since: u64) -> Result<Vec<(u32, Flags)>, MailError> {
            self.server().changed_flags(upto, since)
        }

        fn uids_after(&mut self, after: u32) -> Result<Vec<u32>, MailError> {
            self.server().uids_after(after)
        }

        fn holds_mail(&mut self) -> Result<bool, MailError> {
            self.server().holds_mail()
        }

        fn folder_kind(&self) -> FolderKind {
            self.server().folder_kind()
        }

        fn summaries(&mut self, uids: &[u32]) -> Result<Vec<Summary>, MailError> {
            self.server().summaries(uids)
        }

        fn sections(
            &mut self,
            uids: &[u32],
            sections: &[Section],
        ) -> Result<SectionContents, MailError> {
            self.server().sections(uids, sections)
        }

        fn set_flags(
            &mut self,
            folder: &str,
            uids: &[u32],
            flags: Flags,
            on: bool,
        ) -> Result<(), MailError> {
            self.server().set_flags(folder, uids, flags, on)
        }

        fn move_messages(&mut self, folder: &str, uids: &[u32], to: &str) -> Result<(), MailError> {
            self.server().move_messages(folder, uids, to)
        }

        fn delete_messages(&mut self, folder: &str, uids: &[u32]) -> Result<(), MailError> {
            self.server().delete_messages(folder, uids)
        }

        fn append(&mut self, folder: &str, content: &[u8], flags: Flags) -> Result<(), MailError> {
            self.server().append(folder, content, flags)
        }

        fn find_message_id(
            &mut self,
            folder: &str,
            message_id: &str,
        ) -> Result<Vec<u32>, MailError> {
            self.server().find_message_id(folder, message_id)
        }

        fn create_folder(&mut self, folder: &str) -> Result<(), MailError> {
            self.server().create_folder(folder)
        }

        fn rename_folder(&mut self, from: &str, to: &str) -> Result<(), MailError> {
            self.server().rename_folder(from, to)
        }

        fn delete_folder(&mut self, folder: &str) -> Result<(), MailError> {
            self.server().delete_folder(folder)
        }

        fn set_subscribed(&mut self, folder: &str, on: bool) -> Result<(), MailError> {
            self.server().set_subscribed(folder, on)
        }

        fn wait_for_change(
            &mut self,
            folder: &str,
            timeout: Duration,
        ) -> Result<Change, MailError> {
            self.server().wait_for_change(folder, timeout)
        }

        fn quota(&mut self) -> Result<Option<Quota>, MailError> {
            self.server().quota()
        }

        fn logout(&mut self) -> Result<(), MailError> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Cursor};
    use std::sync::{Arc, Mutex};

    use imap_proto::types::{AttributeValue, Response};

    use super::*;
    use crate::idle::IdleOrder;
    use crate::traced::{Connections, Purpose, Traced};

    /// A connection that plays back a server's side of a session and records the commands.
    struct Script {
        server: Cursor<Vec<u8>>,
        client: Arc<Mutex<Vec<u8>>>,
    }

    impl Read for Script {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.server.read(buffer)
        }
    }

    impl Write for Script {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let mut client = self.client.lock().map_err(|_| io::ErrorKind::Other)?;
            client.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl SetReadTimeout for Script {
        fn set_read_timeout(&mut self, _: Option<Duration>) -> imap::Result<()> {
            Ok(())
        }
    }

    /// A store on a scripted connection, wrapped like a real one.
    type ScriptedStore = ImapStore<IdleOrder<Traced<Script>>>;

    /// The answers to the login (a1), CAPABILITY (a2) and ENABLE CONDSTORE (a3) of a
    /// server that has IDLE and CONDSTORE.
    const MODERN_START: &str = concat!(
        "a1 OK LOGIN completed\r\n",
        "* CAPABILITY IMAP4rev1 IDLE ENABLE CONDSTORE UIDPLUS\r\n",
        "a2 OK Success\r\n",
        "* ENABLED CONDSTORE\r\n",
        "a3 OK Success\r\n",
    );

    /// Logs in to a scripted server and starts a store on it. Commands are tagged a1,
    /// a2, ...; `start` holds the server's answers to the first ones (see
    /// [`MODERN_START`]).
    ///
    /// # Returns
    ///
    /// The store, and the log of what it sent.
    fn scripted_store(start: &str, responses: &str) -> (ScriptedStore, Arc<Mutex<Vec<u8>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let script = Script {
            server: Cursor::new(format!("{start}{responses}").into_bytes()),
            client: Arc::clone(&sent),
        };
        let account = "1".parse().expect("an id");
        let connection = Arc::new(Connections::default()).add(account, Purpose::Work);
        let session = imap::Client::new(IdleOrder::new(Traced::new(script, connection)))
            .login("joe", "secret")
            .map_err(|(error, _)| error)
            .expect("scripted login succeeds");
        let store = ImapStore::start(session).expect("scripted start succeeds");
        (store, sent)
    }

    /// The same answers of a server without extensions.
    const OLD_START: &str = concat!(
        "a1 OK LOGIN completed\r\n",
        "* CAPABILITY IMAP4rev1\r\n",
        "a2 OK Success\r\n",
    );

    fn sent_commands(sent: &Arc<Mutex<Vec<u8>>>) -> String {
        String::from_utf8_lossy(&sent.lock().expect("log")).into_owned()
    }

    #[test]
    fn an_update_sent_before_the_idle_go_ahead_ends_the_wait() {
        let (mut store, sent) = scripted_store(
            MODERN_START,
            concat!(
                "* 2 EXISTS\r\n",
                "a4 OK [READ-ONLY] INBOX selected.\r\n",
                // Hushmail reports a change made since the last command, then goes idle.
                "* 1 FETCH (FLAGS (\\Seen))\r\n",
                "+ idling\r\n",
                "a5 OK IDLE terminated\r\n",
            ),
        );

        let change = store.wait_for_change("INBOX", Duration::from_secs(1));

        assert_eq!(change.expect("the wait ends normally"), Change::Changed);
        assert!(sent_commands(&sent).ends_with("a5 IDLE\r\nDONE\r\n"));
    }

    #[test]
    fn a_gmail_style_session_is_understood() {
        let header = "Message-ID: <m1@mail.gmail.com>\r\nSubject: Hi\r\n\r\n";
        let (mut store, sent) = scripted_store(
            MODERN_START,
            &format!(
                concat!(
                    "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n",
                    "* LIST (\\HasChildren \\Noselect) \"/\" \"[Gmail]\"\r\n",
                    "* LIST (\\All \\HasNoChildren) \"/\" \"[Gmail]/All Mail\"\r\n",
                    "* LIST (\\HasNoChildren \\Sent) \"/\" \"[Gmail]/Sent Mail\"\r\n",
                    "a4 OK Success\r\n",
                    "* FLAGS (\\Answered \\Flagged \\Draft \\Deleted \\Seen)\r\n",
                    "* OK [UIDVALIDITY 7] UIDs valid.\r\n",
                    "* 2 EXISTS\r\n",
                    "* 0 RECENT\r\n",
                    "* OK [UIDNEXT 12] Predicted next UID.\r\n",
                    "a5 OK [READ-ONLY] INBOX selected. (Success)\r\n",
                    "* SEARCH 10 11\r\n",
                    "a6 OK SEARCH completed (Success)\r\n",
                    "* 1 FETCH (UID 10 FLAGS (\\Seen) INTERNALDATE \"15-Dec-2026 10:00:00 +0000\" ",
                    "RFC822.SIZE 1234 BODYSTRUCTURE ((\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL ",
                    "\"7BIT\" 5 1 NIL NIL NIL)(\"TEXT\" \"HTML\" (\"CHARSET\" \"UTF-8\") NIL NIL ",
                    "\"QUOTED-PRINTABLE\" 12 1 NIL NIL NIL) \"ALTERNATIVE\" (\"BOUNDARY\" \"b\") NIL NIL) ",
                    "BODY[HEADER] {{{header_len}}}\r\n{header})\r\n",
                    "a7 OK Success\r\n",
                    "* 1 FETCH (UID 10 BODY[1] {{5}}\r\nhello BODY[2] {{12}}\r\n<p>hello</p>)\r\n",
                    "a8 OK Success\r\n",
                    "* 1 FETCH (UID 10 FLAGS (\\Seen))\r\n",
                    "* 2 FETCH (UID 11 FLAGS ())\r\n",
                    "a9 OK Success\r\n",
                ),
                header = header,
                header_len = header.len(),
            ),
        );

        let folders = store.folders().expect("listed");
        let status = store.examine("INBOX").expect("opened");
        let uids = store.uids_after(9).expect("searched");
        let summaries = store.summaries(&[10]).expect("fetched");
        let sections = [Section::Part(vec![1]), Section::Part(vec![2])];
        let contents = store.sections(&[10], &sections).expect("fetched");
        let flags = store.flags(11).expect("fetched");

        let listed: Vec<(&str, Option<Role>)> = folders
            .iter()
            .map(|folder| (folder.name.as_str(), folder.role))
            .collect();
        assert_eq!(
            listed,
            [
                ("INBOX", Some(Role::Inbox)),
                ("[Gmail]/All Mail", Some(Role::All)),
                ("[Gmail]/Sent Mail", Some(Role::Sent)),
            ]
        );
        assert_eq!(
            status,
            FolderStatus {
                uid_validity: 7,
                uid_next: Some(12),
                messages: 2,
                unseen: None,
                highest_modseq: None,
            }
        );
        assert_eq!(uids, [10, 11]);
        let summary = &summaries[0];
        assert_eq!(
            (summary.uid, summary.flags, summary.size),
            (10, Flags::SEEN, 1234)
        );
        assert_eq!(summary.internal_date, Some(1_797_328_800));
        assert_eq!(summary.header, header.as_bytes());
        assert_eq!(summary.parts[1].encoding, "quoted-printable");
        assert_eq!(
            contents.get(&10),
            Some(&vec![
                Some(b"hello".to_vec()),
                Some(b"<p>hello</p>".to_vec())
            ])
        );
        assert_eq!(flags, [(10, Flags::SEEN), (11, Flags::default())]);
        let commands = sent_commands(&sent);
        assert!(commands.contains("a5 EXAMINE \"INBOX\""), "{commands}");
        assert!(commands.contains("a6 UID SEARCH UID 10:*"), "{commands}");
        assert!(
            commands.contains("a8 UID FETCH 10 (UID BODY.PEEK[1] BODY.PEEK[2])"),
            "{commands}"
        );
        assert!(
            commands.contains("a9 UID FETCH 1:11 (UID FLAGS)"),
            "{commands}"
        );
    }

    #[test]
    fn refused_examine_reports_the_folder_as_unavailable() {
        let (mut store, _) = scripted_store(
            "a1 OK LOGIN completed\r\n* CAPABILITY IMAP4rev1\r\na2 OK Done\r\n",
            "a3 NO [NONEXISTENT] Unknown Mailbox\r\n",
        );

        let error = store.examine("Gone").expect_err("refused");

        assert!(
            matches!(error, MailError::FolderUnavailable { .. }),
            "{error}"
        );
    }

    #[test]
    fn the_quota_is_the_storage_of_the_inbox_quota_root_in_bytes() {
        let (mut store, sent) = scripted_store(
            "a1 OK LOGIN completed\r\n* CAPABILITY IMAP4rev1 QUOTA\r\na2 OK Done\r\n",
            concat!(
                "* QUOTAROOT INBOX \"User quota\"\r\n",
                "* QUOTA \"User quota\" (MESSAGE 410 100000 STORAGE 6606028 15728640)\r\n",
                "a3 OK Getquotaroot completed\r\n",
            ),
        );

        let quota = store.quota().expect("quota");

        assert_eq!(
            quota,
            Some(Quota {
                used: 6_606_028 * 1024,
                limit: 15 * 1024 * 1024 * 1024,
            })
        );
        let commands = sent_commands(&sent);
        assert!(commands.contains("a3 GETQUOTAROOT"), "{commands}");
        assert!(commands.contains("INBOX"), "{commands}");
    }

    #[test]
    fn no_quota_is_reported_unless_the_server_limits_storage() {
        // Without the QUOTA capability nothing is asked.
        let (mut store, sent) = scripted_store(
            "a1 OK LOGIN completed\r\n* CAPABILITY IMAP4rev1\r\na2 OK Done\r\n",
            "",
        );
        assert_eq!(store.quota().expect("no quota"), None);
        assert!(!sent_commands(&sent).contains("QUOTA"));

        // A refusal, then a quota that only counts messages.
        let (mut store, _) = scripted_store(
            "a1 OK LOGIN completed\r\n* CAPABILITY IMAP4rev1 QUOTA\r\na2 OK Done\r\n",
            concat!(
                "a3 NO Quota root does not exist\r\n",
                "* QUOTAROOT INBOX \"User quota\"\r\n",
                "* QUOTA \"User quota\" (MESSAGE 410 100000)\r\n",
                "a4 OK Getquotaroot completed\r\n",
            ),
        );
        assert_eq!(store.quota().expect("refused"), None);
        assert_eq!(store.quota().expect("messages only"), None);
    }

    #[test]
    fn a_server_without_idle_or_condstore_is_polled() {
        let (mut store, sent) = scripted_store(
            "a1 OK LOGIN completed\r\n* CAPABILITY IMAP4rev1\r\na2 OK Done\r\n",
            concat!(
                "* STATUS \"INBOX\" (MESSAGES 3 UIDNEXT 9 UIDVALIDITY 2 UNSEEN 1)\r\n",
                "a3 OK Done\r\n",
            ),
        );

        let status = store.status("INBOX").expect("status");
        let change = store
            .wait_for_change("INBOX", Duration::from_secs(1))
            .expect("no error");

        assert_eq!(
            status,
            FolderStatus {
                uid_validity: 2,
                uid_next: Some(9),
                messages: 3,
                unseen: Some(1),
                highest_modseq: None,
            }
        );
        assert_eq!(change, Change::Unsupported);
        let commands = sent_commands(&sent);
        assert!(!commands.contains("ENABLE"), "{commands}");
        assert!(
            commands.contains("a3 STATUS \"INBOX\" (MESSAGES UIDNEXT UIDVALIDITY UNSEEN)"),
            "{commands}"
        );
    }

    #[test]
    fn condstore_and_idle_are_used_when_offered() {
        let (mut store, sent) = scripted_store(
            MODERN_START,
            concat!(
                "* 4 EXISTS\r\n",
                "* OK [UIDVALIDITY 7] UIDs valid.\r\n",
                "* OK [UIDNEXT 20] Predicted next UID.\r\n",
                "* OK [HIGHESTMODSEQ 900] Highest\r\n",
                "a4 OK [READ-ONLY] INBOX selected.\r\n",
                "* 2 FETCH (UID 12 FLAGS (\\Seen \\Flagged) MODSEQ (850))\r\n",
                "a5 OK Success\r\n",
                "+ idling\r\n",
                "* 5 EXISTS\r\n",
                "a6 OK IDLE terminated\r\n",
                "a7 OK Closed\r\n",
                "* STATUS \"INBOX\" (MESSAGES 5 UIDNEXT 21 UIDVALIDITY 7 UNSEEN 2 ",
                "HIGHESTMODSEQ 901)\r\n",
                "a8 OK Done\r\n",
            ),
        );

        let opened = store.examine("INBOX").expect("opened");
        let changed = store.changed_flags(19, 800).expect("fetched");
        let change = store
            .wait_for_change("INBOX", Duration::from_secs(1))
            .expect("waited");
        let status = store.status("INBOX").expect("status");

        assert_eq!((opened.messages, opened.highest_modseq), (4, Some(900)));
        assert_eq!(changed, [(12, Flags::SEEN | Flags::FLAGGED)]);
        assert_eq!(change, Change::Changed);
        assert_eq!(
            (status.messages, status.unseen, status.highest_modseq),
            (5, Some(2), Some(901))
        );
        let commands = sent_commands(&sent);
        for expected in [
            "a3 ENABLE CONDSTORE",
            "a5 UID FETCH 1:19 (UID FLAGS) (CHANGEDSINCE 800)",
            // The folder is already open, so IDLE starts at once and DONE ends it.
            "a6 IDLE\r\nDONE",
            // STATUS is not used on the open folder.
            "a7 CLOSE",
            "a8 STATUS \"INBOX\" (MESSAGES UIDNEXT UIDVALIDITY UNSEEN HIGHESTMODSEQ)",
        ] {
            assert!(commands.contains(expected), "{expected} in {commands}");
        }
    }

    #[test]
    fn idle_ignores_status_chatter_and_reports_a_goodbye() {
        let (mut store, _) = scripted_store(
            MODERN_START,
            concat!(
                "* 1 EXISTS\r\n",
                "* OK [UIDVALIDITY 7] UIDs valid.\r\n",
                "a4 OK [READ-ONLY] INBOX selected.\r\n",
                "+ idling\r\n",
                "* OK Still connected\r\n",
                "* 1 EXPUNGE\r\n",
                "a5 OK IDLE terminated\r\n",
                "+ idling\r\n",
                "* BYE Server shutting down\r\n",
            ),
        );

        let first = store.wait_for_change("INBOX", Duration::from_secs(1));
        let second = store.wait_for_change("INBOX", Duration::from_secs(1));

        assert_eq!(first.expect("waited"), Change::Changed);
        assert_eq!(
            second.expect_err("the server left").to_string(),
            "the IMAP server ended the connection: Server shutting down"
        );
    }

    #[test]
    fn marking_read_selects_then_returns_to_read_only() {
        let (mut store, sent) = scripted_store(
            MODERN_START,
            concat!(
                "* 2 EXISTS\r\n",
                "a4 OK [READ-WRITE] INBOX selected.\r\n",
                "a5 OK Store completed\r\n",
                "* 2 EXISTS\r\n",
                "a6 OK [READ-ONLY] INBOX selected.\r\n",
                "* 2 EXISTS\r\n",
                "a7 OK [READ-WRITE] INBOX selected.\r\n",
                "a8 NO Mailbox is read-only\r\n",
                "* 2 EXISTS\r\n",
                "a9 OK [READ-ONLY] INBOX selected.\r\n",
            ),
        );

        store
            .set_flags("INBOX", &[3, 4], Flags::SEEN, true)
            .expect("marked");
        let refused = store.set_flags("INBOX", &[3], Flags::SEEN | Flags::FLAGGED, false);

        let commands = sent_commands(&sent);
        assert!(commands.contains("a4 SELECT \"INBOX\""), "{commands}");
        assert!(
            commands.contains("a5 UID STORE 3:4 +FLAGS.SILENT (\\Seen)"),
            "{commands}"
        );
        assert!(commands.contains("a6 EXAMINE \"INBOX\""), "{commands}");
        assert!(
            commands.contains("a8 UID STORE 3 -FLAGS.SILENT (\\Seen \\Flagged)"),
            "{commands}"
        );
        assert!(commands.contains("a9 EXAMINE \"INBOX\""), "{commands}");
        assert!(refused.is_err());
        assert_eq!(store.selected.as_deref(), Some("INBOX"));
    }

    /// Answers to SELECT, one command, and EXAMINE: the shape of every write.
    fn write_answers(first_tag: u32, commands: usize) -> String {
        let mut tags = first_tag..;
        let select = tags
            .next()
            .map(|tag| format!("a{tag} OK [READ-WRITE] Selected.\r\n"));
        let done = tags
            .by_ref()
            .take(commands)
            .map(|tag| format!("a{tag} OK Done\r\n"));
        let done: Vec<String> = done.collect();
        let examine = tags
            .next()
            .map(|tag| format!("a{tag} OK [READ-ONLY] Selected.\r\n"));
        select.into_iter().chain(done).chain(examine).collect()
    }

    #[test]
    fn a_server_with_move_moves_in_one_command() {
        const MOVE_START: &str = concat!(
            "a1 OK LOGIN completed\r\n",
            "* CAPABILITY IMAP4rev1 MOVE UIDPLUS\r\n",
            "a2 OK Success\r\n",
        );
        let (mut store, sent) = scripted_store(MOVE_START, &write_answers(3, 1));

        store
            .move_messages("INBOX", &[7], "Deleted Messages")
            .expect("moved");

        let commands = sent_commands(&sent);
        assert!(commands.contains("a3 SELECT \"INBOX\""), "{commands}");
        assert!(
            commands.contains("a4 UID MOVE 7 \"Deleted Messages\""),
            "{commands}"
        );
        assert!(commands.contains("a5 EXAMINE \"INBOX\""), "{commands}");
    }

    #[test]
    fn without_move_a_move_is_copy_then_delete_of_those_messages_only() {
        let (mut store, sent) = scripted_store(MODERN_START, &write_answers(4, 3));

        store
            .move_messages("INBOX", &[7, 8], "[Gmail]/Trash")
            .expect("moved");

        let commands = sent_commands(&sent);
        assert!(
            commands.contains("a5 UID COPY 7:8 \"[Gmail]/Trash\""),
            "{commands}"
        );
        assert!(
            commands.contains("a6 UID STORE 7:8 +FLAGS.SILENT (\\Deleted)"),
            "{commands}"
        );
        assert!(commands.contains("a7 UID EXPUNGE 7:8"), "{commands}");
        assert!(commands.contains("a8 EXAMINE \"INBOX\""), "{commands}");
        assert!(!commands.contains(" EXPUNGE\r\n"), "{commands}");
    }

    #[test]
    fn without_uidplus_deleted_messages_stay_flagged_rather_than_expunge_others() {
        let (mut store, sent) = scripted_store(OLD_START, &write_answers(3, 1));

        store.delete_messages("Trash", &[3]).expect("deleted");

        let commands = sent_commands(&sent);
        assert!(
            commands.contains("a4 UID STORE 3 +FLAGS.SILENT (\\Deleted)"),
            "{commands}"
        );
        assert!(!commands.contains("EXPUNGE"), "{commands}");
        assert!(commands.contains("a5 EXAMINE \"Trash\""), "{commands}");
    }

    fn parts_of(bodystructure: &str) -> Vec<Part> {
        let line = format!("* 1 FETCH (BODYSTRUCTURE {bodystructure})\r\n");
        let (_, response) =
            imap_proto::parser::parse_response(line.as_bytes()).expect("response parses");
        let Response::Fetch(_, attributes) = response else {
            panic!("not a FETCH response");
        };
        let structure = attributes
            .iter()
            .find_map(|attribute| match attribute {
                AttributeValue::BodyStructure(structure) => Some(structure),
                _ => None,
            })
            .expect("has a BODYSTRUCTURE");
        let mut parts = Vec::new();
        collect_parts(structure, &mut Vec::new(), &mut parts);
        parts
    }

    #[test]
    fn single_part_message_is_one_text_section() {
        let parts =
            parts_of(r#"("TEXT" "PLAIN" ("CHARSET" "UTF-8") NIL NIL "QUOTED-PRINTABLE" 42 3)"#);

        assert_eq!(
            parts,
            vec![Part {
                section: Section::Text,
                mime_type: "text/plain".to_owned(),
                charset: Some("UTF-8".to_owned()),
                encoding: "quoted-printable".to_owned(),
                filename: None,
                content_id: None,
                attachment: false,
                size: 42,
            }]
        );
    }

    #[test]
    fn nested_multipart_numbers_sections_and_finds_attachments() {
        let parts = parts_of(concat!(
            r#"((("TEXT" "PLAIN" ("CHARSET" "utf-8") NIL NIL "7BIT" 10 1)"#,
            r#"("TEXT" "HTML" ("CHARSET" "utf-8") NIL NIL "BASE64" 20 1) "ALTERNATIVE")"#,
            r#"("APPLICATION" "PDF" ("NAME" "=?UTF-8?Q?r=C3=A9sum=C3=A9.pdf?=") NIL NIL "BASE64" 300"#,
            r#" NIL ("ATTACHMENT" ("FILENAME*" "utf-8''r%C3%A9sum%C3%A9.pdf")) NIL NIL) "MIXED")"#,
        ));

        let summary: Vec<(String, &str, bool, Option<&str>)> = parts
            .iter()
            .map(|part| {
                (
                    part.section.to_string(),
                    part.mime_type.as_str(),
                    part.attachment,
                    part.filename.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("1.1".to_owned(), "text/plain", false, None),
                ("1.2".to_owned(), "text/html", false, None),
                ("2".to_owned(), "application/pdf", true, Some("résumé.pdf")),
            ]
        );
    }

    #[test]
    fn related_images_keep_their_content_id() {
        let parts = parts_of(concat!(
            r#"(("TEXT" "HTML" ("CHARSET" "utf-8") NIL NIL "7BIT" 40 2)"#,
            r#"("IMAGE" "PNG" ("NAME" "logo.png") "<Logo.1@Example.com>" NIL "BASE64" 500"#,
            r#" NIL ("INLINE" NIL) NIL NIL) "RELATED")"#,
        ));

        assert_eq!(parts[0].content_id, None);
        assert_eq!(parts[1].content_id.as_deref(), Some("logo.1@example.com"));
        assert_eq!(parts[1].section.to_string(), "2");
        assert!(parts[1].attachment);
    }

    #[test]
    fn folders_are_created_renamed_and_deleted_and_the_subscriptions_follow() {
        let (mut store, sent) = scripted_store(
            MODERN_START,
            concat!(
                "a4 OK Created\r\n",
                // Some servers keep no list of subscriptions.
                "a5 NO Not supported\r\n",
                "* 0 EXISTS\r\n",
                "a6 OK [READ-ONLY] Examined\r\n",
                "a7 OK Closed\r\n",
                "a8 OK Renamed\r\n",
                "a9 OK Deleted\r\n",
                "a10 OK Unsubscribed\r\n",
            ),
        );

        store.create_folder("Tom &- Jerry").expect("created");
        store.set_subscribed("Tom &- Jerry", true).expect("ignored");
        store.examine("Tom &- Jerry").expect("opened");
        store
            .rename_folder("Tom &- Jerry", "Archive/T")
            .expect("renamed");
        store.delete_folder("Archive/T").expect("deleted");
        store
            .set_subscribed("Archive/T", false)
            .expect("unsubscribed");

        let commands = sent_commands(&sent);
        let commands: Vec<&str> = commands.lines().skip(3).collect();
        assert_eq!(
            commands,
            [
                r#"a4 CREATE "Tom &- Jerry""#,
                r#"a5 SUBSCRIBE "Tom &- Jerry""#,
                r#"a6 EXAMINE "Tom &- Jerry""#,
                "a7 CLOSE",
                r#"a8 RENAME "Tom &- Jerry" "Archive/T""#,
                r#"a9 DELETE "Archive/T""#,
                r#"a10 UNSUBSCRIBE "Archive/T""#,
            ]
        );
    }

    #[test]
    fn names_with_quotes_and_backslashes_are_listed_as_they_are_sent() {
        // As the server quotes them: My "best" photos, and a\b.
        let (mut store, sent) = scripted_store(
            MODERN_START,
            concat!(
                r#"* LIST () "/" "My \"best\" photos""#,
                "\r\n",
                r#"* LIST () "/" "a\\b""#,
                "\r\n",
                "a4 OK Listed\r\na5 OK Deleted\r\n",
            ),
        );

        let listed = store.folders().expect("listed");
        store.delete_folder(&listed[0].name).expect("deleted");

        let names: Vec<&str> = listed.iter().map(|folder| folder.name.as_str()).collect();
        assert_eq!(names, [r#"My "best" photos"#, r"a\b"]);
        assert!(sent_commands(&sent).ends_with("a5 DELETE \"My \\\"best\\\" photos\"\r\n"));
    }

    #[test]
    fn a_folder_with_a_quote_in_its_name_has_a_status() {
        let (mut store, _) = scripted_store(
            MODERN_START,
            "* 3 EXISTS\r\n* OK [UIDNEXT 8] Next\r\na4 OK [READ-ONLY] Examined\r\n",
        );

        let status = store.status(r#"Say "hi""#).expect("status");

        assert_eq!((status.messages, status.uid_next), (3, Some(8)));
    }

    #[test]
    fn messages_an_earlier_move_left_behind_are_no_mail() {
        let answers = "* SEARCH\r\na3 OK Done\r\n* SEARCH 5\r\na4 OK Done\r\n";
        let (mut store, sent) = scripted_store(OLD_START, answers);

        let emptied = store.holds_mail().expect("searched");
        let used = store.holds_mail().expect("searched");

        assert_eq!((emptied, used), (false, true));
        assert!(sent_commands(&sent).ends_with("a4 UID SEARCH UNDELETED\r\n"));
    }

    #[test]
    fn what_a_servers_folders_are_follows_from_its_extensions() {
        let (gmail, _) = scripted_store(
            "a1 OK LOGIN completed\r\n* CAPABILITY IMAP4rev1 X-GM-EXT-1\r\na2 OK Done\r\n",
            "",
        );
        let (modern, _) = scripted_store(MODERN_START, "");
        let (old, _) = scripted_store(OLD_START, "");

        assert_eq!(gmail.folder_kind(), FolderKind::Label);
        assert_eq!(modern.folder_kind(), FolderKind::Folder);
        assert_eq!(old.folder_kind(), FolderKind::Sticky);
    }

    #[test]
    fn a_refused_folder_change_gives_the_servers_words_without_its_code() {
        let (mut store, _) = scripted_store(
            MODERN_START,
            concat!(
                "a4 NO [ALREADYEXISTS] Duplicate folder name Work (Failure)\r\n",
                "a5 NO Permission denied\r\n",
            ),
        );

        let duplicate = store.create_folder("Work").expect_err("refused");
        let denied = store.delete_folder("Work").expect_err("refused");

        assert_eq!(
            duplicate.to_string(),
            "The mail server refused: Duplicate folder name Work (Failure)"
        );
        assert_eq!(
            denied.to_string(),
            "The mail server refused: Permission denied"
        );
    }

    #[test]
    fn uid_sets_use_ranges() {
        assert_eq!(uid_set(&[7, 1, 2, 3, 9, 10, 3]), "1:3,7,9:10");
        assert_eq!(uid_set(&[5]), "5");
        assert_eq!(uid_set(&[]), "");
    }

    #[test]
    fn roles_are_guessed_from_names_only_when_unmarked() {
        let folder = |name: &str, role| RemoteFolder {
            name: name.to_owned(),
            delimiter: Some(".".to_owned()),
            role,
            marked: role.is_some(),
        };
        let mut folders = vec![
            folder("INBOX", Some(Role::Inbox)),
            folder("INBOX.Sent", None),
            folder("Projects.Trash", None),
            folder("Spam", None),
            folder("Archive", None),
            folder("Old archive", Some(Role::Archive)),
        ];

        fill_missing_roles(&mut folders);

        let roles: Vec<Option<Role>> = folders.iter().map(|folder| folder.role).collect();
        assert_eq!(
            roles,
            vec![
                Some(Role::Inbox),
                Some(Role::Sent),
                None,
                Some(Role::Junk),
                None,
                Some(Role::Archive)
            ]
        );
    }

    #[test]
    fn a_folder_with_a_better_name_keeps_its_role() {
        let mut folders: Vec<RemoteFolder> = ["Bin", "Draft", "Drafts", "Trash"]
            .iter()
            .map(|name| RemoteFolder {
                name: (*name).to_owned(),
                delimiter: Some("/".to_owned()),
                ..RemoteFolder::default()
            })
            .collect();

        fill_missing_roles(&mut folders);

        let roles: Vec<Option<Role>> = folders.iter().map(|folder| folder.role).collect();
        assert_eq!(roles, [None, None, Some(Role::Drafts), Some(Role::Trash)]);
    }

    #[test]
    fn only_a_special_folder_the_server_does_not_mark_can_be_displaced() {
        let named = |name: &str| RemoteFolder {
            name: name.to_owned(),
            delimiter: Some("/".to_owned()),
            ..RemoteFolder::default()
        };
        let taken = |special: &str, marked: bool, new: &str| {
            let special = RemoteFolder {
                role: Some(Role::Trash),
                marked,
                ..named(special)
            };
            displaced(&[special], &named(new)).is_some()
        };

        assert!(taken("Bin", false, "Trash"), "a better name");
        assert!(taken("INBOX/Trash", false, "Trash"), "as good a name");
        assert!(!taken("Trash", false, "Bin"), "a worse name");
        assert!(!taken("Bin", true, "Trash"), "marked by the server");
    }

    #[test]
    fn flags_convert_from_imap() {
        let flags = Flags::from_imap(&[Flag::Seen, Flag::Deleted, Flag::Flagged]);

        assert!(flags.contains(Flags::SEEN | Flags::FLAGGED));
        assert!(!flags.contains(Flags::ANSWERED));
    }
}
