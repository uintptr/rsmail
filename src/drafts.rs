//! Drafts: mail being written. A draft is stored here while it is edited, copied to the
//! account's Drafts folder now and then, and sent by the account's worker. Replies and
//! forwards start from a stored message.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::compose::{self, ComposeError, Recipient};
use crate::db::{AccountId, DraftId, FileId, MessageId, UserId};

/// Most seconds between two copies of a draft being written to the Drafts folder.
pub const COPY_INTERVAL_SECS: i64 = 60;
/// Seconds a sent message waits before it goes out, while it can still be taken back.
pub const UNDO_SECS: i64 = 10;
/// Most addresses offered as suggestions.
const MAX_CONTACTS: usize = 2000;
/// A recipient of the user's own mail counts this many times a sender, so people the user
/// writes to come first.
const SENT_WEIGHT: i64 = 3;
/// Name of a forwarded file that has none.
const UNNAMED_FILE: &str = "attachment";
/// Local parts of addresses nobody writes to.
const NO_REPLY: [&str; 4] = ["noreply", "no-reply", "donotreply", "mailer-daemon"];

/// Columns read into a [`DraftView`], in the order `view_from_row` expects.
macro_rules! view_columns {
    () => {
        "d.id, d.account_id, d.to_addrs, d.cc_addrs, d.bcc_addrs, d.subject, d.body, \
         d.state, d.error"
    };
}

/// Why a draft operation failed.
#[derive(Debug, Error)]
pub enum DraftError {
    /// No such draft, account or message for this user.
    #[error("not found")]
    NotFound,
    /// The draft is being sent; the message is shown to the user.
    #[error("{0}")]
    Conflict(&'static str),
    /// The draft cannot be sent as it is (no recipient, a bad address).
    #[error(transparent)]
    Compose(#[from] ComposeError),
    /// A database error.
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
}

/// A file attached to a draft, as the browser sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileView {
    id: FileId,
    filename: String,
    mime_type: String,
    size: i64,
}

/// A draft as the browser sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DraftView {
    id: DraftId,
    account_id: AccountId,
    to: String,
    cc: String,
    bcc: String,
    subject: String,
    /// Markdown.
    body: String,
    files: Vec<FileView>,
    /// `editing`, `queued` (waiting out the undo window) or `sending`.
    state: String,
    /// Why the last attempt to send failed.
    error: Option<String>,
}

// Only tests need to read a draft's id back; the browser reads the JSON.
#[cfg(test)]
impl DraftView {
    /// The draft's id.
    pub fn id(&self) -> DraftId {
        self.id
    }
}

fn view_from_row(row: &Row<'_>) -> rusqlite::Result<DraftView> {
    Ok(DraftView {
        id: row.get(0)?,
        account_id: row.get(1)?,
        to: row.get(2)?,
        cc: row.get(3)?,
        bcc: row.get(4)?,
        subject: row.get(5)?,
        body: row.get(6)?,
        files: Vec::new(),
        state: row.get(7)?,
        error: row.get(8)?,
    })
}

fn files(conn: &Connection, draft: DraftId) -> rusqlite::Result<Vec<FileView>> {
    conn.prepare_cached(
        "SELECT id, filename, mime_type, size FROM draft_files WHERE draft_id = ?1 ORDER BY id",
    )?
    .query_map([draft], |row| {
        Ok(FileView {
            id: row.get(0)?,
            filename: row.get(1)?,
            mime_type: row.get(2)?,
            size: row.get(3)?,
        })
    })?
    .collect()
}

/// Loads one of `user`'s drafts.
///
/// # Errors
///
/// Returns the database error.
pub fn get(conn: &Connection, user: UserId, id: DraftId) -> rusqlite::Result<Option<DraftView>> {
    let draft = conn
        .prepare_cached(concat!(
            "SELECT ",
            view_columns!(),
            " FROM drafts d JOIN accounts a ON a.id = d.account_id \
             WHERE d.id = ?1 AND a.user_id = ?2"
        ))?
        .query_row(params![id, user], view_from_row)
        .optional()?;
    let Some(mut draft) = draft else {
        return Ok(None);
    };
    draft.files = files(conn, id)?;
    Ok(Some(draft))
}

/// What a new draft starts as.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A new message.
    #[default]
    New,
    /// A reply to the sender.
    Reply,
    /// A reply to the sender and everyone else the message went to.
    ReplyAll,
    /// The message passed on, with its files.
    Forward,
}

/// A request for a new draft.
#[derive(Debug, Deserialize)]
pub struct NewDraft {
    /// The account it is written from.
    pub account: AccountId,
    /// New, reply, reply to all, or forward.
    #[serde(default)]
    pub kind: Kind,
    /// The message replied to or forwarded.
    #[serde(default)]
    pub message: Option<MessageId>,
    /// That message's date as the user reads it, for "On <date>, Ann wrote:". The browser
    /// writes it, in the user's own time zone and format.
    #[serde(default)]
    pub date_text: String,
    /// Fields filled in ahead (a `mailto:` link).
    #[serde(default)]
    pub to: String,
    /// Copy recipients filled in ahead.
    #[serde(default)]
    pub cc: String,
    /// Blind copy recipients filled in ahead.
    #[serde(default)]
    pub bcc: String,
    /// Subject filled in ahead.
    #[serde(default)]
    pub subject: String,
    /// Text filled in ahead.
    #[serde(default)]
    pub body: String,
}

/// The account's address and signature.
struct Identity {
    email: String,
    signature: String,
}

fn identity(
    conn: &Connection,
    user: UserId,
    account: AccountId,
) -> rusqlite::Result<Option<Identity>> {
    conn.prepare_cached("SELECT email, signature FROM accounts WHERE id = ?1 AND user_id = ?2")?
        .query_row(params![account, user], |row| {
            Ok(Identity {
                email: row.get(0)?,
                signature: row.get(1)?,
            })
        })
        .optional()
}

/// A stored message a draft replies to or forwards.
struct Source {
    id: MessageId,
    message_id: Option<String>,
    date: String,
    subject: String,
    from_name: String,
    from_addr: String,
    to: String,
    cc: String,
    reply_to: Option<String>,
    refs: Option<String>,
    text: String,
}

fn source(
    conn: &Connection,
    account: AccountId,
    id: MessageId,
    date: &str,
) -> rusqlite::Result<Option<Source>> {
    conn.prepare_cached(
        "SELECT message_id, subject, from_name, from_addr, to_addrs, cc_addrs, reply_to, refs, \
         text_body FROM messages WHERE id = ?1 AND account_id = ?2",
    )?
    .query_row(params![id, account], |row| {
        Ok(Source {
            id,
            message_id: row.get(0)?,
            date: date.trim().to_owned(),
            subject: row.get(1)?,
            from_name: row.get(2)?,
            from_addr: row.get(3)?,
            to: row.get(4)?,
            cc: row.get(5)?,
            reply_to: row.get(6)?,
            refs: row.get(7)?,
            text: row.get::<_, Option<String>>(8)?.unwrap_or_default(),
        })
    })
    .optional()
}

/// The fields of a new draft.
#[derive(Debug, Default)]
struct Fields {
    to: String,
    cc: String,
    bcc: String,
    subject: String,
    body: String,
    answering: Option<MessageId>,
    in_reply_to: Option<String>,
    refs: Option<String>,
}

/// The signature as it goes under the text: after the usual `-- ` line.
fn signature_block(signature: &str) -> String {
    let signature = signature.trim_end();
    if signature.trim().is_empty() {
        String::new()
    } else {
        format!("-- \n{signature}")
    }
}

/// Joins the blocks that are not empty with a blank line.
fn blocks(parts: &[&str]) -> String {
    parts
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Text quoted for a reply: each line behind `> `.
fn quote(text: &str) -> String {
    text.trim_end()
        .lines()
        .map(|line| {
            if line.is_empty() {
                ">".to_owned()
            } else {
                format!("> {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The subject with `prefix` in front, unless it already starts with one of `known`
/// (compared without case).
fn prefixed(prefix: &str, subject: &str, known: &[&str]) -> String {
    let subject = subject.trim();
    let lower = subject.to_lowercase();
    if known.iter().any(|start| lower.starts_with(start)) {
        subject.to_owned()
    } else {
        format!("{prefix} {subject}").trim_end().to_owned()
    }
}

/// A list of recipients as typed in a field.
fn field(recipients: &[Recipient]) -> String {
    recipients
        .iter()
        .map(Recipient::to_field)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The sender of `source` as text: `Ann <ann@x.org>`.
fn sender_text(source: &Source) -> String {
    match (source.from_name.is_empty(), source.from_addr.is_empty()) {
        (_, true) => source.from_name.clone(),
        (true, false) => format!("<{}>", source.from_addr),
        (false, false) => format!("{} <{}>", source.from_name, source.from_addr),
    }
}

fn new_fields(input: &NewDraft, signature: &str) -> Fields {
    let body = if input.body.trim().is_empty() && !signature.is_empty() {
        // Room to write above the signature.
        format!("\n\n{signature}")
    } else {
        blocks(&[input.body.trim_end(), signature])
    };
    Fields {
        to: input.to.trim().to_owned(),
        cc: input.cc.trim().to_owned(),
        bcc: input.bcc.trim().to_owned(),
        subject: input.subject.trim().to_owned(),
        body,
        ..Fields::default()
    }
}

fn reply_fields(source: &Source, own: &str, all: bool, signature: &str) -> Fields {
    let own = own.trim().to_lowercase();
    let is_own = |recipient: &Recipient| recipient.address.to_lowercase() == own;
    let from_self = source.from_addr.to_lowercase() == own;
    let mut to: Vec<Recipient> = match source.reply_to.as_deref().filter(|list| !list.is_empty()) {
        // A reply to one's own message goes to its recipients again.
        _ if from_self => compose::recipients(&source.to),
        Some(reply_to) => compose::recipients(reply_to),
        None => vec![Recipient {
            name: source.from_name.clone(),
            address: source.from_addr.clone(),
        }],
    };
    let mut cc = Vec::new();
    if all {
        if !from_self {
            to.extend(compose::recipients(&source.to));
        }
        cc = compose::recipients(&source.cc);
    }
    // Each address once, and never the account's own.
    let mut seen = HashSet::new();
    to.retain(|recipient| !is_own(recipient) && seen.insert(recipient.address.to_lowercase()));
    cc.retain(|recipient| !is_own(recipient) && seen.insert(recipient.address.to_lowercase()));

    let who = sender_text(source);
    let attribution = if source.date.is_empty() {
        format!("{who} wrote:")
    } else {
        format!("On {}, {who} wrote:", source.date)
    };
    let quoted = format!("{attribution}\n{}", quote(&source.text));
    let in_reply_to = source.message_id.as_ref().map(|id| format!("<{id}>"));
    let refs = [source.refs.as_deref(), in_reply_to.as_deref()]
        .into_iter()
        .flatten()
        .filter(|ids| !ids.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    Fields {
        to: field(&to),
        cc: field(&cc),
        subject: prefixed("Re:", &source.subject, &["re:"]),
        body: format!("\n\n{}", blocks(&[signature, &quoted])),
        answering: Some(source.id),
        in_reply_to,
        refs: Some(refs).filter(|refs| !refs.is_empty()),
        ..Fields::default()
    }
}

fn forward_fields(source: &Source, signature: &str) -> Fields {
    let mut header = vec![
        "---------- Forwarded message ---------".to_owned(),
        format!("From: {}", sender_text(source)),
    ];
    if !source.date.is_empty() {
        header.push(format!("Date: {}", source.date));
    }
    header.push(format!("Subject: {}", source.subject));
    if !source.to.is_empty() {
        header.push(format!("To: {}", source.to));
    }
    if !source.cc.is_empty() {
        header.push(format!("Cc: {}", source.cc));
    }
    let forwarded = blocks(&[&header.join("\n"), source.text.trim_end()]);
    Fields {
        subject: prefixed("Fwd:", &source.subject, &["fwd:", "fw:"]),
        body: format!("\n\n{}", blocks(&[signature, &forwarded])),
        ..Fields::default()
    }
}

/// Attaches the files of a stored message to a draft, to be fetched when it is sent.
fn attach_files_of(conn: &Connection, draft: DraftId, message: MessageId) -> rusqlite::Result<()> {
    // A draft's files are counted in bytes, as uploads are; an attachment's size is the
    // size of its base64 text on the server, a third more.
    conn.prepare_cached(
        "INSERT INTO draft_files (draft_id, filename, mime_type, size, source_id, section) \
         SELECT ?1, coalesce(filename, ?3), mime_type, size * 3 / 4, message_id, section \
         FROM attachments WHERE message_id = ?2 AND NOT inline ORDER BY section",
    )?
    .execute(params![draft, message, UNNAMED_FILE])?;
    Ok(())
}

/// Starts a draft: empty but for the signature, or a reply or forward of a stored message.
///
/// # Arguments
///
/// * `conn` - Connection or transaction to write with
/// * `user` - The owner of the account
/// * `input` - What to start from
/// * `now` - Unix time
///
/// # Errors
///
/// Returns `DraftError::NotFound` if the user has no such account, or the account no such
/// message, and database errors.
pub fn create(
    conn: &Connection,
    user: UserId,
    input: &NewDraft,
    now: i64,
) -> Result<DraftView, DraftError> {
    let identity = identity(conn, user, input.account)?.ok_or(DraftError::NotFound)?;
    let signature = signature_block(&identity.signature);
    let source = match (input.kind, input.message) {
        (Kind::New, _) => None,
        (_, Some(message)) => Some(
            source(conn, input.account, message, &input.date_text)?.ok_or(DraftError::NotFound)?,
        ),
        (_, None) => return Err(DraftError::NotFound),
    };
    let fields = match (&source, input.kind) {
        (Some(source), Kind::Reply) => reply_fields(source, &identity.email, false, &signature),
        (Some(source), Kind::ReplyAll) => reply_fields(source, &identity.email, true, &signature),
        (Some(source), Kind::Forward) => forward_fields(source, &signature),
        _ => new_fields(input, &signature),
    };
    let id: DraftId = conn
        .prepare_cached(
            "INSERT INTO drafts (account_id, to_addrs, cc_addrs, bcc_addrs, subject, body, \
             answering, in_reply_to, refs, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) RETURNING id",
        )?
        .query_row(
            params![
                input.account,
                fields.to,
                fields.cc,
                fields.bcc,
                fields.subject,
                fields.body,
                fields.answering,
                fields.in_reply_to,
                fields.refs,
                now
            ],
            |row| row.get(0),
        )?;
    if let (Some(source), Kind::Forward) = (&source, input.kind) {
        attach_files_of(conn, id, source.id)?;
    }
    get(conn, user, id)?.ok_or(DraftError::NotFound)
}

/// Opens a message of a Drafts folder for editing: the local draft it was saved from, or a
/// new draft made from it, which replaces it when saved or sent.
///
/// # Errors
///
/// Returns `DraftError::NotFound` if the user has no such message, and database errors.
pub fn for_message(
    conn: &Connection,
    user: UserId,
    message: MessageId,
    now: i64,
) -> Result<DraftView, DraftError> {
    let stored = conn
        .prepare_cached(
            "SELECT m.account_id, m.message_id, m.to_addrs, m.cc_addrs, m.subject, m.text_body \
             FROM messages m JOIN accounts a ON a.id = m.account_id \
             WHERE m.id = ?1 AND a.user_id = ?2",
        )?
        .query_row(params![message, user], |row| {
            Ok((
                row.get::<_, AccountId>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })
        .optional()?;
    let (account, header_id, to, cc, subject, text) = stored.ok_or(DraftError::NotFound)?;
    if let Some(header_id) = &header_id {
        let existing: Option<DraftId> = conn
            .prepare_cached("SELECT id FROM drafts WHERE account_id = ?1 AND saved_id = ?2")?
            .query_row(params![account, header_id], |row| row.get(0))
            .optional()?;
        if let Some(existing) = existing {
            return get(conn, user, existing)?.ok_or(DraftError::NotFound);
        }
    }
    // The copy on the server is this version: nothing to save until it changes.
    let id: DraftId = conn
        .prepare_cached(
            "INSERT INTO drafts (account_id, to_addrs, cc_addrs, subject, body, saved_id, \
             saved_version, created_at, saved_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?7) \
             RETURNING id",
        )?
        .query_row(
            params![
                account,
                field(&compose::recipients(&to)),
                field(&compose::recipients(&cc)),
                subject,
                text.unwrap_or_default(),
                header_id,
                now
            ],
            |row| row.get(0),
        )?;
    attach_files_of(conn, id, message)?;
    get(conn, user, id)?.ok_or(DraftError::NotFound)
}

/// The fields of a draft, as the composer sends them while the user types.
#[derive(Debug, Default, Deserialize)]
pub struct DraftInput {
    #[serde(default)]
    to: String,
    #[serde(default)]
    cc: String,
    #[serde(default)]
    bcc: String,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    body: String,
}

/// The state of one of `user`'s drafts: its account and whether it is being edited.
fn state(
    conn: &Connection,
    user: UserId,
    id: DraftId,
) -> rusqlite::Result<Option<(AccountId, bool)>> {
    conn.prepare_cached(
        "SELECT d.account_id, d.state = 'editing' FROM drafts d \
         JOIN accounts a ON a.id = d.account_id WHERE d.id = ?1 AND a.user_id = ?2",
    )?
    .query_row(params![id, user], |row| Ok((row.get(0)?, row.get(1)?)))
    .optional()
}

/// Fails with the right error for a draft that a change did not find being edited.
fn not_editable(conn: &Connection, user: UserId, id: DraftId) -> DraftError {
    match state(conn, user, id) {
        Ok(Some(_)) => {
            DraftError::Conflict("The message is being sent. Undo the send to change it.")
        }
        Ok(None) => DraftError::NotFound,
        Err(error) => error.into(),
    }
}

/// A draft's account, and whether it is due to be copied to the Drafts folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Saved {
    /// Its account, whose worker copies it.
    pub account: AccountId,
    /// The last copy is older than [`COPY_INTERVAL_SECS`].
    pub copy_due: bool,
}

/// Saves what the user typed.
///
/// # Errors
///
/// Returns `DraftError::NotFound` for an unknown draft, `DraftError::Conflict` while it is
/// being sent, and database errors.
pub fn update(
    conn: &Connection,
    user: UserId,
    id: DraftId,
    input: &DraftInput,
    now: i64,
) -> Result<Saved, DraftError> {
    let saved = conn
        .prepare_cached(
            "UPDATE drafts SET to_addrs = ?3, cc_addrs = ?4, bcc_addrs = ?5, subject = ?6, \
             body = ?7, version = version + 1, error = NULL \
             WHERE id = ?1 AND state = 'editing' \
             AND account_id IN (SELECT id FROM accounts WHERE user_id = ?2) \
             RETURNING account_id, ?8 - coalesce(saved_at, created_at) >= ?9",
        )?
        .query_row(
            params![
                id,
                user,
                input.to.trim(),
                input.cc.trim(),
                input.bcc.trim(),
                input.subject,
                input.body,
                now,
                COPY_INTERVAL_SECS
            ],
            |row| {
                Ok(Saved {
                    account: row.get(0)?,
                    copy_due: row.get(1)?,
                })
            },
        )
        .optional()?;
    saved.ok_or_else(|| not_editable(conn, user, id))
}

/// When the composer closes: whether the draft changed since its last copy.
///
/// # Errors
///
/// Returns `DraftError::NotFound` for an unknown draft, and database errors.
pub fn close(conn: &Connection, user: UserId, id: DraftId) -> Result<Saved, DraftError> {
    conn.prepare_cached(
        "SELECT d.account_id, d.state = 'editing' AND d.version > coalesce(d.saved_version, 0) \
         FROM drafts d JOIN accounts a ON a.id = d.account_id WHERE d.id = ?1 AND a.user_id = ?2",
    )?
    .query_row(params![id, user], |row| {
        Ok(Saved {
            account: row.get(0)?,
            copy_due: row.get(1)?,
        })
    })
    .optional()?
    .ok_or(DraftError::NotFound)
}

/// Discards a draft.
///
/// # Returns
///
/// Its account, and the Message-ID of its copy in the Drafts folder, which must go too.
///
/// # Errors
///
/// Returns `DraftError::NotFound` for an unknown draft, `DraftError::Conflict` while it is
/// being sent, and database errors.
pub fn delete(
    conn: &Connection,
    user: UserId,
    id: DraftId,
) -> Result<(AccountId, Option<String>), DraftError> {
    let deleted = conn
        .prepare_cached(
            "DELETE FROM drafts WHERE id = ?1 AND state = 'editing' \
             AND account_id IN (SELECT id FROM accounts WHERE user_id = ?2) \
             RETURNING account_id, saved_id",
        )?
        .query_row(params![id, user], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    deleted.ok_or_else(|| not_editable(conn, user, id))
}

/// Marks a draft to be sent once its undo window has passed. The caller queues the send.
///
/// # Errors
///
/// Returns `DraftError::Compose` when a recipient is not an address or there is none,
/// `DraftError::NotFound` and `DraftError::Conflict` as for [`update`], and database
/// errors.
pub fn queue_send(conn: &Connection, user: UserId, id: DraftId) -> Result<AccountId, DraftError> {
    let fields = conn
        .prepare_cached(
            "SELECT d.to_addrs, d.cc_addrs, d.bcc_addrs FROM drafts d \
             JOIN accounts a ON a.id = d.account_id \
             WHERE d.id = ?1 AND a.user_id = ?2 AND d.state = 'editing'",
        )?
        .query_row(params![id, user], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .optional()?;
    let (to, cc, bcc) = fields.ok_or_else(|| not_editable(conn, user, id))?;
    compose::check_recipients(&to, &cc, &bcc)?;
    let account = conn
        .prepare_cached(
            "UPDATE drafts SET state = 'queued', error = NULL WHERE id = ?1 RETURNING account_id",
        )?
        .query_row([id], |row| row.get(0))?;
    Ok(account)
}

/// Takes back a send still in its undo window. The caller drops the queued send.
///
/// # Errors
///
/// Returns `DraftError::Conflict` once the message is on its way, `DraftError::NotFound`
/// for an unknown draft, and database errors.
pub fn undo_send(conn: &Connection, user: UserId, id: DraftId) -> Result<AccountId, DraftError> {
    let undone = conn
        .prepare_cached(
            "UPDATE drafts SET state = 'editing' WHERE id = ?1 AND state = 'queued' \
             AND account_id IN (SELECT id FROM accounts WHERE user_id = ?2) RETURNING account_id",
        )?
        .query_row(params![id, user], |row| row.get(0))
        .optional()?;
    match undone {
        Some(account) => Ok(account),
        None if state(conn, user, id)?.is_some() => Err(DraftError::Conflict(
            "Too late: the message is already on its way.",
        )),
        None => Err(DraftError::NotFound),
    }
}

/// Attaches an uploaded file (already in the attachment cache) to a draft.
///
/// # Errors
///
/// Returns `DraftError::NotFound` and `DraftError::Conflict` as for [`update`], and
/// database errors.
pub fn add_file(
    conn: &Connection,
    user: UserId,
    draft: DraftId,
    filename: &str,
    mime_type: &str,
    size: u64,
    key: &str,
) -> Result<FileView, DraftError> {
    match state(conn, user, draft)? {
        Some((_, true)) => {}
        _ => return Err(not_editable(conn, user, draft)),
    }
    let size = i64::try_from(size).unwrap_or(i64::MAX);
    let id: FileId = conn
        .prepare_cached(
            "INSERT INTO draft_files (draft_id, filename, mime_type, size, cache_key) \
             VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
        )?
        .query_row(params![draft, filename, mime_type, size, key], |row| {
            row.get(0)
        })?;
    // A change the next copy of the draft must include.
    conn.prepare_cached("UPDATE drafts SET version = version + 1 WHERE id = ?1")?
        .execute([draft])?;
    Ok(FileView {
        id,
        filename: filename.to_owned(),
        mime_type: mime_type.to_owned(),
        size,
    })
}

/// Takes a file off a draft.
///
/// # Errors
///
/// Returns `DraftError::NotFound` and `DraftError::Conflict` as for [`update`], and
/// database errors.
pub fn remove_file(
    conn: &Connection,
    user: UserId,
    draft: DraftId,
    file: FileId,
) -> Result<(), DraftError> {
    match state(conn, user, draft)? {
        Some((_, true)) => {}
        _ => return Err(not_editable(conn, user, draft)),
    }
    let removed = conn
        .prepare_cached("DELETE FROM draft_files WHERE id = ?1 AND draft_id = ?2")?
        .execute(params![file, draft])?;
    if removed == 0 {
        return Err(DraftError::NotFound);
    }
    conn.prepare_cached("UPDATE drafts SET version = version + 1 WHERE id = ?1")?
        .execute([draft])?;
    Ok(())
}

/// A file of a draft, as the worker needs it to build the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingFile {
    /// Name shown to the recipient.
    pub filename: String,
    /// Its MIME type.
    pub mime_type: String,
    /// The content in the attachment cache: an upload.
    pub key: Option<String>,
    /// A forwarded part: the message it comes from, while that is stored.
    pub source: Option<MessageId>,
    /// The part's IMAP section in that message.
    pub section: Option<String>,
}

/// A draft, as the worker needs it to build the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    /// The account's display name.
    pub sender_name: Option<String>,
    /// The account's address.
    pub sender_email: String,
    /// Recipient fields as typed.
    pub to: String,
    /// Copy recipients.
    pub cc: String,
    /// Blind copy recipients.
    pub bcc: String,
    /// Subject.
    pub subject: String,
    /// Markdown.
    pub body: String,
    /// The message it replies to, while that is stored.
    pub answering: Option<MessageId>,
    /// In-Reply-To of a reply.
    pub in_reply_to: Option<String>,
    /// References of a reply.
    pub refs: Option<String>,
    /// Message-ID of its copy in the Drafts folder.
    pub saved_id: Option<String>,
    /// The version these fields are.
    pub version: i64,
    /// `editing`, `queued` or `sending`.
    pub state: String,
    /// Attachments.
    pub files: Vec<PendingFile>,
}

/// Loads a draft for the worker.
///
/// # Errors
///
/// Returns the database error.
pub fn pending(conn: &Connection, id: DraftId) -> rusqlite::Result<Option<Pending>> {
    let draft = conn
        .prepare_cached(
            "SELECT a.display_name, a.email, d.to_addrs, d.cc_addrs, d.bcc_addrs, d.subject, \
             d.body, d.answering, d.in_reply_to, d.refs, d.saved_id, d.version, d.state \
             FROM drafts d JOIN accounts a ON a.id = d.account_id WHERE d.id = ?1",
        )?
        .query_row([id], |row| {
            Ok(Pending {
                sender_name: row.get(0)?,
                sender_email: row.get(1)?,
                to: row.get(2)?,
                cc: row.get(3)?,
                bcc: row.get(4)?,
                subject: row.get(5)?,
                body: row.get(6)?,
                answering: row.get(7)?,
                in_reply_to: row.get(8)?,
                refs: row.get(9)?,
                saved_id: row.get(10)?,
                version: row.get(11)?,
                state: row.get(12)?,
                files: Vec::new(),
            })
        })
        .optional()?;
    let Some(mut draft) = draft else {
        return Ok(None);
    };
    draft.files = conn
        .prepare_cached(
            "SELECT filename, mime_type, cache_key, source_id, section FROM draft_files \
             WHERE draft_id = ?1 ORDER BY id",
        )?
        .query_map([id], |row| {
            Ok(PendingFile {
                filename: row.get(0)?,
                mime_type: row.get(1)?,
                key: row.get(2)?,
                source: row.get(3)?,
                section: row.get(4)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(Some(draft))
}

/// Starts sending a queued draft, unless the send was taken back meanwhile.
///
/// # Returns
///
/// Whether the draft is now being sent.
///
/// # Errors
///
/// Returns the database error.
pub fn begin_sending(conn: &Connection, id: DraftId) -> rusqlite::Result<bool> {
    let changed = conn
        .prepare_cached("UPDATE drafts SET state = 'sending' WHERE id = ?1 AND state = 'queued'")?
        .execute([id])?;
    Ok(changed == 1)
}

/// Gives a draft that could not be sent back to the user, with the reason.
///
/// # Errors
///
/// Returns the database error.
pub fn send_failed(conn: &Connection, id: DraftId, reason: &str) -> rusqlite::Result<()> {
    conn.prepare_cached("UPDATE drafts SET state = 'editing', error = ?2 WHERE id = ?1")?
        .execute(params![id, reason])?;
    Ok(())
}

/// Forgets a draft that was sent.
///
/// # Errors
///
/// Returns the database error.
pub fn sent(conn: &Connection, id: DraftId) -> rusqlite::Result<()> {
    conn.prepare_cached("DELETE FROM drafts WHERE id = ?1")?
        .execute([id])?;
    Ok(())
}

/// What became of a draft while its copy was being written to the Drafts folder.
#[derive(Debug, PartialEq, Eq)]
pub enum Copied {
    /// It is still there; the earlier copy (this Message-ID), if any, is to be deleted.
    Replaced(Option<String>),
    /// It was discarded or sent meanwhile: the new copy is to be deleted too.
    Gone,
}

/// Records that `version` of a draft was copied to the Drafts folder as `saved_id`.
///
/// # Errors
///
/// Returns the database error.
pub fn copied(
    conn: &Connection,
    id: DraftId,
    saved_id: &str,
    version: i64,
    now: i64,
) -> rusqlite::Result<Copied> {
    let previous: Option<String> = conn
        .prepare_cached("SELECT saved_id FROM drafts WHERE id = ?1")?
        .query_row([id], |row| row.get(0))
        .optional()?
        .flatten();
    let changed = conn
        .prepare_cached(
            "UPDATE drafts SET saved_id = ?2, saved_version = ?3, saved_at = ?4 \
             WHERE id = ?1 AND state = 'editing'",
        )?
        .execute(params![id, saved_id, version, now])?;
    Ok(if changed == 1 {
        Copied::Replaced(previous.filter(|previous| previous != saved_id))
    } else {
        Copied::Gone
    })
}

/// After a restart: a send that was under way may or may not have reached the server, so
/// its draft goes back to the user with a warning; sends whose job was lost are found
/// again, and so are drafts whose latest version has no copy yet.
///
/// # Errors
///
/// Returns the database error.
pub fn recover(conn: &Connection) -> rusqlite::Result<Recovered> {
    conn.prepare_cached("UPDATE drafts SET state = 'editing', error = ?1 WHERE state = 'sending'")?
        .execute([
            "Sending was interrupted when rsmail restarted. Check Sent before sending it again.",
        ])?;
    let select = |sql: &str| -> rusqlite::Result<Vec<(AccountId, DraftId)>> {
        conn.prepare(sql)?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
    };
    let queued = select("SELECT account_id, id FROM drafts WHERE state = 'queued'")?;
    let unsaved = select(
        "SELECT account_id, id FROM drafts \
         WHERE state = 'editing' AND version > coalesce(saved_version, 0)",
    )?;
    Ok(Recovered { queued, unsaved })
}

/// The drafts with work left after a restart, each with its account.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Recovered {
    /// Waiting to be sent.
    pub queued: Vec<(AccountId, DraftId)>,
    /// Changed since their last copy to the Drafts folder.
    pub unsaved: Vec<(AccountId, DraftId)>,
}

/// Someone the user can write to, for address suggestions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Contact {
    name: String,
    email: String,
}

/// The people in `user`'s mail, those written to first, then those heard from most.
///
/// # Errors
///
/// Returns the database error.
pub fn contacts(conn: &Connection, user: UserId) -> rusqlite::Result<Vec<Contact>> {
    let own: HashSet<String> = conn
        .prepare_cached("SELECT lower(email) FROM accounts WHERE user_id = ?1")?
        .query_map([user], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    // Address (lowercase) -> (name, score, latest date).
    let mut found: HashMap<String, (Contact, i64, i64)> = HashMap::new();
    let mut add = |name: &str, email: &str, score: i64, date: i64| {
        let key = email.trim().to_lowercase();
        let local = key.split('@').next().unwrap_or_default();
        if !key.contains('@') || own.contains(&key) || NO_REPLY.iter().any(|no| local.contains(no))
        {
            return;
        }
        let entry = found.entry(key).or_insert_with(|| {
            (
                Contact {
                    name: String::new(),
                    email: email.trim().to_owned(),
                },
                0,
                i64::MIN,
            )
        });
        entry.1 = entry.1.saturating_add(score);
        // The latest name wins: people fix how their name is spelled.
        if date >= entry.2 && !name.trim().is_empty() {
            name.trim().clone_into(&mut entry.0.name);
            entry.2 = date;
        }
    };
    // In SQLite, a bare column next to max() takes its value from the row with the maximum,
    // so the name is the one of the latest message.
    let senders: Vec<(String, String, i64, i64)> = conn
        .prepare_cached(
            "SELECT m.from_name, m.from_addr, count(*), max(m.date) FROM messages m \
             JOIN accounts a ON a.id = m.account_id \
             WHERE a.user_id = ?1 AND m.from_addr <> '' GROUP BY lower(m.from_addr)",
        )?
        .query_map([user], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<Result<_, _>>()?;
    for (name, email, count, date) in senders {
        add(&name, &email, count, date);
    }
    let written: Vec<(String, String, i64)> = conn
        .prepare_cached(
            "SELECT m.to_addrs, m.cc_addrs, m.date FROM messages m \
             JOIN accounts a ON a.id = m.account_id WHERE a.user_id = ?1 AND EXISTS \
             (SELECT 1 FROM folder_messages fm JOIN folders f ON f.id = fm.folder_id \
              WHERE fm.message_id = m.id AND f.role = 'sent')",
        )?
        .query_map([user], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<_, _>>()?;
    for (to, cc, date) in written {
        for recipient in compose::recipients(&to)
            .into_iter()
            .chain(compose::recipients(&cc))
        {
            add(&recipient.name, &recipient.address, SENT_WEIGHT, date);
        }
    }
    let mut ranked: Vec<(Contact, i64, i64)> = found.into_values().collect();
    ranked.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then(b.2.cmp(&a.2))
            .then_with(|| a.0.email.cmp(&b.0.email))
    });
    Ok(ranked
        .into_iter()
        .take(MAX_CONTACTS)
        .map(|(contact, _, _)| contact)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_pool;

    struct Fixture {
        user: UserId,
        account: AccountId,
        message: MessageId,
    }

    /// A user with an account (joe@example.com, signed "Joe") and one stored message from
    /// Ann to Joe and Bob, copied to Carl, with a file.
    fn fixture(conn: &Connection) -> Fixture {
        let user: UserId = conn
            .query_row(
                "INSERT INTO users (username) VALUES ('joe') RETURNING id",
                [],
                |row| row.get(0),
            )
            .expect("user");
        let account: AccountId = conn
            .query_row(
                "INSERT INTO accounts (user_id, label, email, display_name, login, \
                 password_enc, imap_host, imap_port, smtp_host, smtp_port, signature) \
                 VALUES (?1, 'Mail', 'joe@example.com', 'Joe', 'joe', X'', 'imap.x', 993, \
                 'smtp.x', 465, 'Joe\nexample.com') RETURNING id",
                [user],
                |row| row.get(0),
            )
            .expect("account");
        let message: MessageId = conn
            .query_row(
                "INSERT INTO messages (account_id, message_id, date, subject, from_name, \
                 from_addr, to_addrs, cc_addrs, snippet, text_body, has_attachments, size, \
                 refs) VALUES (?1, 'm2@x.org', 0, 'Lunch', 'Ann', 'ann@x.org', \
                 'Joe <JOE@example.com>, Doe, Bob <bob@x.org>', 'carl@x.org', '', \
                 'Noon?\n\nAnn', 1, 0, '<m1@x.org>') RETURNING id",
                [account],
                |row| row.get(0),
            )
            .expect("message");
        conn.execute(
            "INSERT INTO attachments (message_id, section, filename, mime_type, size) \
             VALUES (?1, '2', 'menu.pdf', 'application/pdf', 10)",
            [message],
        )
        .expect("attachment");
        Fixture {
            user,
            account,
            message,
        }
    }

    fn start(conn: &Connection, fixture: &Fixture, kind: Kind) -> DraftView {
        let input = NewDraft {
            account: fixture.account,
            kind,
            message: Some(fixture.message),
            date_text: "Tue, Dec 15 at 10:00".to_owned(),
            to: String::new(),
            cc: String::new(),
            bcc: String::new(),
            subject: String::new(),
            body: String::new(),
        };
        create(conn, fixture.user, &input, 100).expect("draft created")
    }

    #[test]
    fn a_reply_goes_to_the_sender_above_the_quote() {
        let pool = test_pool();
        let conn = pool.get().expect("connection");
        let fixture = fixture(&conn);
        let draft = start(&conn, &fixture, Kind::Reply);
        assert_eq!(draft.to, "Ann <ann@x.org>");
        assert_eq!(draft.cc, "");
        assert_eq!(draft.subject, "Re: Lunch");
        assert_eq!(
            draft.body,
            "\n\n-- \nJoe\nexample.com\n\nOn Tue, Dec 15 at 10:00, Ann <ann@x.org> wrote:\n\
             > Noon?\n>\n> Ann"
        );
        let pending = pending(&conn, draft.id).expect("loaded").expect("there");
        assert_eq!(pending.in_reply_to.as_deref(), Some("<m2@x.org>"));
        assert_eq!(pending.refs.as_deref(), Some("<m1@x.org> <m2@x.org>"));
        assert_eq!(pending.answering, Some(fixture.message));
    }

    #[test]
    fn reply_all_adds_everyone_but_the_account_itself() {
        let pool = test_pool();
        let conn = pool.get().expect("connection");
        let fixture = fixture(&conn);
        let draft = start(&conn, &fixture, Kind::ReplyAll);
        assert_eq!(draft.to, "Ann <ann@x.org>, \"Doe, Bob\" <bob@x.org>");
        assert_eq!(draft.cc, "carl@x.org");
    }

    #[test]
    fn a_forward_keeps_the_files_and_starts_without_recipients() {
        let pool = test_pool();
        let conn = pool.get().expect("connection");
        let fixture = fixture(&conn);
        let draft = start(&conn, &fixture, Kind::Forward);
        assert_eq!(draft.to, "");
        assert_eq!(draft.subject, "Fwd: Lunch");
        assert!(
            draft
                .body
                .contains("---------- Forwarded message ---------\nFrom: Ann <ann@x.org>\n"),
            "{}",
            draft.body
        );
        assert_eq!(draft.files.len(), 1);
        let pending = pending(&conn, draft.id).expect("loaded").expect("there");
        assert_eq!(pending.answering, None);
        assert_eq!(pending.files[0].source, Some(fixture.message));
        assert_eq!(pending.files[0].section.as_deref(), Some("2"));
    }

    #[test]
    fn a_queued_draft_cannot_change_until_the_send_is_undone() {
        let pool = test_pool();
        let conn = pool.get().expect("connection");
        let fixture = fixture(&conn);
        let draft = start(&conn, &fixture, Kind::Reply);
        let typed = DraftInput {
            to: "ann@x.org, nobody".to_owned(),
            ..DraftInput::default()
        };
        update(&conn, fixture.user, draft.id, &typed, 120).expect("saved");
        assert!(matches!(
            queue_send(&conn, fixture.user, draft.id),
            Err(DraftError::Compose(ComposeError::BadAddress(_)))
        ));
        let fixed = DraftInput {
            to: "ann@x.org".to_owned(),
            ..DraftInput::default()
        };
        let saved = update(&conn, fixture.user, draft.id, &fixed, 200).expect("saved");
        assert!(saved.copy_due, "more than a minute since the draft started");
        queue_send(&conn, fixture.user, draft.id).expect("queued");
        assert!(matches!(
            update(&conn, fixture.user, draft.id, &fixed, 201),
            Err(DraftError::Conflict(_))
        ));
        undo_send(&conn, fixture.user, draft.id).expect("undone");
        queue_send(&conn, fixture.user, draft.id).expect("queued again");
        assert!(begin_sending(&conn, draft.id).expect("started"));
        assert!(matches!(
            undo_send(&conn, fixture.user, draft.id),
            Err(DraftError::Conflict(_))
        ));
    }

    #[test]
    fn a_copy_replaces_the_last_unless_the_draft_went_meanwhile() {
        let pool = test_pool();
        let conn = pool.get().expect("connection");
        let fixture = fixture(&conn);
        let draft = start(&conn, &fixture, Kind::New);
        update(&conn, fixture.user, draft.id, &DraftInput::default(), 110).expect("saved");
        assert!(
            close(&conn, fixture.user, draft.id)
                .expect("closed")
                .copy_due
        );
        assert_eq!(
            copied(&conn, draft.id, "c1@x", 1, 120).expect("recorded"),
            Copied::Replaced(None)
        );
        assert!(
            !close(&conn, fixture.user, draft.id)
                .expect("closed")
                .copy_due
        );
        assert_eq!(
            copied(&conn, draft.id, "c2@x", 1, 130).expect("recorded"),
            Copied::Replaced(Some("c1@x".to_owned()))
        );
        let (_, saved_id) = delete(&conn, fixture.user, draft.id).expect("discarded");
        assert_eq!(saved_id.as_deref(), Some("c2@x"));
        assert_eq!(
            copied(&conn, draft.id, "c3@x", 1, 140).expect("recorded"),
            Copied::Gone
        );
    }

    #[test]
    fn a_saved_draft_opens_as_itself() {
        let pool = test_pool();
        let conn = pool.get().expect("connection");
        let fixture = fixture(&conn);
        // The stored message plays the copy of a draft in the Drafts folder.
        let opened = for_message(&conn, fixture.user, fixture.message, 100).expect("opened");
        assert_eq!(opened.to, "Joe <JOE@example.com>, \"Doe, Bob\" <bob@x.org>");
        assert_eq!(opened.body, "Noon?\n\nAnn");
        assert!(
            !close(&conn, fixture.user, opened.id)
                .expect("closed")
                .copy_due
        );
        let again = for_message(&conn, fixture.user, fixture.message, 200).expect("opened");
        assert_eq!(again.id, opened.id);
    }

    #[test]
    fn contacts_rank_people_written_to_first_and_skip_robots() {
        let pool = test_pool();
        let conn = pool.get().expect("connection");
        let fixture = fixture(&conn);
        conn.execute(
            "INSERT INTO messages (account_id, date, subject, from_name, from_addr, to_addrs, \
             cc_addrs, snippet, has_attachments, size) VALUES \
             (?1, 5, 'a', 'Ann B.', 'ANN@x.org', '', '', '', 0, 0), \
             (?1, 6, 'b', 'Shop', 'no-reply@shop.com', '', '', '', 0, 0)",
            [fixture.account],
        )
        .expect("messages");
        let folder: i64 = conn
            .query_row(
                "INSERT INTO folders (account_id, name, display_name, depth, position, role) \
                 VALUES (?1, 'Sent', 'Sent', 0, 0, 'sent') RETURNING id",
                [fixture.account],
                |row| row.get(0),
            )
            .expect("folder");
        conn.execute(
            "INSERT INTO folder_messages (folder_id, uid, message_id, date, flags) \
             VALUES (?1, 1, ?2, 0, 0)",
            params![folder, fixture.message],
        )
        .expect("linked");
        let found = contacts(&conn, fixture.user).expect("contacts");
        let emails: Vec<&str> = found.iter().map(|contact| contact.email.as_str()).collect();
        // Bob and Carl were written to (the message is in Sent); Ann wrote twice, and her
        // latest message spells her address and name differently.
        assert_eq!(emails, ["bob@x.org", "carl@x.org", "ANN@x.org"]);
        assert_eq!(found[0].name, "Doe, Bob");
        assert_eq!(found[2].name, "Ann B.");
    }
}
