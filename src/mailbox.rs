//! Stored folders and messages: what a sync writes, and what the API reads back.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::db::{AccountId, FolderId, MessageId, UserId};
use crate::remote::{Flags, Role};
use crate::settings::choice;
use crate::unsubscribe::{self, ListHeader};

/// Messages per page of the message list.
pub const PAGE_SIZE: u32 = 100;

/// A folder as a sync wants it stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderPlan {
    /// The server's name for it.
    pub name: String,
    /// The decoded last level of the name.
    pub display_name: String,
    /// How many listed folders it is nested in.
    pub depth: u32,
    /// Display order.
    pub position: u32,
    /// Its special purpose, if any.
    pub role: Option<Role>,
    /// The folder it is in, as shown to the user, when that is not the one it is shown in.
    pub within: Option<String>,
}

/// Where the sync of a stored folder stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncFolder {
    /// Row id.
    pub id: FolderId,
    /// The server's name for it.
    pub name: String,
    /// Its special purpose, if any.
    pub role: Option<Role>,
    /// The UIDVALIDITY the stored UIDs belong to; `None` before the first sync.
    pub uid_validity: Option<u32>,
    /// Every message with a UID up to this one is stored.
    pub synced_uid: u32,
    /// The server's HIGHESTMODSEQ when flags were last brought up to date.
    pub highest_modseq: Option<u64>,
    /// The server's STATUS answer before the last complete sync.
    pub server_status: Option<String>,
    /// When every stored message's flags were last compared with the server (Unix
    /// seconds).
    pub flags_checked_at: i64,
}

/// What a sync records about a folder once it is up to date.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderState {
    /// See [`SyncFolder::highest_modseq`].
    pub highest_modseq: Option<u64>,
    /// See [`SyncFolder::server_status`]; `None` while new messages are left to fetch.
    pub server_status: Option<String>,
    /// See [`SyncFolder::flags_checked_at`].
    pub flags_checked_at: i64,
}

/// A newly arrived message, for a notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Arrival {
    /// Row id.
    pub id: MessageId,
    /// The sender's name, or address when there is no name.
    pub from: String,
    /// The subject.
    pub subject: String,
    /// The Message-ID header, without angle brackets: a push can open the message in a
    /// mail app with it. Not sent to the browser, which has no use for it.
    #[serde(skip)]
    pub message_id: Option<String>,
}

/// An attachment's description, stored with its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAttachment {
    /// IMAP section of the part.
    pub section: String,
    /// Decoded file name.
    pub filename: Option<String>,
    /// Lower-case MIME type.
    pub mime_type: String,
    /// Encoded size in bytes.
    pub size: u32,
    /// The Content-ID, as [`crate::mime::content_id`] gives it.
    pub content_id: Option<String>,
    /// An image the HTML body shows: embedded there, not listed as a file.
    pub inline: bool,
}

/// A downloaded message, ready to store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewMessage {
    /// The Message-ID header.
    pub message_id: Option<String>,
    /// Unix time used for display and sorting.
    pub date: i64,
    /// Decoded subject.
    pub subject: String,
    /// Sender's display name.
    pub from_name: String,
    /// Sender's address.
    pub from_addr: String,
    /// Recipients.
    pub to: String,
    /// Copy recipients.
    pub cc: String,
    /// Where replies go (Reply-To), in the same form; empty when absent.
    pub reply_to: String,
    /// Earlier Message-IDs of the thread (References), as `<id> <id>`.
    pub references: String,
    /// What its List-Unsubscribe fields say.
    pub list: ListHeader,
    /// Start of the text, for the message list.
    pub snippet: String,
    /// Plain text body (derived from the HTML when the message has no text part).
    pub text_body: Option<String>,
    /// HTML body, already cleaned.
    pub html_body: Option<String>,
    /// Size of the whole message in bytes.
    pub size: u32,
    /// Attachment descriptions.
    pub attachments: Vec<NewAttachment>,
}

impl NewMessage {
    /// Whether it has files to list (images shown in the body do not count).
    fn has_files(&self) -> bool {
        self.attachments.iter().any(|attachment| !attachment.inline)
    }
}

/// Deletes the stored messages in `candidates` that no folder holds any more.
///
/// # Errors
///
/// Returns the database error.
pub fn delete_orphans(conn: &Connection, candidates: &[MessageId]) -> rusqlite::Result<()> {
    let mut delete = conn.prepare_cached(
        "DELETE FROM messages WHERE id = ?1 \
         AND NOT EXISTS (SELECT 1 FROM folder_messages WHERE message_id = ?1)",
    )?;
    for id in candidates {
        delete.execute([id])?;
    }
    Ok(())
}

/// Forgets every message of a folder.
fn clear_folder(conn: &Connection, folder: FolderId) -> rusqlite::Result<()> {
    let removed = detach_messages(conn, folder)?;
    delete_orphans(conn, &removed)
}

/// Forgets a folder and its messages.
fn drop_folder(conn: &Connection, folder: FolderId) -> rusqlite::Result<()> {
    clear_folder(conn, folder)?;
    conn.prepare_cached("DELETE FROM folders WHERE id = ?1")?
        .execute([folder])?;
    Ok(())
}

/// Stores the server's folder list: adds new folders, updates names and order, and deletes
/// folders (with their messages) that are gone from the server. Run it in a transaction.
///
/// # Arguments
///
/// * `conn` - Connection or transaction to write with
/// * `account` - The synced account
/// * `plans` - Every folder on the server
///
/// # Returns
///
/// The stored folders, in the order of `plans`.
///
/// # Errors
///
/// Returns the database error.
pub fn reconcile_folders(
    conn: &Connection,
    account: AccountId,
    plans: &[FolderPlan],
) -> rusqlite::Result<Vec<SyncFolder>> {
    let mut upsert = conn.prepare_cached(
        "INSERT INTO folders (id, account_id, name, display_name, depth, position, role, within) \
         VALUES ((SELECT last + 1 FROM folder_ids), ?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT (account_id, name) DO UPDATE SET display_name = excluded.display_name, \
         depth = excluded.depth, position = excluded.position, role = excluded.role, \
         within = excluded.within \
         RETURNING id, uid_validity, synced_uid, highest_modseq, server_status, \
         flags_checked_at",
    )?;
    let mut kept = Vec::with_capacity(plans.len());
    for plan in plans {
        let folder = upsert.query_row(
            params![
                account,
                plan.name,
                plan.display_name,
                plan.depth,
                plan.position,
                plan.role,
                plan.within
            ],
            |row| {
                Ok(SyncFolder {
                    id: row.get(0)?,
                    name: plan.name.clone(),
                    role: plan.role,
                    uid_validity: row.get(1)?,
                    synced_uid: row.get(2)?,
                    // SQLite integers are signed; mod-sequences fit in 63 bits (RFC 7162).
                    highest_modseq: row
                        .get::<_, Option<i64>>(3)?
                        .and_then(|modseq| u64::try_from(modseq).ok()),
                    server_status: row.get(4)?,
                    flags_checked_at: row.get(5)?,
                })
            },
        )?;
        kept.push(folder);
    }
    let stored: Vec<FolderId> = conn
        .prepare_cached("SELECT id FROM folders WHERE account_id = ?1")?
        .query_map([account], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    for id in stored {
        if !kept.iter().any(|folder| folder.id == id) {
            drop_folder(conn, id)?;
        }
    }
    Ok(kept)
}

/// Gives a folder the name the server now has for it, so it keeps its messages. Without
/// this, a sync would take the renamed folder for a new one. Does nothing if no folder is
/// stored as `from`. Run it in a transaction.
///
/// # Errors
///
/// Returns the database error.
pub fn rename_folder(
    conn: &Connection,
    account: AccountId,
    from: &str,
    to: &str,
) -> rusqlite::Result<()> {
    let find = |name: &str| -> rusqlite::Result<Option<FolderId>> {
        conn.prepare_cached("SELECT id FROM folders WHERE account_id = ?1 AND name = ?2")?
            .query_row(params![account, name], |row| row.get(0))
            .optional()
    };
    let Some(folder) = find(from)? else {
        return Ok(());
    };
    // Nothing on the server had the new name, so a folder stored under it was deleted there
    // and not synced since.
    if let Some(stale) = find(to)? {
        drop_folder(conn, stale)?;
    }
    conn.prepare_cached("UPDATE folders SET name = ?2 WHERE id = ?1")?
        .execute(params![folder, to])?;
    Ok(())
}

/// Takes the messages out of a folder but keeps them: the next sync links those it finds, in
/// this folder or another, instead of downloading them again. Run it in a transaction.
///
/// # Returns
///
/// The messages it held, for [`delete_orphans`] after that sync.
///
/// # Errors
///
/// Returns the database error.
pub fn detach_messages(conn: &Connection, folder: FolderId) -> rusqlite::Result<Vec<MessageId>> {
    let held = conn
        .prepare_cached("DELETE FROM folder_messages WHERE folder_id = ?1 RETURNING message_id")?
        .query_map([folder], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    conn.prepare_cached(
        "UPDATE folders SET synced_uid = 0, highest_modseq = NULL, server_status = NULL, \
         flags_checked_at = 0 WHERE id = ?1",
    )?
    .execute([folder])?;
    Ok(held)
}

/// Forgets a folder the server deleted, but keeps the messages it held, as
/// [`detach_messages`] does: they may be in Trash now. Run it in a transaction.
///
/// # Returns
///
/// The messages it held.
///
/// # Errors
///
/// Returns the database error.
pub fn remove_folder(conn: &Connection, folder: FolderId) -> rusqlite::Result<Vec<MessageId>> {
    let held = detach_messages(conn, folder)?;
    conn.prepare_cached("DELETE FROM folders WHERE id = ?1")?
        .execute([folder])?;
    Ok(held)
}

/// Forgets a folder's messages after its UIDVALIDITY changed, and records the new value.
///
/// # Errors
///
/// Returns the database error.
pub fn reset_folder(
    conn: &Connection,
    folder: FolderId,
    uid_validity: u32,
) -> rusqlite::Result<()> {
    clear_folder(conn, folder)?;
    conn.prepare_cached("UPDATE folders SET uid_validity = ?2 WHERE id = ?1")?
        .execute(params![folder, uid_validity])?;
    Ok(())
}

/// The UIDs stored for a folder, with their flags.
///
/// # Errors
///
/// Returns the database error.
pub fn known_flags(conn: &Connection, folder: FolderId) -> rusqlite::Result<HashMap<u32, Flags>> {
    conn.prepare_cached("SELECT uid, flags FROM folder_messages WHERE folder_id = ?1")?
        .query_map([folder], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect()
}

/// Brings stored flags in line with the server, and removes messages the server no longer
/// has.
///
/// # Arguments
///
/// * `conn` - Connection or transaction to write with
/// * `folder` - The folder
/// * `known` - The stored UIDs and flags, from [`known_flags`]
/// * `server` - The server's flags for every UID up to the highest stored one
///
/// # Returns
///
/// Whether anything changed.
///
/// # Errors
///
/// Returns the database error.
pub fn apply_server_flags(
    conn: &Connection,
    folder: FolderId,
    known: &HashMap<u32, Flags>,
    server: &[(u32, Flags)],
) -> rusqlite::Result<bool> {
    let server: HashMap<u32, Flags> = server.iter().copied().collect();
    let mut update = conn.prepare_cached(
        "UPDATE folder_messages SET flags = ?3 WHERE folder_id = ?1 AND uid = ?2",
    )?;
    let mut delete = conn.prepare_cached(
        "DELETE FROM folder_messages WHERE folder_id = ?1 AND uid = ?2 RETURNING message_id",
    )?;
    let mut removed = Vec::new();
    let mut changed = false;
    for (uid, stored) in known {
        match server.get(uid) {
            Some(current) if current == stored => {}
            Some(current) => {
                update.execute(params![folder, uid, current])?;
                changed = true;
            }
            None => {
                removed.push(delete.query_row(params![folder, uid], |row| row.get(0))?);
                changed = true;
            }
        }
    }
    delete_orphans(conn, &removed)?;
    Ok(changed)
}

/// Applies the flags of messages the server reports as changed (CONDSTORE). UIDs that are
/// not stored are ignored.
///
/// # Returns
///
/// Whether anything changed.
///
/// # Errors
///
/// Returns the database error.
pub fn apply_flag_changes(
    conn: &Connection,
    folder: FolderId,
    known: &HashMap<u32, Flags>,
    reported: &[(u32, Flags)],
) -> rusqlite::Result<bool> {
    let mut update = conn.prepare_cached(
        "UPDATE folder_messages SET flags = ?3 WHERE folder_id = ?1 AND uid = ?2",
    )?;
    let mut changed = false;
    for (uid, flags) in reported {
        if known.get(uid).is_some_and(|stored| stored != flags) {
            update.execute(params![folder, uid, flags])?;
            changed = true;
        }
    }
    Ok(changed)
}

/// Removes the given UIDs from a folder, e.g. because the server expunged them.
///
/// # Errors
///
/// Returns the database error.
pub fn remove_uids(conn: &Connection, folder: FolderId, uids: &[u32]) -> rusqlite::Result<()> {
    let mut delete = conn.prepare_cached(
        "DELETE FROM folder_messages WHERE folder_id = ?1 AND uid = ?2 RETURNING message_id",
    )?;
    let mut removed = Vec::with_capacity(uids.len());
    for uid in uids {
        // `optional()` turns "no row" into `None`, for a UID that was already gone.
        if let Some(message) = delete
            .query_row(params![folder, uid], |row| row.get(0))
            .optional()?
        {
            removed.push(message);
        }
    }
    delete_orphans(conn, &removed)
}

/// Records where a folder's sync stands; see [`FolderState`].
///
/// # Errors
///
/// Returns the database error.
pub fn save_folder_state(
    conn: &Connection,
    folder: FolderId,
    state: &FolderState,
) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "UPDATE folders SET highest_modseq = ?2, server_status = ?3, flags_checked_at = ?4 \
         WHERE id = ?1",
    )?
    .execute(params![
        folder,
        state
            .highest_modseq
            .and_then(|modseq| i64::try_from(modseq).ok()),
        state.server_status,
        state.flags_checked_at
    ])?;
    Ok(())
}

/// Describes newly arrived messages for a notification, newest first.
///
/// # Errors
///
/// Returns the database error.
pub fn arrivals(conn: &Connection, ids: &[MessageId]) -> rusqlite::Result<Vec<Arrival>> {
    let mut select = conn.prepare_cached(
        "SELECT id, CASE WHEN from_name <> '' THEN from_name ELSE from_addr END, subject, date, \
         message_id FROM messages WHERE id = ?1",
    )?;
    let mut found = Vec::with_capacity(ids.len());
    for id in ids {
        let row = select
            .query_row([id], |row| {
                Ok((
                    row.get::<_, i64>(3)?,
                    Arrival {
                        id: row.get(0)?,
                        from: row.get(1)?,
                        subject: row.get(2)?,
                        message_id: row.get(4)?,
                    },
                ))
            })
            .optional()?;
        found.extend(row);
    }
    // `Reverse` sorts by date from the newest down.
    found.sort_by_key(|(date, _)| std::cmp::Reverse(*date));
    Ok(found.into_iter().map(|(_, arrival)| arrival).collect())
}

/// Finds a stored message of the account by its Message-ID header.
///
/// # Returns
///
/// The message and its date, if stored.
///
/// # Errors
///
/// Returns the database error.
pub fn find_message(
    conn: &Connection,
    account: AccountId,
    message_id: &str,
) -> rusqlite::Result<Option<(MessageId, i64)>> {
    conn.prepare_cached(
        "SELECT id, date FROM messages WHERE account_id = ?1 AND message_id = ?2 LIMIT 1",
    )?
    .query_row(params![account, message_id], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })
    .optional()
}

/// Stores a message and its attachment descriptions. It is not in any folder until
/// [`link`] puts it there.
///
/// # Errors
///
/// Returns the database error.
pub fn insert_message(
    conn: &Connection,
    account: AccountId,
    message: &NewMessage,
) -> rusqlite::Result<MessageId> {
    let id: MessageId = conn
        .prepare_cached(
            "INSERT INTO messages (account_id, message_id, date, subject, from_name, from_addr, \
             to_addrs, cc_addrs, snippet, text_body, html_body, has_attachments, size, \
             reply_to, refs, list_unsubscribe, one_click) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17) \
             RETURNING id",
        )?
        .query_row(
            params![
                account,
                message.message_id,
                message.date,
                message.subject,
                message.from_name,
                message.from_addr,
                message.to,
                message.cc,
                message.snippet,
                message.text_body,
                message.html_body,
                message.has_files(),
                message.size,
                message.reply_to,
                message.references,
                message.list.value,
                message.list.one_click
            ],
            |row| row.get(0),
        )?;
    store_attachments(conn, id, &message.attachments)?;
    Ok(id)
}

/// Writes a message's attachment descriptions. A part already described is updated in
/// place, so a downloaded copy stays known; parts not in `attachments` are dropped.
fn store_attachments(
    conn: &Connection,
    id: MessageId,
    attachments: &[NewAttachment],
) -> rusqlite::Result<()> {
    let mut upsert = conn.prepare_cached(
        "INSERT INTO attachments (message_id, section, filename, mime_type, size, content_id, \
         inline) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT (message_id, section) DO UPDATE SET filename = excluded.filename, \
         mime_type = excluded.mime_type, size = excluded.size, \
         content_id = excluded.content_id, inline = excluded.inline",
    )?;
    for attachment in attachments {
        upsert.execute(params![
            id,
            attachment.section,
            attachment.filename,
            attachment.mime_type,
            attachment.size,
            attachment.content_id,
            attachment.inline
        ])?;
    }
    let stored: Vec<String> = conn
        .prepare_cached("SELECT section FROM attachments WHERE message_id = ?1")?
        .query_map([id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut remove =
        conn.prepare_cached("DELETE FROM attachments WHERE message_id = ?1 AND section = ?2")?;
    for section in stored {
        if !attachments
            .iter()
            .any(|attachment| attachment.section == section)
        {
            remove.execute(params![id, section])?;
        }
    }
    Ok(())
}

/// Puts what a message was read into again, from the server, in place of what was stored:
/// its bodies, snippet and parts. Parts already downloaded stay downloaded.
///
/// # Errors
///
/// Returns the database error.
pub fn update_message(
    conn: &Connection,
    id: MessageId,
    message: &NewMessage,
) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "UPDATE messages SET snippet = ?2, text_body = ?3, html_body = ?4, \
         has_attachments = ?5, reply_to = ?6, refs = ?7, list_unsubscribe = ?8, \
         one_click = ?9, refresh = 0 WHERE id = ?1",
    )?
    .execute(params![
        id,
        message.snippet,
        message.text_body,
        message.html_body,
        message.has_files(),
        message.reply_to,
        message.references,
        message.list.value,
        message.list.one_click
    ])?;
    store_attachments(conn, id, &message.attachments)
}

/// Stops asking for a message to be read again, when that cannot be done (it is no longer
/// where the server kept it).
///
/// # Errors
///
/// Returns the database error.
pub fn mark_refreshed(conn: &Connection, id: MessageId) -> rusqlite::Result<()> {
    conn.prepare_cached("UPDATE messages SET refresh = 0 WHERE id = ?1")?
        .execute([id])?;
    Ok(())
}

/// Records that `folder` holds `message` under `uid`.
///
/// # Errors
///
/// Returns the database error, also if the UID is already stored.
pub fn link(
    conn: &Connection,
    folder: FolderId,
    uid: u32,
    message: MessageId,
    date: i64,
    flags: Flags,
) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT INTO folder_messages (folder_id, uid, message_id, date, flags) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![folder, uid, message, date, flags])?;
    Ok(())
}

/// Records that every message up to `uid` is stored.
///
/// # Errors
///
/// Returns the database error.
pub fn set_synced_uid(conn: &Connection, folder: FolderId, uid: u32) -> rusqlite::Result<()> {
    conn.prepare_cached("UPDATE folders SET synced_uid = ?2 WHERE id = ?1")?
        .execute(params![folder, uid])?;
    Ok(())
}

/// Recomputes a folder's message and unread counts.
///
/// # Errors
///
/// Returns the database error.
pub fn recount(conn: &Connection, folder: FolderId) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "UPDATE folders SET \
         total = (SELECT count(*) FROM folder_messages WHERE folder_id = ?1), \
         unread = (SELECT count(*) FROM folder_messages WHERE folder_id = ?1 AND flags & 1 = 0) \
         WHERE id = ?1",
    )?
    .execute([folder])?;
    Ok(())
}

choice! {
    /// The color of a folder's icon. The page has a shade of each for either theme.
    FolderColor {
        /// The icon is gray, as the others.
        None = "none",
        /// Red.
        Red = "red",
        /// Orange.
        Orange = "orange",
        /// Yellow.
        Yellow = "yellow",
        /// Green.
        Green = "green",
        /// Blue.
        Blue = "blue",
        /// Purple.
        Purple = "purple",
        /// Pink.
        Pink = "pink",
    }
}

/// A folder as listed in the sidebar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FolderView {
    id: FolderId,
    name: String,
    depth: u32,
    role: Option<String>,
    total: u32,
    unread: u32,
    within: Option<String>,
    color: FolderColor,
}

/// Lists an account's folders in display order.
///
/// # Returns
///
/// `None` if the user has no such account.
///
/// # Errors
///
/// Returns the database error.
pub fn list_folders(
    conn: &Connection,
    user: UserId,
    account: AccountId,
) -> rusqlite::Result<Option<Vec<FolderView>>> {
    if !crate::accounts::owns(conn, user, account)? {
        return Ok(None);
    }
    conn.prepare_cached(
        // A folder that became a special one has no menu to take its color away with.
        "SELECT id, display_name, depth, role, total, unread, within, \
         iif(role IS NULL, color, 'none') FROM folders WHERE account_id = ?1 ORDER BY position",
    )?
    .query_map([account], |row| {
        Ok(FolderView {
            id: row.get(0)?,
            name: row.get(1)?,
            depth: row.get(2)?,
            role: row.get(3)?,
            total: row.get(4)?,
            unread: row.get(5)?,
            within: row.get(6)?,
            color: FolderColor::parse(&row.get::<_, String>(7)?),
        })
    })?
    .collect::<Result<_, _>>()
    .map(Some)
}

/// Gives a folder a color.
///
/// # Errors
///
/// Returns the database error.
pub fn set_folder_color(
    conn: &Connection,
    folder: FolderId,
    color: FolderColor,
) -> rusqlite::Result<()> {
    conn.prepare_cached("UPDATE folders SET color = ?2 WHERE id = ?1")?
        .execute(params![folder, color.as_str()])?;
    Ok(())
}

/// A position in a folder's message list: messages before it are older, or as old with a
/// smaller id. Written `date:id` in URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageCursor {
    date: i64,
    id: i64,
}

impl FromStr for PageCursor {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (date, id) = text.split_once(':').ok_or("expected date:id")?;
        Ok(Self {
            date: date.parse().map_err(|_| "invalid date")?,
            id: id.parse().map_err(|_| "invalid id")?,
        })
    }
}

impl fmt::Display for PageCursor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}:{}", self.date, self.id)
    }
}

/// Whether a message is read and starred, as shown in the list and in the reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Marks {
    /// Read.
    seen: bool,
    /// Flagged (starred).
    flagged: bool,
}

/// A row of the message list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageRow {
    id: MessageId,
    date: i64,
    subject: String,
    from_name: String,
    from_addr: String,
    snippet: String,
    // `flatten` puts its fields at the top level of the JSON object.
    #[serde(flatten)]
    marks: Marks,
    answered: bool,
    has_attachments: bool,
}

/// One page of a folder's messages, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessagePage {
    messages: Vec<MessageRow>,
    /// Cursor of the next page; `None` on the last page.
    next: Option<String>,
}

fn message_row(row: &Row<'_>) -> rusqlite::Result<MessageRow> {
    let flags: Flags = row.get(6)?;
    Ok(MessageRow {
        id: row.get(0)?,
        date: row.get(1)?,
        subject: row.get(2)?,
        from_name: row.get(3)?,
        from_addr: row.get(4)?,
        snippet: row.get(5)?,
        marks: Marks {
            seen: flags.contains(Flags::SEEN),
            flagged: flags.contains(Flags::FLAGGED),
        },
        answered: flags.contains(Flags::ANSWERED),
        has_attachments: row.get(7)?,
    })
}

/// Lists a page of a folder's messages, newest first.
///
/// # Arguments
///
/// * `conn` - Connection to read with
/// * `user` - The owner; other users' folders are not found
/// * `folder` - The folder
/// * `before` - Where the previous page ended; `None` for the first page
///
/// # Returns
///
/// `None` if the user has no such folder.
///
/// # Errors
///
/// Returns the database error.
pub fn list_messages(
    conn: &Connection,
    user: UserId,
    folder: FolderId,
    before: Option<PageCursor>,
) -> rusqlite::Result<Option<MessagePage>> {
    let owned = conn
        .prepare_cached(
            "SELECT 1 FROM folders f JOIN accounts a ON a.id = f.account_id \
             WHERE f.id = ?1 AND a.user_id = ?2",
        )?
        .exists(params![folder, user])?;
    if !owned {
        return Ok(None);
    }
    let before = before.unwrap_or(PageCursor {
        date: i64::MAX,
        id: i64::MAX,
    });
    // Row-value comparison lets SQLite walk the (folder_id, date, message_id) index from
    // the cursor on: "keyset" pagination, which stays fast however deep the page.
    let mut messages: Vec<MessageRow> = conn
        .prepare_cached(
            "SELECT m.id, fm.date, m.subject, m.from_name, m.from_addr, m.snippet, fm.flags, \
             m.has_attachments \
             FROM folder_messages fm JOIN messages m ON m.id = fm.message_id \
             WHERE fm.folder_id = ?1 AND (fm.date, fm.message_id) < (?2, ?3) \
             ORDER BY fm.date DESC, fm.message_id DESC LIMIT ?4",
        )?
        .query_map(
            params![folder, before.date, before.id, PAGE_SIZE + 1],
            message_row,
        )?
        .collect::<Result<_, _>>()?;
    let next = if messages.len() > PAGE_SIZE as usize {
        messages.truncate(PAGE_SIZE as usize);
        messages.last().map(|last| {
            PageCursor {
                date: last.date,
                id: i64::from(last.id),
            }
            .to_string()
        })
    } else {
        None
    };
    Ok(Some(MessagePage { messages, next }))
}

impl MessageRow {
    /// The message.
    pub fn id(&self) -> MessageId {
        self.id
    }

    /// The subject.
    pub fn subject(&self) -> &str {
        &self.subject
    }

    /// The sender as the list names them: their name, or their address without one.
    pub fn sender(&self) -> &str {
        if self.from_name.is_empty() {
            &self.from_addr
        } else {
            &self.from_name
        }
    }

    /// The start of the text.
    pub fn snippet(&self) -> &str {
        &self.snippet
    }
}

/// The folders of an account that a search covers.
///
/// # Arguments
///
/// * `conn` - Connection to read with
/// * `user` - The owner; other users' accounts and folders are not found
/// * `account` - The account searched
/// * `folder` - The one folder searched, or `None` for all of them but Trash and Junk,
///   whose mail is rarely what one looks for
///
/// # Returns
///
/// `None` if the user has no such account, or the folder is not one of its folders.
///
/// # Errors
///
/// Returns the database error.
pub fn search_folders(
    conn: &Connection,
    user: UserId,
    account: AccountId,
    folder: Option<FolderId>,
) -> rusqlite::Result<Option<Vec<FolderId>>> {
    if !crate::accounts::owns(conn, user, account)? {
        return Ok(None);
    }
    let folders: Vec<FolderId> = conn
        .prepare_cached(
            "SELECT id FROM folders WHERE account_id = ?1 AND CASE WHEN ?2 IS NULL \
             THEN role IS NULL OR role NOT IN ('trash', 'junk') ELSE id = ?2 END",
        )?
        .query_map(params![account, folder], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok((folder.is_none() || !folders.is_empty()).then_some(folders))
}

/// A message found by a search, as the list shows it: from one of the folders holding it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The list row, with that folder's flags.
    pub row: MessageRow,
    /// The folder it is shown from, which list actions (delete, move) act in.
    pub folder: FolderId,
    /// The message's text, to show the words around the match.
    pub body: Option<String>,
}

/// Reads the list rows of messages a search found.
///
/// # Arguments
///
/// * `conn` - Connection to read with
/// * `ids` - The messages, as the search index has them
/// * `folders` - The folders searched, which must be the user's: a message is shown from
///   one of them, and a message in none of them (moved or deleted since it was indexed)
///   is left out
/// * `open` - The folder the user has open: a message in it is shown from it. Otherwise
///   it is the first folder in sidebar order, but All Mail last, since it holds everything
///
/// # Returns
///
/// The rows, in the order of `ids`.
///
/// # Errors
///
/// Returns the database error.
pub fn found_rows(
    conn: &Connection,
    ids: &[i64],
    folders: &[FolderId],
    open: Option<FolderId>,
) -> rusqlite::Result<Vec<Found>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // The lists go in as JSON arrays, which `json_each` turns into rows: one statement,
    // however many ids. The serialization of plain numbers cannot fail. SQLite cannot tell
    // how many rows `json_each` gives, so `CROSS JOIN` (which SQLite never reorders) makes
    // it start from the few wanted ids, not from every message of the folders.
    let ids = serde_json::to_string(ids).unwrap_or_default();
    let folders = serde_json::to_string(folders).unwrap_or_default();
    conn.prepare_cached(
        "WITH wanted (id, position) AS (SELECT value, key FROM json_each(?1)), \
         shown AS ( \
             SELECT fm.message_id, fm.folder_id, fm.date, fm.flags, row_number() OVER ( \
                 PARTITION BY fm.message_id \
                 ORDER BY fm.folder_id IS ?3 DESC, f.role IS 'all', f.position) AS choice \
             FROM wanted w CROSS JOIN folder_messages fm ON fm.message_id = w.id \
             JOIN folders f ON f.id = fm.folder_id \
             WHERE fm.folder_id IN (SELECT value FROM json_each(?2))) \
         SELECT m.id, s.date, m.subject, m.from_name, m.from_addr, m.snippet, s.flags, \
             m.has_attachments, s.folder_id, m.text_body \
         FROM wanted w JOIN shown s ON s.message_id = w.id AND s.choice = 1 \
         JOIN messages m ON m.id = w.id \
         ORDER BY w.position",
    )?
    .query_map(params![ids, folders, open], |row| {
        Ok(Found {
            row: message_row(row)?,
            folder: row.get(8)?,
            body: row.get(9)?,
        })
    })?
    .collect()
}

/// An attachment as listed in the reader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttachmentView {
    section: String,
    filename: Option<String>,
    mime_type: String,
    size: u32,
}

/// A message as shown in the reader. The HTML body is served separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageView {
    id: MessageId,
    account_id: AccountId,
    date: i64,
    subject: String,
    from_name: String,
    from_addr: String,
    to: String,
    cc: String,
    text_body: Option<String>,
    has_html: bool,
    /// The folders that hold it, All Mail last. The page acts on it there when it was not
    /// opened from a list: from the notification of a message a rule filed, say.
    folders: Vec<FolderId>,
    /// Read in every folder that holds it; flagged in some folder that holds it.
    #[serde(flatten)]
    marks: Marks,
    /// Stored before Content-IDs were kept: it is being read again from the server, and a
    /// `message_changed` event follows.
    refreshing: bool,
    attachments: Vec<AttachmentView>,
    /// Its List-Unsubscribe fields; `None` for a message stored before they were kept. The
    /// web layer turns them into the way to unsubscribe that the reader offers.
    #[serde(skip)]
    list: Option<ListHeader>,
    /// When the account last asked the sender to stop sending it mail (Unix time).
    unsubscribed_at: Option<i64>,
}

impl MessageView {
    /// The sender's address.
    pub fn sender_address(&self) -> &str {
        &self.from_addr
    }

    /// The account the message belongs to.
    pub fn account(&self) -> AccountId {
        self.account_id
    }

    /// Whether the message should be read again from the server (see `refreshing`).
    pub fn needs_refresh(&self) -> bool {
        self.refreshing
    }

    /// What its List-Unsubscribe fields say; `None` if they were not kept when it was
    /// stored.
    pub fn list_header(&self) -> Option<ListHeader> {
        self.list.clone()
    }
}

/// Loads a message for the reader.
///
/// # Returns
///
/// `None` if the user has no such message.
///
/// # Errors
///
/// Returns the database error.
pub fn get_message(
    conn: &Connection,
    user: UserId,
    id: MessageId,
) -> rusqlite::Result<Option<MessageView>> {
    let message = conn
        .prepare_cached(
            "SELECT m.id, m.account_id, m.date, m.subject, m.from_name, m.from_addr, m.to_addrs, \
             m.cc_addrs, m.text_body, m.html_body IS NOT NULL, \
             NOT EXISTS (SELECT 1 FROM folder_messages fm WHERE fm.message_id = m.id \
                         AND fm.flags & 1 = 0), \
             EXISTS (SELECT 1 FROM folder_messages fm WHERE fm.message_id = m.id \
                     AND fm.flags & 2 = 2), \
             m.refresh, m.list_unsubscribe, m.one_click, \
             (SELECT u.asked_at FROM unsubscribes u WHERE u.account_id = m.account_id \
                 AND u.sender = lower(m.from_addr)) \
             FROM messages m JOIN accounts a ON a.id = m.account_id \
             WHERE m.id = ?1 AND a.user_id = ?2",
        )?
        .query_row(params![id, user], |row| {
            let list: Option<String> = row.get(13)?;
            let one_click = row.get(14)?;
            Ok(MessageView {
                id: row.get(0)?,
                account_id: row.get(1)?,
                date: row.get(2)?,
                subject: row.get(3)?,
                from_name: row.get(4)?,
                from_addr: row.get(5)?,
                to: row.get(6)?,
                cc: row.get(7)?,
                text_body: row.get(8)?,
                has_html: row.get(9)?,
                folders: Vec::new(),
                marks: Marks {
                    seen: row.get(10)?,
                    flagged: row.get(11)?,
                },
                refreshing: row.get(12)?,
                attachments: Vec::new(),
                list: list.map(|value| ListHeader { value, one_click }),
                unsubscribed_at: row.get(15)?,
            })
        })
        .optional()?;
    let Some(mut message) = message else {
        return Ok(None);
    };
    message.folders = conn
        .prepare_cached(
            "SELECT f.id FROM folder_messages fm JOIN folders f ON f.id = fm.folder_id \
             WHERE fm.message_id = ?1 ORDER BY f.role IS 'all', f.position",
        )?
        .query_map([id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    message.attachments = conn
        .prepare_cached(
            "SELECT section, filename, mime_type, size FROM attachments \
             WHERE message_id = ?1 AND NOT inline ORDER BY section",
        )?
        .query_map([id], |row| {
            Ok(AttachmentView {
                section: row.get(0)?,
                filename: row.get(1)?,
                mime_type: row.get(2)?,
                size: row.get(3)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(Some(message))
}

/// A message's cleaned HTML body, with what deciding about its images needs.
#[derive(Debug)]
pub struct HtmlBody {
    /// The cleaned HTML.
    pub html: String,
    /// The sender's address.
    pub from_addr: String,
}

/// Loads a message's cleaned HTML body.
///
/// # Returns
///
/// `None` if the user has no such message or it has no HTML body.
///
/// # Errors
///
/// Returns the database error.
pub fn html_body(
    conn: &Connection,
    user: UserId,
    id: MessageId,
) -> rusqlite::Result<Option<HtmlBody>> {
    conn.prepare_cached(
        "SELECT m.html_body, m.from_addr FROM messages m JOIN accounts a ON a.id = m.account_id \
         WHERE m.id = ?1 AND a.user_id = ?2 AND m.html_body IS NOT NULL",
    )?
    .query_row(params![id, user], |row| {
        Ok(HtmlBody {
            html: row.get(0)?,
            from_addr: row.get(1)?,
        })
    })
    .optional()
}

/// A flag the user can change on a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageFlag {
    /// Read.
    Seen,
    /// Flagged (starred).
    Flagged,
    /// Replied to (set once a reply is sent).
    Answered,
}

impl MessageFlag {
    /// The flag as stored and sent to the server.
    pub fn flags(self) -> Flags {
        match self {
            Self::Seen => Flags::SEEN,
            Self::Flagged => Flags::FLAGGED,
            Self::Answered => Flags::ANSWERED,
        }
    }
}

/// What a local change to a message touched.
#[derive(Debug, PartialEq, Eq)]
pub struct Change {
    /// The message's account, whose worker copies the change to the server.
    pub account: AccountId,
    /// Folders whose messages or counts changed.
    pub folders: Vec<FolderId>,
}

/// The message's account, if it belongs to `user`.
fn owned_message(
    conn: &Connection,
    user: UserId,
    id: MessageId,
) -> rusqlite::Result<Option<AccountId>> {
    conn.prepare_cached(
        "SELECT m.account_id FROM messages m JOIN accounts a ON a.id = m.account_id \
         WHERE m.id = ?1 AND a.user_id = ?2",
    )?
    .query_row(params![id, user], |row| row.get(0))
    .optional()
}

/// Sets (`on`) or clears `flag` on a message in every folder that holds it, and recounts
/// those folders. The server is updated later by a job.
///
/// # Returns
///
/// `None` if the user has no such message.
///
/// # Errors
///
/// Returns the database error.
pub fn set_flag(
    conn: &Connection,
    user: UserId,
    id: MessageId,
    flag: MessageFlag,
    on: bool,
) -> rusqlite::Result<Option<Change>> {
    let Some(account) = owned_message(conn, user, id)? else {
        return Ok(None);
    };
    let bit = flag.flags();
    // Only rows whose flag actually changes, so their folders are the ones to recount.
    let sql = if on {
        "UPDATE folder_messages SET flags = flags | ?2 WHERE message_id = ?1 AND flags & ?2 = 0 \
         RETURNING folder_id"
    } else {
        "UPDATE folder_messages SET flags = flags & ~?2 WHERE message_id = ?1 AND flags & ?2 != 0 \
         RETURNING folder_id"
    };
    let folders: Vec<FolderId> = conn
        .prepare_cached(sql)?
        .query_map(params![id, bit], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    for folder in &folders {
        recount(conn, *folder)?;
    }
    Ok(Some(Change { account, folders }))
}

/// What marking a whole folder read changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderMarked {
    /// The folder's account, whose worker copies the change to the server.
    pub account: AccountId,
    /// The messages that were unread in the folder, in UID order.
    pub messages: Vec<MessageId>,
    /// Folders whose counts changed: the folder, and any other that holds the same
    /// messages (a Gmail label).
    pub folders: Vec<FolderId>,
}

/// Marks every unread message of `folder` read, in every folder that holds it, and
/// recounts each of those folders once. The server is updated later by jobs.
///
/// # Returns
///
/// `None` if the user has no such folder.
///
/// # Errors
///
/// Returns the database error.
pub fn mark_folder_read(
    conn: &Connection,
    user: UserId,
    folder: FolderId,
) -> rusqlite::Result<Option<FolderMarked>> {
    let Some(info) = folder_info(conn, user, folder)? else {
        return Ok(None);
    };
    let seen = MessageFlag::Seen.flags();
    let messages: Vec<MessageId> = conn
        .prepare_cached(
            "SELECT message_id FROM folder_messages WHERE folder_id = ?1 AND flags & ?2 = 0 \
             ORDER BY uid",
        )?
        .query_map(params![folder, seen], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    // The same update as set_flag's, but the folders are recounted once at the end rather
    // than once per message: a folder of thousands would otherwise be counted thousands
    // of times.
    let mut update = conn.prepare_cached(
        "UPDATE folder_messages SET flags = flags | ?2 WHERE message_id = ?1 AND flags & ?2 = 0 \
         RETURNING folder_id",
    )?;
    let mut folders: Vec<FolderId> = Vec::new();
    for message in &messages {
        for changed in update.query_map(params![message, seen], |row| row.get(0))? {
            folders.push(changed?);
        }
    }
    folders.sort_unstable_by_key(|folder| i64::from(*folder));
    folders.dedup();
    for changed in &folders {
        recount(conn, *changed)?;
    }
    Ok(Some(FolderMarked {
        account: info.account,
        messages,
        folders,
    }))
}

/// Where a message was before it was taken out of a folder, for a job to act on the
/// server or put it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unlinked {
    /// The message's account.
    pub account: AccountId,
    /// Its UID in the folder.
    pub uid: u32,
    /// Whether it had been read there.
    pub seen: bool,
}

/// Takes a message out of `folder` locally (a move or delete the server has not done yet).
/// The message row stays, so the copy that a move puts in another folder is linked to it
/// instead of being downloaded again.
///
/// # Returns
///
/// `None` if the user has no such message in that folder.
///
/// # Errors
///
/// Returns the database error.
pub fn unlink(
    conn: &Connection,
    user: UserId,
    id: MessageId,
    folder: FolderId,
) -> rusqlite::Result<Option<Unlinked>> {
    let Some(account) = owned_message(conn, user, id)? else {
        return Ok(None);
    };
    let removed: Option<(u32, Flags)> = conn
        .prepare_cached(
            "DELETE FROM folder_messages WHERE folder_id = ?1 AND message_id = ?2 \
             RETURNING uid, flags",
        )?
        .query_row(params![folder, id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((uid, flags)) = removed else {
        return Ok(None);
    };
    recount(conn, folder)?;
    Ok(Some(Unlinked {
        account,
        uid,
        seen: flags.contains(Flags::SEEN),
    }))
}

/// Takes messages out of `folder` locally, as [`unlink`] does, for mail rules: `messages`
/// are known to be there, each under its UID.
///
/// # Errors
///
/// Returns the database error.
pub fn take_out(
    conn: &Connection,
    folder: FolderId,
    messages: &[(MessageId, u32)],
) -> rusqlite::Result<()> {
    let mut delete =
        conn.prepare_cached("DELETE FROM folder_messages WHERE folder_id = ?1 AND uid = ?2")?;
    for (_, uid) in messages {
        delete.execute(params![folder, uid])?;
    }
    recount(conn, folder)
}

/// Puts messages back in `folder`, each under its UID, after the server refused to move or
/// delete them. Their flags are unknown here, so the caller should have them checked again.
///
/// # Errors
///
/// Returns the database error.
pub fn relink(
    conn: &Connection,
    folder: FolderId,
    messages: &[(MessageId, u32)],
) -> rusqlite::Result<()> {
    let mut insert = conn.prepare_cached(
        "INSERT OR IGNORE INTO folder_messages (folder_id, uid, message_id, date, flags) \
         SELECT ?1, ?2, id, date, 0 FROM messages WHERE id = ?3",
    )?;
    for (id, uid) in messages {
        insert.execute(params![folder, uid, id])?;
    }
    recount(conn, folder)
}

/// What emptying a folder took out of it locally, for jobs to delete on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Emptied {
    /// The folder's account, whose worker deletes the messages on the server.
    pub account: AccountId,
    /// The messages taken out, each with its UID in the folder, in UID order.
    pub messages: Vec<(MessageId, u32)>,
}

/// Takes every message out of the user's Trash or Junk locally, to be deleted for good on
/// the server by jobs. The message rows stay until the server has deleted them, so a
/// refusal can put them back.
///
/// # Returns
///
/// `None` if the user has no such folder, or it is neither Trash nor Junk.
///
/// # Errors
///
/// Returns the database error.
pub fn empty_folder(
    conn: &Connection,
    user: UserId,
    folder: FolderId,
) -> rusqlite::Result<Option<Emptied>> {
    let account: Option<AccountId> = conn
        .prepare_cached(
            "SELECT f.account_id FROM folders f JOIN accounts a ON a.id = f.account_id \
             WHERE f.id = ?1 AND a.user_id = ?2 AND f.role IN ('trash', 'junk')",
        )?
        .query_row(params![folder, user], |row| row.get(0))
        .optional()?;
    let Some(account) = account else {
        return Ok(None);
    };
    let mut messages: Vec<(MessageId, u32)> = conn
        .prepare_cached(
            "DELETE FROM folder_messages WHERE folder_id = ?1 RETURNING message_id, uid",
        )?
        .query_map([folder], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    messages.sort_unstable_by_key(|(_, uid)| *uid);
    recount(conn, folder)?;
    Ok(Some(Emptied { account, messages }))
}

/// A folder of the user's, with what moving mail into it needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderInfo {
    /// The folder's account.
    pub account: AccountId,
    /// Its name as the server spells it.
    pub name: String,
    /// Whether it is the account's Trash.
    pub trash: bool,
    /// Whether it has a special purpose (the inbox, Sent, Trash, ...).
    pub special: bool,
}

/// Looks up one of the user's folders.
///
/// # Errors
///
/// Returns the database error.
pub fn folder_info(
    conn: &Connection,
    user: UserId,
    folder: FolderId,
) -> rusqlite::Result<Option<FolderInfo>> {
    conn.prepare_cached(
        "SELECT f.account_id, f.name, f.role IS 'trash', f.role IS NOT NULL FROM folders f \
         JOIN accounts a ON a.id = f.account_id WHERE f.id = ?1 AND a.user_id = ?2",
    )?
    .query_row(params![folder, user], |row| {
        Ok(FolderInfo {
            account: row.get(0)?,
            name: row.get(1)?,
            trash: row.get(2)?,
            special: row.get(3)?,
        })
    })
    .optional()
}

/// A folder's name as the server spells it.
///
/// # Errors
///
/// Returns the database error.
pub fn folder_name(conn: &Connection, folder: FolderId) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT name FROM folders WHERE id = ?1")?
        .query_row([folder], |row| row.get(0))
        .optional()
}

/// The account's folder with a special `role` ("sent", "drafts", ...), as the server names
/// it.
///
/// # Errors
///
/// Returns the database error.
pub fn folder_with_role(
    conn: &Connection,
    account: AccountId,
    role: &str,
) -> rusqlite::Result<Option<(FolderId, String)>> {
    conn.prepare_cached(
        "SELECT id, name FROM folders WHERE account_id = ?1 AND role = ?2 ORDER BY position LIMIT 1",
    )?
    .query_row(params![account, role], |row| Ok((row.get(0)?, row.get(1)?)))
    .optional()
}

/// A copy of a message on the server: its folder and UID there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// The folder's row.
    pub folder: FolderId,
    /// The folder's name as the server spells it.
    pub name: String,
    /// The message's UID in it.
    pub uid: u32,
}

/// One of a user's messages, and its whole header block if it was downloaded.
#[derive(Debug, PartialEq, Eq)]
pub struct Headers {
    /// The message's account.
    pub account: AccountId,
    /// The header block as the server sent it; `None` until downloaded.
    pub raw: Option<Vec<u8>>,
}

/// Reads the whole header block kept for one of `user`'s messages.
///
/// # Returns
///
/// `None` if `user` has no such message.
///
/// # Errors
///
/// Returns the database error.
pub fn headers(
    conn: &Connection,
    user: UserId,
    id: MessageId,
) -> rusqlite::Result<Option<Headers>> {
    conn.prepare_cached(
        "SELECT m.account_id, m.headers FROM messages m JOIN accounts a ON a.id = m.account_id \
         WHERE m.id = ?1 AND a.user_id = ?2",
    )?
    .query_row(params![id, user], |row| {
        Ok(Headers {
            account: row.get(0)?,
            raw: row.get(1)?,
        })
    })
    .optional()
}

/// Keeps a message's whole header block, downloaded when the user asked to see it (or
/// opened a message stored before its List-Unsubscribe fields were kept, which this reads).
///
/// # Errors
///
/// Returns the database error.
pub fn store_headers(conn: &Connection, id: MessageId, raw: &[u8]) -> rusqlite::Result<()> {
    let list = unsubscribe::list_header(raw);
    conn.prepare_cached(
        "UPDATE messages SET headers = ?2, list_unsubscribe = ?3, one_click = ?4 WHERE id = ?1",
    )?
    .execute(params![id, raw, list.value, list.one_click])?;
    Ok(())
}

/// Reads a message's List-Unsubscribe fields from its kept header block, for a message
/// stored before those fields were kept, and stores them.
///
/// # Returns
///
/// What they say; `None` if the header block is not kept either.
///
/// # Errors
///
/// Returns the database error.
pub fn read_list_header(conn: &Connection, id: MessageId) -> rusqlite::Result<Option<ListHeader>> {
    let raw: Option<Vec<u8>> = conn
        .prepare_cached("SELECT headers FROM messages WHERE id = ?1")?
        .query_row([id], |row| row.get(0))
        .optional()?
        .flatten();
    let Some(raw) = raw else {
        return Ok(None);
    };
    store_headers(conn, id, &raw)?;
    Ok(Some(unsubscribe::list_header(&raw)))
}

/// What unsubscribing from a message's list needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    /// The message's sender.
    pub from_addr: String,
    /// Its List-Unsubscribe fields; `None` if they were not kept when it was stored.
    pub list: Option<ListHeader>,
    /// The account's own display name, for the From of an unsubscribe mail.
    pub account_name: Option<String>,
    /// The account's own address.
    pub account_email: String,
}

/// Loads what unsubscribing from a message's list needs.
///
/// # Returns
///
/// `None` if there is no such message.
///
/// # Errors
///
/// Returns the database error.
pub fn subscription(conn: &Connection, id: MessageId) -> rusqlite::Result<Option<Subscription>> {
    conn.prepare_cached(
        "SELECT m.from_addr, m.list_unsubscribe, m.one_click, a.display_name, a.email \
         FROM messages m JOIN accounts a ON a.id = m.account_id WHERE m.id = ?1",
    )?
    .query_row([id], |row| {
        let value: Option<String> = row.get(1)?;
        let one_click: bool = row.get(2)?;
        Ok(Subscription {
            from_addr: row.get(0)?,
            list: value.map(|value| ListHeader { value, one_click }),
            account_name: row.get(3)?,
            account_email: row.get(4)?,
        })
    })
    .optional()
}

/// Records that an account asked a sender to stop sending it mail, at `asked_at` (Unix
/// time). Asking again moves the time.
///
/// # Errors
///
/// Returns the database error.
pub fn record_unsubscribe(
    conn: &Connection,
    account: AccountId,
    sender: &str,
    asked_at: i64,
) -> rusqlite::Result<()> {
    // SQLite's `lower` changes ASCII letters only, as `to_ascii_lowercase` does: the reader's
    // query compares with it.
    conn.prepare_cached(
        "INSERT INTO unsubscribes (account_id, sender, asked_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT (account_id, sender) DO UPDATE SET asked_at = excluded.asked_at",
    )?
    .execute(params![account, sender.to_ascii_lowercase(), asked_at])?;
    Ok(())
}

/// Where a message is stored on the server.
///
/// # Errors
///
/// Returns the database error.
pub fn places(conn: &Connection, id: MessageId) -> rusqlite::Result<Vec<Place>> {
    conn.prepare_cached(
        "SELECT f.id, f.name, fm.uid FROM folder_messages fm JOIN folders f ON f.id = fm.folder_id \
         WHERE fm.message_id = ?1 ORDER BY f.id",
    )?
    .query_map([id], |row| {
        Ok(Place {
            folder: row.get(0)?,
            name: row.get(1)?,
            uid: row.get(2)?,
        })
    })?
    .collect()
}

/// Makes the next sync compare every stored flag of `folders` with the server, so a local
/// change the server never received is undone.
///
/// # Errors
///
/// Returns the database error.
pub fn recheck_flags(conn: &Connection, folders: &[FolderId]) -> rusqlite::Result<()> {
    for folder in folders {
        conn.prepare_cached(
            "UPDATE folders SET server_status = NULL, flags_checked_at = 0 WHERE id = ?1",
        )?
        .execute([folder])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_connection;

    fn folder_with_messages(conn: &Connection, count: i64) -> (UserId, FolderId) {
        let user: UserId = conn
            .query_row(
                "INSERT INTO users (username) VALUES ('joe') RETURNING id",
                [],
                |row| row.get(0),
            )
            .expect("user");
        let account: AccountId = conn
            .query_row(
                "INSERT INTO accounts (user_id, label, email, login, password_enc, imap_host, \
                 imap_port, smtp_host, smtp_port) \
                 VALUES (?1, 'joe', 'joe@example.com', 'joe', X'', 'imap', 993, 'smtp', 465) \
                 RETURNING id",
                [user],
                |row| row.get(0),
            )
            .expect("account");
        let plan = FolderPlan {
            name: "INBOX".to_owned(),
            display_name: "Inbox".to_owned(),
            depth: 0,
            position: 0,
            role: Some(Role::Inbox),
            within: None,
        };
        let folder = reconcile_folders(conn, account, &[plan]).expect("folder")[0].id;
        for number in 0..count {
            // Pairs of messages share a date, so the id must break ties.
            let message = NewMessage {
                date: (number / 2).saturating_add(1_000),
                subject: number.to_string(),
                ..NewMessage::default()
            };
            let id = insert_message(conn, account, &message).expect("inserted");
            let uid = u32::try_from(number.saturating_add(1)).expect("small");
            link(conn, folder, uid, id, message.date, Flags::default()).expect("linked");
        }
        (user, folder)
    }

    #[test]
    fn pages_cover_every_message_once_newest_first() {
        let conn = test_connection();
        let total = i64::from(PAGE_SIZE) * 2 + 1;
        let (user, folder) = folder_with_messages(&conn, total);

        let mut subjects = Vec::new();
        let mut cursor = None;
        let mut pages = 0;
        loop {
            let page = list_messages(&conn, user, folder, cursor)
                .expect("query runs")
                .expect("folder found");
            pages += 1;
            subjects.extend(page.messages.iter().map(|row| row.subject.clone()));
            match page.next {
                Some(next) => cursor = Some(next.parse().expect("cursor parses")),
                None => break,
            }
        }

        let expected: Vec<String> = (0..total).rev().map(|number| number.to_string()).collect();
        assert_eq!(pages, 3);
        assert_eq!(subjects, expected);
    }

    #[test]
    fn searches_skip_trash_and_junk_and_show_each_result_from_one_folder() {
        let conn = test_connection();
        let (user, inbox) = folder_with_messages(&conn, 1);
        let account: AccountId = conn
            .query_row(
                "SELECT account_id FROM folders WHERE id = ?1",
                [inbox],
                |row| row.get(0),
            )
            .expect("account");
        let plans: Vec<FolderPlan> = [
            ("INBOX", Some(Role::Inbox)),
            ("All Mail", Some(Role::All)),
            ("Trash", Some(Role::Trash)),
            ("Work", None),
        ]
        .into_iter()
        .enumerate()
        .map(|(position, (name, role))| FolderPlan {
            name: name.to_owned(),
            display_name: name.to_owned(),
            depth: 0,
            position: u32::try_from(position).expect("small"),
            role,
            within: None,
        })
        .collect();
        let ids: Vec<FolderId> = reconcile_folders(&conn, account, &plans)
            .expect("folders")
            .iter()
            .map(|folder| folder.id)
            .collect();
        let (all, trash, work) = (ids[1], ids[2], ids[3]);
        let message: MessageId = conn
            .query_row("SELECT id FROM messages", [], |row| row.get(0))
            .expect("message");
        for folder in [all, work] {
            link(&conn, folder, 1, message, 1_000, Flags::default()).expect("linked");
        }
        let found = |folders: &[FolderId], open: Option<FolderId>| -> Vec<FolderId> {
            found_rows(&conn, &[i64::from(message), 999], folders, open)
                .expect("rows")
                .iter()
                .map(|found| found.folder)
                .collect()
        };

        // In any order: a search does not care.
        let mut everywhere: Vec<i64> = search_folders(&conn, user, account, None)
            .expect("query runs")
            .expect("account found")
            .into_iter()
            .map(i64::from)
            .collect();
        everywhere.sort_unstable();
        let only_trash = search_folders(&conn, user, account, Some(trash)).expect("query runs");
        let elsewhere = search_folders(&conn, user, account, Some(FolderId::from(999)));
        let stranger = search_folders(&conn, UserId::from(999), account, None);

        assert_eq!(everywhere, [inbox, all, work].map(i64::from));
        assert_eq!(only_trash, Some(vec![trash]));
        assert_eq!(elsewhere.expect("query runs"), None);
        assert_eq!(stranger.expect("query runs"), None);
        assert_eq!(
            found(&[inbox, all, work], None),
            [inbox],
            "first in the sidebar"
        );
        assert_eq!(
            found(&[inbox, all, work], Some(work)),
            [work],
            "the open folder"
        );
        assert_eq!(found(&[all, work], None), [work], "All Mail last");
        assert_eq!(found(&[trash], None), [], "in no folder searched");
    }

    #[test]
    fn expunged_messages_are_deleted_once_no_folder_holds_them() {
        let conn = test_connection();
        let (_, folder) = folder_with_messages(&conn, 2);
        let known = known_flags(&conn, folder).expect("known");

        let changed =
            apply_server_flags(&conn, folder, &known, &[(2, Flags::SEEN)]).expect("applied");

        let remaining: Vec<(u32, Flags)> = known_flags(&conn, folder)
            .expect("known")
            .into_iter()
            .collect();
        let messages: u32 = conn
            .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
            .expect("count");
        assert!(changed);
        assert_eq!(remaining, [(2, Flags::SEEN)]);
        assert_eq!(messages, 1);
    }

    #[test]
    fn a_message_taken_out_of_a_folder_can_be_put_back() {
        let conn = test_connection();
        let (user, folder) = folder_with_messages(&conn, 2);
        let message: MessageId = conn
            .query_row(
                "SELECT message_id FROM folder_messages WHERE uid = 2",
                [],
                |row| row.get(0),
            )
            .expect("message");
        let total = || -> u32 {
            conn.query_row("SELECT total FROM folders WHERE id = ?1", [folder], |row| {
                row.get(0)
            })
            .expect("count")
        };

        let unlinked = unlink(&conn, user, message, folder).expect("unlinked");
        let total_after_unlink = total();
        let twice = unlink(&conn, user, message, folder).expect("ran");
        let kept = get_message(&conn, user, message).expect("read").is_some();
        relink(&conn, folder, &[(message, 2)]).expect("relinked");
        let total_after_relink = total();
        unlink(&conn, user, message, folder).expect("unlinked again");
        delete_orphans(&conn, &[message]).expect("purged");

        assert_eq!(unlinked.map(|unlinked| unlinked.uid), Some(2));
        assert_eq!(total_after_unlink, 1);
        assert_eq!(twice, None);
        assert!(kept, "an unlinked message waits for its new folder");
        assert_eq!(total_after_relink, 2);
        assert!(get_message(&conn, user, message).expect("read").is_none());
        assert_eq!(
            folder_info(&conn, user, folder)
                .expect("read")
                .map(|info| info.name),
            Some("INBOX".to_owned())
        );
        assert_eq!(
            folder_info(&conn, UserId::from(999), folder).expect("read"),
            None
        );
    }

    #[test]
    fn an_unsubscribe_is_shown_on_every_message_of_the_sender() {
        let conn = test_connection();
        let (user, _) = folder_with_messages(&conn, 2);
        conn.execute(
            "UPDATE messages SET from_addr = CASE subject WHEN '0' THEN 'News@List.example' \
             ELSE 'other@list.example' END",
            [],
        )
        .expect("senders");
        let ids: Vec<(MessageId, AccountId)> = conn
            .prepare("SELECT id, account_id FROM messages ORDER BY subject")
            .expect("query")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("messages");
        let asked_at = |id| {
            get_message(&conn, user, id)
                .expect("read")
                .expect("found")
                .unsubscribed_at
        };

        record_unsubscribe(&conn, ids[0].1, "news@list.EXAMPLE", 100).expect("recorded");
        record_unsubscribe(&conn, ids[0].1, "news@list.example", 200).expect("asked again");

        assert_eq!(asked_at(ids[0].0), Some(200));
        assert_eq!(asked_at(ids[1].0), None);
    }

    #[test]
    fn kept_headers_give_the_list_fields() {
        let conn = test_connection();
        folder_with_messages(&conn, 1);
        let id: MessageId = conn
            .query_row("SELECT id FROM messages", [], |row| row.get(0))
            .expect("message");

        let none = read_list_header(&conn, id).expect("read");
        store_headers(
            &conn,
            id,
            b"List-Unsubscribe: <mailto:u@list.example>\r\n\r\n",
        )
        .expect("stored");
        let found = subscription(&conn, id).expect("read").expect("found");

        assert_eq!(none, None);
        assert_eq!(
            found.list,
            Some(ListHeader {
                value: "<mailto:u@list.example>".to_owned(),
                one_click: false,
            })
        );
        assert_eq!(found.account_email, "joe@example.com");
    }

    #[test]
    fn marking_read_updates_flags_and_counts_once() {
        let conn = test_connection();
        let (user, folder) = folder_with_messages(&conn, 2);
        let message: MessageId = conn
            .query_row(
                "SELECT message_id FROM folder_messages WHERE uid = 1",
                [],
                |row| row.get(0),
            )
            .expect("message");
        let unread = || -> u32 {
            conn.query_row(
                "SELECT unread FROM folders WHERE id = ?1",
                [folder],
                |row| row.get(0),
            )
            .expect("count")
        };
        recount(&conn, folder).expect("counted");

        let read = set_flag(&conn, user, message, MessageFlag::Seen, true).expect("marked");
        let unread_after_read = unread();
        let again = set_flag(&conn, user, message, MessageFlag::Seen, true).expect("marked again");
        let shown = get_message(&conn, user, message)
            .expect("read")
            .expect("found");
        let stranger =
            set_flag(&conn, UserId::from(999), message, MessageFlag::Seen, false).expect("ran");
        let unmarked = set_flag(&conn, user, message, MessageFlag::Seen, false).expect("unmarked");
        recheck_flags(&conn, &[folder]).expect("reset");
        let (status, checked): (Option<String>, i64) = conn
            .query_row(
                "SELECT server_status, flags_checked_at FROM folders WHERE id = ?1",
                [folder],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("state");

        let account = read.as_ref().expect("found").account;
        assert_eq!(
            read,
            Some(Change {
                account,
                folders: vec![folder]
            })
        );
        assert_eq!(unread_after_read, 1);
        assert_eq!(
            again,
            Some(Change {
                account,
                folders: Vec::new()
            })
        );
        assert!(shown.marks.seen);
        assert_eq!(stranger, None);
        assert_eq!(unmarked.map(|change| change.folders), Some(vec![folder]));
        assert_eq!(unread(), 2);
        assert_eq!(
            places(&conn, message).expect("places"),
            [Place {
                folder,
                name: "INBOX".to_owned(),
                uid: 1
            }]
        );
        assert_eq!((status, checked), (None, 0));
    }

    #[test]
    fn marking_a_folder_read_reaches_every_copy_and_counts_once() {
        let conn = test_connection();
        let (user, inbox) = folder_with_messages(&conn, 3);
        let account: AccountId = conn
            .query_row(
                "SELECT account_id FROM folders WHERE id = ?1",
                [inbox],
                |row| row.get(0),
            )
            .expect("account");
        let plan = |name: &str, position, role| FolderPlan {
            name: name.to_owned(),
            display_name: name.to_owned(),
            depth: 0,
            position,
            role,
            within: None,
        };
        let plans = [plan("INBOX", 0, Some(Role::Inbox)), plan("Work", 1, None)];
        let label = reconcile_folders(&conn, account, &plans).expect("folders")[1].id;
        let id_of = |uid: u32| -> MessageId {
            conn.query_row(
                "SELECT message_id FROM folder_messages WHERE folder_id = ?1 AND uid = ?2",
                params![inbox, uid],
                |row| row.get(0),
            )
            .expect("message")
        };
        let unread = |folder: FolderId| -> u32 {
            conn.query_row(
                "SELECT unread FROM folders WHERE id = ?1",
                [folder],
                |row| row.get(0),
            )
            .expect("count")
        };
        // The third message is also under a label (Gmail); the second was read already.
        link(&conn, label, 7, id_of(3), 1_001, Flags::default()).expect("linked");
        set_flag(&conn, user, id_of(2), MessageFlag::Seen, true).expect("marked");
        recount(&conn, inbox).expect("counted");
        recount(&conn, label).expect("counted");

        let marked = mark_folder_read(&conn, user, inbox)
            .expect("marked")
            .expect("found");
        let counts = (unread(inbox), unread(label));
        let again = mark_folder_read(&conn, user, inbox)
            .expect("ran")
            .expect("found");
        let stranger = mark_folder_read(&conn, UserId::from(999), inbox).expect("ran");

        assert_eq!(
            marked,
            FolderMarked {
                account,
                messages: vec![id_of(1), id_of(3)],
                folders: vec![inbox, label],
            }
        );
        assert_eq!(counts, (0, 0));
        assert!(again.messages.is_empty() && again.folders.is_empty());
        assert_eq!(stranger, None);
    }
}
