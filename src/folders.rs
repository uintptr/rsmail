//! Creating, renaming and deleting folders on the mail server.
//!
//! Everything here checks the server's own list of folders first, since the stored one may
//! be behind. A change takes two steps: the first works out what to ask for and whether it can
//! be, and the second can be run again with that after a connection dropped halfway, as what it
//! then finds done was its own doing. Nothing is stored here; the worker does that (jobs.rs).

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::mail::MailError;
use crate::mime;
use crate::remote::{self, Flags, FolderKind, MailStore, RemoteFolder, Role};

/// Longest name a folder can be given, in characters.
const MAX_NAME_CHARS: usize = 100;
/// Messages moved to Trash per command when a folder is deleted.
const MOVE_BATCH: usize = 500;

/// Why a change was not made. The messages are shown to the user.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Refusal {
    /// The name is empty.
    #[error("Enter a name.")]
    NoName,
    /// The name is longer than `MAX_NAME_CHARS`.
    #[error("A folder name can have up to 100 characters.")]
    LongName,
    /// The name has a line break or another control character.
    #[error("A folder name cannot have line breaks or tabs.")]
    ControlCharacter,
    /// The name has the character the server puts between a folder and the one it is in.
    #[error("A folder name on this mail server cannot have \u{201c}{0}\u{201d} in it.")]
    Delimiter(String),
    /// The server has no folders inside folders.
    #[error("This mail server cannot put a folder inside another.")]
    Flat,
    /// There is a folder with that name already.
    #[error("There is already a folder called {0} there.")]
    Exists(String),
    /// The name is one that another special folder would lose its role to.
    #[error("Mail apps may take a folder called {name} for {special}. Choose another name.")]
    Reserved {
        /// The name.
        name: String,
        /// The special folder's name.
        special: String,
    },
    /// The folder is gone from the server.
    #[error("The folder is no longer on the mail server.")]
    Gone,
    /// The folder to put it in is gone from the server.
    #[error("The folder to put it in is no longer on the mail server.")]
    ParentGone,
    /// The folder would go inside itself.
    #[error("A folder cannot go inside itself.")]
    InsideItself,
    /// The folder has a special purpose (the inbox, Sent, Trash, ...).
    #[error("Special folders cannot be renamed or deleted.")]
    Special,
    /// A folder inside it has a special purpose, which it may lose with its name.
    #[error("It cannot be renamed or moved, because the special folder {0} is inside it.")]
    HoldsSpecial(String),
    /// The folder has another inside it, which would be left behind.
    #[error("Delete its subfolder {0} first.")]
    HasSubfolder(String),
    /// The account has no Trash for the folder's messages to go to.
    #[error("There is no Trash folder for its messages. Move them to another folder first.")]
    NoTrash,
    /// The folder holds messages, and the server is a [`FolderKind::Sticky`] one: were the
    /// deletion refused, messages moved to Trash and back would be there several times.
    #[error("This mail server can only delete an empty folder. Move or delete its messages first.")]
    HoldsMail,
    /// The server took the change, but no folder it lists can be the one it made.
    #[error("The mail server made the change, but does not list the folder.")]
    Unlisted,
}

/// What came of asking the server for a change. The outer error is a failure to talk to it,
/// or its refusal, and the inner one a change that was not asked for, so a caller that tries
/// again after the first does not for the second.
pub type Attempt<T> = Result<Result<T, Refusal>, MailError>;

/// Where a renamed folder goes. Generic over how the folder it goes in is given: by its id
/// in a request, by its name on the server once looked up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Spot<F> {
    /// It stays where it is.
    Stay,
    /// The top level.
    Top,
    /// Inside another folder.
    Inside(F),
}

/// The whole name a folder is to get, as the server spells it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    /// The name to ask for.
    pub path: String,
    /// The name to ask for if the server refuses that one. Some servers keep every folder under
    /// the inbox ("INBOX.Work"), and only their refusal tells.
    pub under_inbox: Option<String>,
}

/// What the deletion of a folder does to its messages, noted before the first one moves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Emptying {
    /// Where they go: Trash, as the server spells it.
    pub trash: String,
    /// The highest UID Trash had given out. Those above it are the folder's messages.
    pub mark: u32,
    /// How many messages the folder held.
    pub held: u32,
}

/// A folder that was renamed, and those inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renamed {
    /// Each folder's old and new name on the server, outer folders first.
    pub names: Vec<(String, String)>,
    /// Every folder now on the server.
    pub listed: Vec<RemoteFolder>,
}

/// Tidies a folder name the user typed, and checks what can be checked without the server.
///
/// # Errors
///
/// Returns a `Refusal` for a name that is empty, too long or has control characters.
pub fn clean_name(name: &str) -> Result<String, Refusal> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Refusal::NoName);
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(Refusal::LongName);
    }
    if name.chars().any(char::is_control) {
        return Err(Refusal::ControlCharacter);
    }
    Ok(name.to_owned())
}

/// The folder listed as `name`. The inbox is the same in upper and lower case.
fn find<'a>(listed: &'a [RemoteFolder], name: &str) -> Option<&'a RemoteFolder> {
    listed.iter().find(|folder| {
        folder.name == name
            || (folder.role == Some(Role::Inbox) && folder.name.eq_ignore_ascii_case(name))
    })
}

/// The part of `name` below the folder `outer`, with the delimiter before it: `/b/c` of
/// `a/b/c` in `a`. `None` if it is not inside that folder.
fn below<'a>(name: &'a str, outer: &RemoteFolder) -> Option<&'a str> {
    let rest = name.strip_prefix(outer.name.as_str())?;
    rest.starts_with(outer.delimiter()?).then_some(rest)
}

/// A folder's own name, as the user knows it.
fn own_name(folder: &RemoteFolder) -> String {
    let own = folder.segments().last().copied().unwrap_or_default();
    mime::decode_folder_name(own)
}

fn inbox(listed: &[RemoteFolder]) -> Option<&RemoteFolder> {
    listed
        .iter()
        .find(|folder| folder.role == Some(Role::Inbox))
}

/// The inbox, if the folders at the top level go in there as far as the list tells. Some
/// servers keep every folder under it ("INBOX.Work"), though rsmail shows them at the top
/// level, and may list folders that others share beside it. A special folder elsewhere says
/// that this is not such a server.
pub fn root(listed: &[RemoteFolder]) -> Option<&RemoteFolder> {
    let inbox = inbox(listed)?;
    let inner = |folder: &RemoteFolder| below(&folder.name, inbox).is_some();
    let mut others = listed.iter().filter(|folder| folder.name != inbox.name);
    let used = others.clone().any(inner);
    let only = others
        .all(|folder| inner(folder) || (folder.role.is_none() && folder.segments().len() > 1));
    (used && only).then_some(inbox)
}

/// What the user called a folder, as the server spells it.
fn spelled(name: &str, delimiter: Option<&str>) -> Result<String, Refusal> {
    match delimiter {
        Some(delimiter) if name.contains(delimiter) => {
            Err(Refusal::Delimiter(delimiter.to_owned()))
        }
        _ => Ok(mime::encode_folder_name(name)),
    }
}

/// Checks that a folder can get the whole name `path`, which the user typed as `name`.
fn vacant(
    listed: &[RemoteFolder],
    path: String,
    delimiter: Option<&str>,
    name: &str,
) -> Result<String, Refusal> {
    if find(listed, &path).is_some() {
        return Err(Refusal::Exists(name.to_owned()));
    }
    let folder = RemoteFolder {
        name: path,
        delimiter: delimiter.map(str::to_owned),
        ..RemoteFolder::default()
    };
    match remote::displaced(listed, &folder) {
        Some(special) => Err(Refusal::Reserved {
            name: name.to_owned(),
            special: own_name(special),
        }),
        None => Ok(folder.name),
    }
}

impl Target {
    fn only(path: String) -> Self {
        Self {
            path,
            under_inbox: None,
        }
    }

    /// The target of a folder called `name` at the top level.
    fn at_top(listed: &[RemoteFolder], name: &str) -> Result<Self, Refusal> {
        let inbox = inbox(listed);
        // The inbox's comes first, as folders that others share may have another.
        let delimiter = inbox
            .into_iter()
            .chain(listed)
            .find_map(RemoteFolder::delimiter);
        let path = vacant(listed, spelled(name, delimiter)?, delimiter, name)?;
        // One other folder there shows that the server takes them.
        let unsure = listed
            .iter()
            .all(|folder| folder.role == Some(Role::Inbox) || folder.segments().len() > 1);
        let Some((inbox, delimiter)) = inbox.zip(delimiter).filter(|_| unsure) else {
            return Ok(Self::only(path));
        };
        let inner = format!("{}{delimiter}{path}", inbox.name);
        let under_inbox = match vacant(listed, inner, Some(delimiter), name) {
            Err(refusal) if root(listed).is_some() => return Err(refusal),
            // A folder there may well be another one.
            inner => inner.ok(),
        };
        Ok(Self { path, under_inbox })
    }

    /// The target of a folder called `name` inside `parent`.
    fn inside(listed: &[RemoteFolder], parent: &str, name: &str) -> Result<Self, Refusal> {
        let parent = find(listed, parent).ok_or(Refusal::ParentGone)?;
        let delimiter = parent.delimiter().ok_or(Refusal::Flat)?;
        let own = spelled(name, Some(delimiter))?;
        let path = format!("{}{delimiter}{own}", parent.name);
        vacant(listed, path, Some(delimiter), name).map(Self::only)
    }

    /// The folder that has the name already.
    fn find<'a>(&self, listed: &'a [RemoteFolder]) -> Option<&'a RemoteFolder> {
        find(listed, &self.path).or_else(|| find(listed, self.under_inbox.as_deref()?))
    }

    /// Asks the server for a change, with the other name if it refuses the first.
    ///
    /// # Returns
    ///
    /// The name it took.
    fn ask<F>(&self, mut change: F) -> Result<&str, MailError>
    where
        F: FnMut(&str) -> Result<(), MailError>,
    {
        match (change(&self.path), &self.under_inbox) {
            (Err(MailError::FolderRefused(_)), Some(inner)) => change(inner).map(|()| inner),
            (asked, _) => asked.map(|()| &self.path),
        }
        .map(String::as_str)
    }
}

/// The folder that a change gave the name `name`, where `before` and `after` are the server's
/// lists. A server may spell the name in its own way: then it is the one folder that is new, or
/// the outermost, as a renamed folder brings those inside it along.
fn appeared<'a>(
    before: &[RemoteFolder],
    after: &'a [RemoteFolder],
    name: &str,
) -> Option<&'a RemoteFolder> {
    let depth = |folder: &RemoteFolder| folder.segments().len();
    find(after, name).or_else(|| {
        let mut new: Vec<&RemoteFolder> = after
            .iter()
            .filter(|folder| find(before, &folder.name).is_none())
            .collect();
        new.sort_by_key(|folder| depth(folder));
        match new.as_slice() {
            [folder] => Some(*folder),
            [folder, next, ..] if depth(folder) < depth(next) => Some(*folder),
            _ => None,
        }
    })
}

/// Works out the whole name of a new folder.
///
/// # Arguments
///
/// * `store` - A session on the server
/// * `parent` - The folder to put it in, as the server spells it; `None` for the top level
/// * `name` - What the user called it
///
/// # Returns
///
/// The name to ask for, or why there can be no such folder.
///
/// # Errors
///
/// Returns the IMAP failure.
pub fn new_target(store: &mut dyn MailStore, parent: Option<&str>, name: &str) -> Attempt<Target> {
    let listed = store.folders()?;
    Ok(match parent {
        Some(parent) => Target::inside(&listed, parent, name),
        None => Target::at_top(&listed, name),
    })
}

/// Creates a folder, unless it is there: then an earlier try made it, and only the answer
/// was lost.
///
/// # Arguments
///
/// * `store` - A session on the server
/// * `target` - The folder's whole name, from [`new_target`]
///
/// # Returns
///
/// The name it got and every folder now on the server, or why the new one is not to be found.
///
/// # Errors
///
/// Returns `MailError::FolderRefused` if the server refuses, and other IMAP failures.
pub fn create(store: &mut dyn MailStore, target: &Target) -> Attempt<(String, Vec<RemoteFolder>)> {
    let before = store.folders()?;
    let asked = match target.find(&before) {
        Some(folder) => &folder.name,
        None => target.ask(|path| store.create_folder(path))?,
    };
    let listed = store.folders()?;
    let Some(made) = appeared(&before, &listed, asked).map(|folder| folder.name.clone()) else {
        return Ok(Err(Refusal::Unlisted));
    };
    store.set_subscribed(&made, true)?;
    Ok(Ok((made, listed)))
}

/// Works out the whole name the folder `from` gets; see [`rename_target`].
fn renamed(
    listed: &[RemoteFolder],
    from: &str,
    spot: &Spot<String>,
    name: &str,
) -> Result<Target, Refusal> {
    let folder = find(listed, from).ok_or(Refusal::Gone)?;
    if folder.role.is_some() {
        return Err(Refusal::Special);
    }
    let special = listed
        .iter()
        .find(|other| other.role.is_some() && below(&other.name, folder).is_some());
    if let Some(special) = special {
        return Err(Refusal::HoldsSpecial(own_name(special)));
    }
    match spot {
        Spot::Stay => {
            let delimiter = folder.delimiter();
            let own = spelled(name, delimiter)?;
            // What comes before the last delimiter is where the folder is.
            let outer = delimiter.and_then(|delimiter| {
                let (parent, _) = from.rsplit_once(delimiter)?;
                Some(format!("{parent}{delimiter}"))
            });
            let path = outer.unwrap_or_default() + &own;
            if path == from {
                return Ok(Target::only(path));
            }
            vacant(listed, path, delimiter, name).map(Target::only)
        }
        Spot::Top => Target::at_top(listed, name),
        Spot::Inside(parent) if parent == from || below(parent, folder).is_some() => {
            Err(Refusal::InsideItself)
        }
        Spot::Inside(parent) => Target::inside(listed, parent, name),
    }
}

/// Works out the whole name of a folder that is to be renamed, moved into another, or both.
///
/// # Arguments
///
/// * `store` - A session on the server
/// * `from` - The folder, as the server spells it
/// * `spot` - Where it goes
/// * `name` - What the user called it
///
/// # Returns
///
/// The name to ask for, which is `from` when nothing changes, or why the folder cannot be
/// renamed so.
///
/// # Errors
///
/// Returns the IMAP failure.
pub fn rename_target(
    store: &mut dyn MailStore,
    from: &str,
    spot: &Spot<String>,
    name: &str,
) -> Attempt<Target> {
    Ok(renamed(&store.folders()?, from, spot, name))
}

/// Renames a folder, unless an earlier try did and only the answer was lost. The folders
/// inside it come along.
///
/// # Arguments
///
/// * `store` - A session on the server
/// * `from` - The folder, as the server spells it
/// * `target` - Its new name, from [`rename_target`], which found no folder called that
///
/// # Returns
///
/// What the server now has, or why the folder cannot be renamed any more.
///
/// # Errors
///
/// Returns `MailError::FolderRefused` if the server refuses, and other IMAP failures.
pub fn rename(store: &mut dyn MailStore, from: &str, target: &Target) -> Attempt<Renamed> {
    let before = store.folders()?;
    let asked = match (find(&before, from), target.find(&before)) {
        (Some(_), None) => target.ask(|path| store.rename_folder(from, path))?,
        (None, Some(made)) => &made.name,
        (Some(_), Some(taken)) => return Ok(Err(Refusal::Exists(own_name(taken)))),
        (None, None) => return Ok(Err(Refusal::Gone)),
    };
    let listed = store.folders()?;
    let Some(made) = appeared(&before, &listed, asked) else {
        return Ok(Err(Refusal::Unlisted));
    };
    // Goes by what the server did, not by what it should do with the folders inside.
    let mut names: Vec<(String, String)> = listed
        .iter()
        .filter_map(|folder| {
            let rest = if folder.name == made.name {
                ""
            } else {
                below(&folder.name, made)?
            };
            Some((format!("{from}{rest}"), folder.name.clone()))
        })
        .filter(|(old, _)| find(&listed, old).is_none())
        .collect();
    names.sort_unstable();
    for (old, new) in &names {
        store.set_subscribed(old, false)?;
        store.set_subscribed(new, true)?;
    }
    Ok(Ok(Renamed { names, listed }))
}

/// Works out what deleting a folder does to its messages, and whether it can be deleted.
///
/// # Arguments
///
/// * `store` - A session on the server
/// * `name` - The folder, as the server spells it
///
/// # Returns
///
/// Where its messages go, or `None` if there are none to move: the folder is empty, gone
/// already, or a label (Gmail), whose messages stay in All Mail. A `Refusal` says why the folder
/// cannot be deleted.
///
/// # Errors
///
/// Returns the IMAP failure.
pub fn emptying(store: &mut dyn MailStore, name: &str) -> Attempt<Option<Emptying>> {
    let listed = store.folders()?;
    let Some(folder) = find(&listed, name) else {
        return Ok(Ok(None));
    };
    if folder.role.is_some() {
        return Ok(Err(Refusal::Special));
    }
    let subfolder = listed
        .iter()
        .find(|other| below(&other.name, folder).is_some());
    if let Some(subfolder) = subfolder {
        return Ok(Err(Refusal::HasSubfolder(own_name(subfolder))));
    }
    if store.folder_kind() == FolderKind::Label {
        return Ok(Ok(None));
    }
    let held = store.examine(name)?.messages;
    let trash = listed
        .iter()
        .find(|folder| folder.role == Some(Role::Trash));
    Ok(match (store.folder_kind(), trash) {
        (FolderKind::Sticky, _) if store.holds_mail()? => Err(Refusal::HoldsMail),
        (FolderKind::Sticky, _) => Ok(None),
        (_, Some(trash)) => {
            // A server that does not say gets no mail back from Trash, nor marked read there.
            let next = store.examine(&trash.name)?.uid_next;
            Ok(Some(Emptying {
                trash: trash.name.clone(),
                mark: next.map_or(u32::MAX, |next| next.saturating_sub(1)),
                held,
            }))
        }
        (_, None) if held > 0 => Err(Refusal::NoTrash),
        (_, None) => Ok(None),
    })
}

/// Moves every message of the folder `name` to `trash`, with those that arrive meanwhile.
fn move_out(store: &mut dyn MailStore, name: &str, trash: &str) -> Result<(), MailError> {
    // UIDs only grow, so what is above the last one moved is new.
    let mut last = 0;
    loop {
        store.examine(name)?;
        let uids = store.uids_after(last)?;
        let Some(highest) = uids.last() else {
            return Ok(());
        };
        for batch in uids.chunks(MOVE_BATCH) {
            store.move_messages(name, batch, trash)?;
        }
        last = *highest;
    }
}

/// The messages in Trash that came from the folder.
fn moved(store: &mut dyn MailStore, emptying: &Emptying) -> Result<Vec<u32>, MailError> {
    store.examine(&emptying.trash)?;
    store.uids_after(emptying.mark)
}

/// Moves the messages that went from the folder `name` to Trash back.
///
/// # Returns
///
/// Whether they are all back. They stay when they are not as many as are missing: another app
/// has put mail in Trash meanwhile, or taken some out.
fn put_back(store: &mut dyn MailStore, name: &str, emptying: &Emptying) -> Result<bool, MailError> {
    let left = store.examine(name)?.messages;
    let uids = moved(store, emptying)?;
    if u32::try_from(uids.len()).ok() != emptying.held.checked_sub(left) {
        return Ok(false);
    }
    for batch in uids.chunks(MOVE_BATCH) {
        store.move_messages(&emptying.trash, batch, name)?;
    }
    Ok(true)
}

/// Moves a folder's messages to Trash and deletes it, or leaves all as it was.
fn empty_and_delete(
    store: &mut dyn MailStore,
    name: &str,
    emptying: &Emptying,
) -> Result<(), MailError> {
    let deleted = move_out(store, name, &emptying.trash).and_then(|()| store.delete_folder(name));
    match deleted {
        Err(error) if !error.is_lost() => Err(match put_back(store, name, emptying) {
            Ok(true) => error,
            // The next try finds where this one stopped.
            Err(lost) if lost.is_lost() => lost,
            _ => MailError::LeftInTrash(Box::new(error)),
        }),
        other => other,
    }
}

/// Marks the messages that came to Trash from a deleted folder read, as deleted mail is. Not
/// before it is deleted: a folder that stays keeps its unread mail unread.
fn mark_read(store: &mut dyn MailStore, emptying: &Emptying) -> Result<(), MailError> {
    let marked = moved(store, emptying).and_then(|uids| {
        uids.chunks(MOVE_BATCH)
            .try_for_each(|batch| store.set_flags(&emptying.trash, batch, Flags::SEEN, true))
    });
    match marked {
        Err(error) if !error.is_lost() => {
            tracing::warn!("mail of a deleted folder stays unread in Trash: {error}");
            Ok(())
        }
        other => other,
    }
}

/// Deletes a folder, once every message in it has been moved to Trash. It takes up what an
/// earlier try left, also when only the answer was lost.
///
/// # Arguments
///
/// * `store` - A session on the server
/// * `name` - The folder, as the server spells it
/// * `emptying` - Where its messages go, from [`emptying`]
///
/// # Returns
///
/// Every folder now on the server.
///
/// # Errors
///
/// Returns the IMAP failure or the server's refusal. After a refusal the folder is still there
/// with its messages, unless the error is `MailError::LeftInTrash`.
pub fn delete(
    store: &mut dyn MailStore,
    name: &str,
    emptying: Option<&Emptying>,
) -> Result<Vec<RemoteFolder>, MailError> {
    let there = find(&store.folders()?, name).is_some();
    match emptying {
        Some(emptying) => {
            if there {
                empty_and_delete(store, name, emptying)?;
            }
            mark_read(store, emptying)?;
        }
        None if there => store.delete_folder(name)?,
        None => {}
    }
    store.set_subscribed(name, false)?;
    store.folders()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::fake::{FakeFolder, FakeMessage, FakeStore};

    fn listed(names: &[&str], delimiter: Option<&str>) -> Vec<RemoteFolder> {
        names
            .iter()
            .map(|name| RemoteFolder {
                name: (*name).to_owned(),
                delimiter: delimiter.map(str::to_owned),
                role: (*name == "INBOX").then_some(Role::Inbox),
                ..RemoteFolder::default()
            })
            .collect()
    }

    /// A server with an inbox, a Trash, and ordinary folders called `names`.
    fn server(names: &[&str]) -> FakeStore {
        let special = [
            FakeFolder::new("INBOX", Some(Role::Inbox)),
            FakeFolder::new("Trash", Some(Role::Trash)),
        ];
        let ordinary = names.iter().map(|name| FakeFolder::new(name, None));
        FakeStore::new(special.into_iter().chain(ordinary).collect())
    }

    fn names(store: &FakeStore) -> Vec<&str> {
        store
            .folders
            .iter()
            .map(|folder| folder.name.as_str())
            .collect()
    }

    /// The Message-IDs in the folder `name`, and whether each is read.
    fn held(store: &FakeStore, name: &str) -> Vec<(String, bool)> {
        store
            .folders
            .iter()
            .filter(|folder| folder.name == name)
            .flat_map(|folder| &folder.messages)
            .map(|message| {
                let id = message
                    .header
                    .split_once('>')
                    .map_or("", |(start, _)| start);
                (
                    id.replace("Message-ID: <", ""),
                    message.flags.contains(Flags::SEEN),
                )
            })
            .collect()
    }

    #[test]
    fn names_are_tidied_and_checked() {
        assert_eq!(
            clean_name("  Receipts 2026 "),
            Ok("Receipts 2026".to_owned())
        );
        assert_eq!(clean_name(" "), Err(Refusal::NoName));
        assert_eq!(clean_name("a\nb"), Err(Refusal::ControlCharacter));
        assert_eq!(clean_name(&"é".repeat(100)), Ok("é".repeat(100)));
        assert_eq!(clean_name(&"é".repeat(101)), Err(Refusal::LongName));
    }

    /// A target without a second name.
    fn only(path: &str) -> Target {
        Target::only(path.to_owned())
    }

    /// Deletes a folder in both steps.
    fn delete_folder(store: &mut FakeStore, name: &str) -> Attempt<Vec<RemoteFolder>> {
        match emptying(store, name)? {
            Ok(emptying) => delete(store, name, emptying.as_ref()).map(Ok),
            Err(refusal) => Ok(Err(refusal)),
        }
    }

    #[test]
    fn a_target_follows_the_servers_layout() {
        let plain = listed(&["INBOX", "Work", "INBOX/Old"], Some("/"));
        let flat = listed(&["INBOX", "Work"], None);
        // The first folder listed is one that others share, with a delimiter of its own.
        let mut mixed = listed(&["shared/team", "INBOX", "Work"], Some("."));
        mixed[0].delimiter = Some("/".to_owned());

        assert_eq!(Target::at_top(&plain, "Reçus"), Ok(only("Re&AOc-us")));
        assert_eq!(
            Target::inside(&plain, "Work", "2026"),
            Ok(only("Work/2026"))
        );
        assert_eq!(Target::at_top(&flat, "a/b"), Ok(only("a/b")));
        assert_eq!(Target::inside(&flat, "Work", "2026"), Err(Refusal::Flat));
        assert_eq!(
            Target::inside(&plain, "Gone", "x"),
            Err(Refusal::ParentGone)
        );
        assert_eq!(Target::inside(&mixed, "Work", "a/b"), Ok(only("Work.a/b")));
        assert_eq!(
            Target::inside(&mixed, "shared/team", "a.b"),
            Ok(only("shared/team/a.b"))
        );
        assert_eq!(
            Target::at_top(&mixed, "Acme Inc."),
            Err(Refusal::Delimiter(".".to_owned()))
        );
    }

    #[test]
    fn a_top_level_that_no_folder_shows_is_tried_before_the_inbox() {
        let either = |name: &str, inner: &str| {
            Ok(Target {
                path: name.to_owned(),
                under_inbox: Some(inner.to_owned()),
            })
        };
        // Everything is under the inbox, but for a folder others share.
        let nested = listed(&["INBOX", "INBOX.Work", "shared.team"], Some("."));
        let fresh = listed(&["INBOX"], Some("."));
        // Gmail: its own folders are in one that cannot be opened, and so is not listed.
        let mut gmail = listed(&["INBOX", "INBOX/Old", "[Gmail]/Trash"], Some("/"));
        gmail[2].role = Some(Role::Trash);

        assert_eq!(
            Target::at_top(&nested, "News"),
            either("News", "INBOX.News")
        );
        assert_eq!(Target::at_top(&fresh, "News"), either("News", "INBOX.News"));
        assert_eq!(Target::at_top(&gmail, "News"), either("News", "INBOX/News"));
        assert_eq!(
            Target::at_top(&nested, "Work"),
            Err(Refusal::Exists("Work".to_owned()))
        );
        assert_eq!(Target::at_top(&gmail, "Old"), Ok(only("Old")));
        assert_eq!(root(&nested), Some(&nested[0]));
        assert_eq!(root(&fresh), None);
        assert_eq!(root(&gmail), None);
    }

    #[test]
    fn a_new_folder_is_created_once_and_subscribed() {
        let mut store = server(&["Work"]);

        let target = new_target(&mut store, Some("Work"), "Alerts").expect("listed");
        let target = target.expect("a name that can be used");
        create(&mut store, &target)
            .expect("the server answers")
            .expect("created");
        // As when the answer was lost and the change is tried again.
        let (made, after) = create(&mut store, &target)
            .expect("the server answers")
            .expect("there already");
        let again = new_target(&mut store, Some("Work"), "Alerts").expect("listed");

        assert_eq!((target.path, made.as_str()), (made.clone(), "Work/Alerts"));
        assert_eq!(names(&store), ["INBOX", "Trash", "Work", "Work/Alerts"]);
        assert_eq!(after.len(), 4);
        assert_eq!(store.subscribed, ["Work/Alerts"]);
        assert_eq!(again, Err(Refusal::Exists("Alerts".to_owned())));
        assert_eq!(
            new_target(&mut store, None, "inbox").expect("listed"),
            Err(Refusal::Exists("inbox".to_owned()))
        );
    }

    #[test]
    fn a_name_the_server_spells_its_own_way_is_found() {
        let mut store = server(&["Work", "Work/Alerts"]);
        store.respelling = Some(("Job".to_owned(), "JOB".to_owned()));
        let target = |name: &str| Target::only(name.to_owned());

        let created = create(&mut store, &target("Jobs")).expect("the server answers");
        let renamed = rename(&mut store, "Work", &target("Job")).expect("the server answers");
        // Two at once: one of them came from elsewhere, and nothing tells which.
        let before = listed(&["INBOX"], Some("/"));
        let after = listed(&["INBOX", "JOB", "News"], Some("/"));

        assert_eq!(created.map(|(name, _)| name), Ok("JOBs".to_owned()));
        assert_eq!(
            renamed.map(|renamed| renamed.names),
            Ok(vec![
                ("Work".to_owned(), "JOB".to_owned()),
                ("Work/Alerts".to_owned(), "JOB/Alerts".to_owned())
            ])
        );
        assert_eq!(appeared(&before, &after, "Job"), None);
    }

    #[test]
    fn a_renamed_folder_takes_its_subfolders_along() {
        let mut store = server(&["Work", "Work/Alerts", "Workshop", "Home"]);
        let into = Spot::Inside("Home".to_owned());
        let renamed = |from: &str, to: &str| (from.to_owned(), to.to_owned());

        let target = rename_target(&mut store, "Work", &into, "Job").expect("listed");
        let target = target.expect("a name that can be used");
        let first = rename(&mut store, "Work", &target).expect("renamed");
        // As when the answer was lost and the change is tried again.
        let again = rename(&mut store, "Work", &target).expect("renamed");

        let first = first.expect("can be renamed");
        assert_eq!(
            first.names,
            [
                renamed("Work", "Home/Job"),
                renamed("Work/Alerts", "Home/Job/Alerts")
            ]
        );
        assert_eq!(again, Ok(first));
        assert_eq!(
            names(&store),
            [
                "INBOX",
                "Trash",
                "Home/Job",
                "Home/Job/Alerts",
                "Workshop",
                "Home"
            ]
        );
        assert_eq!(store.subscribed, ["Home/Job", "Home/Job/Alerts"]);
    }

    #[test]
    fn a_folder_can_stay_where_it_is_or_go_to_the_top() {
        // "Old" is not listed: it only exists as part of the name.
        let mut store = server(&["Old/Work", "Home"]);
        let mut to = |from: &str, spot: Spot<String>, name: &str| {
            rename_target(&mut store, from, &spot, name).expect("the server answers")
        };
        let inside = |parent: &str| Spot::Inside(parent.to_owned());

        assert_eq!(to("Old/Work", Spot::Stay, "Job"), Ok(only("Old/Job")));
        assert_eq!(to("Old/Work", Spot::Stay, "Work"), Ok(only("Old/Work")));
        assert_eq!(to("Old/Work", Spot::Top, "Work"), Ok(only("Work")));
        assert_eq!(
            to("Old/Work", Spot::Top, "Home"),
            Err(Refusal::Exists("Home".to_owned()))
        );
        assert_eq!(
            to("Home", inside("Home"), "Home"),
            Err(Refusal::InsideItself)
        );
        assert_eq!(
            to("Home", inside("Home/A"), "Home"),
            Err(Refusal::InsideItself)
        );
        assert_eq!(to("Trash", Spot::Stay, "Waste"), Err(Refusal::Special));
        // Not taken for a rename that was made already, though there is a Home.
        assert_eq!(to("Gone", Spot::Stay, "Home"), Err(Refusal::Gone));
    }

    #[test]
    fn a_folder_that_holds_a_special_one_keeps_its_name() {
        let mut store = server(&["Mail"]);
        store.folders[1].name = "Mail/Trash".to_owned();
        let kept = Err(Refusal::HoldsSpecial("Trash".to_owned()));

        let renamed = rename_target(&mut store, "Mail", &Spot::Stay, "Post").expect("listed");
        let moved = rename_target(&mut store, "Mail", &Spot::Top, "Post").expect("listed");

        assert_eq!((renamed, moved), (kept.clone(), kept));
    }

    #[test]
    fn a_folder_cannot_take_the_place_of_a_special_one() {
        let mut store = server(&["Work"]);
        store.folders[1].name = "Deleted Items".to_owned();
        let mut named = |name: &str| new_target(&mut store, None, name).expect("listed");

        assert_eq!(
            named("Trash"),
            Err(Refusal::Reserved {
                name: "Trash".to_owned(),
                special: "Deleted Items".to_owned()
            })
        );
        // Comes after the name of the Trash there is, so it changes nothing.
        assert_eq!(named("Bin"), Ok(only("Bin")));
        // There is no Sent yet: this becomes it.
        assert_eq!(named("Sent"), Ok(only("Sent")));
    }

    #[test]
    fn a_folder_goes_under_the_inbox_where_all_have_to() {
        let mut store = FakeStore::new(vec![FakeFolder::new("INBOX", Some(Role::Inbox))]);
        store.prefix = "INBOX/".to_owned();
        let mut target = |name: &str| {
            let target = new_target(&mut store, None, name).expect("listed");
            target.expect("a name that can be used")
        };
        let (news, work) = (target("News"), target("Work"));

        let first = create(&mut store, &news).expect("the server answers");
        let again = create(&mut store, &news).expect("the server answers");
        let renamed = rename(&mut store, "INBOX/News", &work).expect("the server answers");

        assert_eq!(
            first.clone().map(|(name, _)| name).as_deref(),
            Ok("INBOX/News")
        );
        assert_eq!(again, first);
        assert_eq!(names(&store), ["INBOX", "INBOX/Work"]);
        assert_eq!(
            renamed.map(|renamed| renamed.names),
            Ok(vec![("INBOX/News".to_owned(), "INBOX/Work".to_owned())])
        );
    }

    #[test]
    fn a_deleted_folders_messages_go_to_trash_first() {
        let mut store = server(&["Work", "Work 2"]);
        store.folders[2].messages = vec![
            FakeMessage::text(4, "a@x", "A", "x"),
            FakeMessage::text(9, "b@x", "B", "x"),
        ];

        let after = delete_folder(&mut store, "Work").expect("deleted");
        let again = delete_folder(&mut store, "Work").expect("gone already");

        assert_eq!(after.map(|listed| listed.len()), Ok(3));
        assert_eq!(again.map(|listed| listed.len()), Ok(3));
        assert_eq!(names(&store), ["INBOX", "Trash", "Work 2"]);
        assert_eq!(
            held(&store, "Trash"),
            [("a@x".to_owned(), true), ("b@x".to_owned(), true)]
        );
    }

    #[test]
    fn a_label_is_deleted_without_touching_its_messages() {
        let mut store = server(&["Work"]);
        store.folders[2].messages = vec![FakeMessage::text(4, "a@x", "A", "x")];
        store.folder_kind = FolderKind::Label;

        let after = delete_folder(&mut store, "Work").expect("deleted");

        assert_eq!(after.map(|listed| listed.len()), Ok(2));
        assert_eq!(store.writes, 0);
        assert_eq!(held(&store, "Trash").first(), None);
    }

    #[test]
    fn a_folder_that_would_lose_something_is_not_deleted() {
        let mut store = server(&["Work", "Work/Entw&APw-rfe"]);
        store.folders[2].messages = vec![FakeMessage::text(4, "a@x", "A", "x")];

        let parent = delete_folder(&mut store, "Work").expect("the server answers");
        let special = delete_folder(&mut store, "INBOX").expect("the server answers");
        store.folders.remove(3);
        store.folders.remove(1);
        let no_trash = delete_folder(&mut store, "Work").expect("the server answers");
        let kept = held(&store, "Work").len();
        store.folders[1].messages.clear();
        let empty = delete_folder(&mut store, "Work").expect("the server answers");

        assert_eq!(parent, Err(Refusal::HasSubfolder("Entwürfe".to_owned())));
        assert_eq!(special, Err(Refusal::Special));
        assert_eq!(no_trash, Err(Refusal::NoTrash));
        assert_eq!(kept, 1);
        assert!(empty.is_ok(), "there is nothing to move");
        assert_eq!(names(&store), ["INBOX"]);
    }

    #[test]
    fn a_folder_that_cannot_be_deleted_gets_its_messages_back_unread() {
        let mut store = server(&["Work"]);
        let messages = ["a@x", "b@x"].map(|id| FakeMessage::text(4, id, "A", "x"));
        store.folders[2].messages = messages.into();
        store.folders[2].messages[1].uid = 9;
        store.folders[1].messages = vec![FakeMessage::text(3, "old@x", "Old", "x")];
        let unread = |ids: &[&str]| -> Vec<(String, bool)> {
            ids.iter().map(|id| ((*id).to_owned(), false)).collect()
        };

        store.folder_failure = Some(|| MailError::FolderRefused("Permission denied".to_owned()));
        let refused = delete_folder(&mut store, "Work");
        let kept = (held(&store, "Work"), held(&store, "Trash"));
        store.refuse_writes = true;
        let unmoved = delete_folder(&mut store, "Work");

        assert!(matches!(refused, Err(MailError::FolderRefused(_))));
        assert_eq!(kept, (unread(&["a@x", "b@x"]), unread(&["old@x"])));
        assert!(matches!(unmoved, Err(MailError::FolderUnavailable { .. })));
        assert_eq!(held(&store, "Work"), kept.0);
    }

    /// A server with the folder "Work", which holds two messages, and mail in Trash.
    fn server_with_work() -> FakeStore {
        let mut store = server(&["Work"]);
        store.folders[1].messages = vec![FakeMessage::text(3, "old@x", "Old", "x")];
        store.folders[2].messages = vec![
            FakeMessage::text(4, "a@x", "A", "x"),
            FakeMessage::text(9, "b@x", "B", "x"),
        ];
        store
    }

    #[test]
    fn a_deletion_cut_short_is_taken_up_where_it_stopped() {
        let mut store = server_with_work();
        let noted = emptying(&mut store, "Work").expect("the server answers");
        let noted = noted.expect("can be deleted").expect("holds mail");
        store
            .move_messages("Work", &[4], "Trash")
            .expect("moved by the first try");
        let mut refusing = store.clone();
        refusing.folder_failure = Some(|| MailError::FolderRefused("Permission denied".to_owned()));
        let message = |id: &str, read: bool| (id.to_owned(), read);

        delete(&mut store, "Work", Some(&noted)).expect("deleted");
        let refused = delete(&mut refusing, "Work", Some(&noted));

        assert_eq!(
            held(&store, "Trash"),
            [
                message("old@x", false),
                message("a@x", true),
                message("b@x", true)
            ]
        );
        assert!(matches!(refused, Err(MailError::FolderRefused(_))));
        assert_eq!(held(&refusing, "Trash"), [message("old@x", false)]);
        assert_eq!(held(&refusing, "Work").len(), 2);
    }

    #[test]
    fn mail_of_a_folder_deleted_by_a_try_that_lost_the_answer_is_marked_read() {
        let mut store = server_with_work();
        store.lost_answers = 1;
        let noted = emptying(&mut store, "Work").expect("the server answers");
        let noted = noted.expect("can be deleted");

        let lost = delete(&mut store, "Work", noted.as_ref()).expect_err("the answer was lost");
        let unread = held(&store, "Trash");
        delete(&mut store, "Work", noted.as_ref()).expect("gone already");

        assert!(lost.is_lost());
        assert!(unread.iter().all(|(_, read)| !read));
        let read: Vec<bool> = held(&store, "Trash")
            .iter()
            .map(|(_, read)| *read)
            .collect();
        assert_eq!(read, [false, true, true]);
    }

    #[test]
    fn messages_that_stay_in_trash_are_told() {
        let mut store = server_with_work();
        let noted = emptying(&mut store, "Work").expect("the server answers");
        let noted = noted.expect("can be deleted");
        // Another app deletes a message meanwhile: which are the folder's?
        store.folders[1].deliver(FakeMessage::text(4, "other@x", "Other", "x"));
        store.folder_failure = Some(|| MailError::FolderRefused("Permission denied".to_owned()));

        let refused = delete(&mut store, "Work", noted.as_ref()).expect_err("refused");

        assert_eq!(
            refused.to_string(),
            "The mail server refused: Permission denied. \
             Some of its messages may now be in Trash."
        );
        assert_eq!(held(&store, "Trash").len(), 4);
    }

    #[test]
    fn a_server_that_cannot_move_mail_away_only_deletes_an_empty_folder() {
        let mut store = server_with_work();
        store.folder_kind = FolderKind::Sticky;

        let used = delete_folder(&mut store, "Work").expect("the server answers");
        let writes = store.writes;
        store.folders[2].messages.clear();
        let empty = delete_folder(&mut store, "Work").expect("the server answers");

        assert_eq!((used, writes), (Err(Refusal::HoldsMail), 0));
        assert!(empty.is_ok());
        assert_eq!(names(&store), ["INBOX", "Trash"]);
    }
}
