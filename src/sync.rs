//! One sync pass over an account: brings the stored folders and messages in line with the
//! server.
//!
//! A pass downloads at most [`PASS_LIMIT`] new messages per folder, newest first, so recent
//! mail in every folder shows up before the backfill of a large mailbox is done. The caller
//! runs further passes while [`sync_account`] reports a backlog.

use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use thiserror::Error;

use crate::db::{AccountId, FolderId, MessageId, Pool};
use crate::display;
use crate::folders;
use crate::mail::MailError;
use crate::mailbox::{self, FolderPlan, FolderState, NewAttachment, NewMessage, SyncFolder};
use crate::mime::{self, Envelope};
use crate::pushes::ReadBy;
use crate::remote::{Flags, FolderStatus, MailStore, Part, RemoteFolder, Role, Section, Summary};
use crate::rules::{self, Filed, Incoming};

/// Messages fetched per IMAP command.
const BATCH: usize = 100;
/// New messages downloaded per folder in one pass. Each pass re-checks the flags of every
/// stored message, so passes should not be too short either.
const PASS_LIMIT: usize = 2000;
/// Larger text parts are not downloaded during sync.
const MAX_BODY_PART: u32 = 2 * 1024 * 1024;
/// A Date header further ahead of the arrival time than this is not believed.
const MAX_CLOCK_SKEW: i64 = 24 * 60 * 60;
/// How often (seconds) the flags of every stored message are compared with a server that
/// lacks CONDSTORE: its STATUS reveals read/unread changes only, not stars or replies.
const FLAG_RECHECK: i64 = 15 * 60;
/// The same with CONDSTORE, where it only catches an expunge hidden in the message count
/// by a message that could not be stored.
const FULL_RECHECK: i64 = 6 * 60 * 60;

/// What a sync pass reports as it goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncEvent {
    /// The stored messages of a folder changed.
    FolderChanged(FolderId),
    /// Unread messages arrived in the inbox since the previous pass.
    NewMail(FolderId, Vec<MessageId>, ReadBy),
}

/// Unix time now, in seconds.
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

/// Why a sync pass stopped.
#[derive(Debug, Error)]
pub enum SyncError {
    /// The server failed or the connection broke.
    #[error(transparent)]
    Mail(#[from] MailError),
    /// A database error.
    #[error("database: {0}")]
    Database(#[from] rusqlite::Error),
    /// No database connection was available.
    #[error("database pool: {0}")]
    Pool(#[from] r2d2::Error),
    /// The mail rules could not be run on new mail.
    #[error("mail rules: {0:#}")]
    Rules(anyhow::Error),
}

/// Carried from one pass over an account to the next: messages that arrived in All Mail
/// (Gmail) before the inbox showed them, because they came after the pass had looked there.
/// The next pass finds them stored already, and would otherwise take them for mail the user
/// moved back to the inbox, which the rules leave alone.
#[derive(Debug, Default)]
pub struct EarlyMail(HashSet<MessageId>);

/// Order in the sidebar: the special folders first, in a fixed order.
fn display_rank(role: Option<Role>) -> u8 {
    match role {
        Some(Role::Inbox) => 0,
        Some(Role::Flagged) => 1,
        Some(Role::Drafts) => 2,
        Some(Role::Sent) => 3,
        Some(Role::Archive) => 4,
        Some(Role::All) => 5,
        Some(Role::Junk) => 6,
        Some(Role::Trash) => 7,
        None => 8,
    }
}

/// Order of syncing: the inbox first, the big or unimportant folders last.
fn sync_rank(role: Option<Role>) -> u8 {
    match role {
        Some(Role::Inbox) => 0,
        Some(Role::All | Role::Junk | Role::Trash) => 2,
        _ => 1,
    }
}

/// Works out display names, nesting and order of the server's folders.
///
/// Special folders are listed first, unindented, each with the folders inside it ("2025"
/// in Archive). The others follow as a tree, sorted by name. The inbox is not shown as a
/// parent: on servers that keep every folder under it ("INBOX.Work"), "Work" is shown at
/// the top level.
fn plan_folders(remote: &[RemoteFolder]) -> Vec<FolderPlan> {
    let roles: HashMap<&str, Option<Role>> = remote
        .iter()
        .map(|folder| (folder.name.as_str(), folder.role))
        .collect();
    let inbox_is_root = folders::root(remote).is_some();
    let mut planned: Vec<(u8, Vec<String>, FolderPlan)> = remote
        .iter()
        .map(|folder| {
            let segments = folder.segments();
            let delimiter = folder.delimiter.as_deref().unwrap_or_default();
            // The role of the ancestor the first `length` segments name, if it is listed.
            let ancestor = |length: usize| {
                let name = segments.get(..length)?.join(delimiter);
                roles.get(name.as_str()).copied()
            };
            let decoded: Vec<String> = segments
                .iter()
                .map(|segment| mime::decode_folder_name(segment))
                .collect();
            // The innermost special ancestor: how many segments name it, and its role.
            let special = (1..segments.len())
                .rev()
                .find_map(|length| Some((length, ancestor(length)??)));
            // How many listed folders it is shown in below the first `length` segments.
            let ordinary = |length: usize| {
                (length.saturating_add(1)..segments.len())
                    .filter_map(ancestor)
                    .count()
            };
            let (rank, depth, key) = match (folder.role, special) {
                (Some(role), _) => (display_rank(Some(role)), 0, decoded.clone()),
                (None, None) => (display_rank(None), ordinary(0), decoded.clone()),
                (None, Some((length, Role::Inbox))) => (
                    display_rank(None),
                    ordinary(length),
                    decoded.iter().skip(length).cloned().collect(),
                ),
                // The whole name as the key puts it right after that folder.
                (None, Some((length, role))) => (
                    display_rank(Some(role)),
                    ordinary(length).saturating_add(1),
                    decoded.clone(),
                ),
            };
            let display_name = match folder.role {
                Some(Role::Inbox) => "Inbox".to_owned(),
                _ => decoded.last().cloned().unwrap_or_default(),
            };
            // The folder it is in, if the sidebar does not show it there.
            let outer = segments.len().saturating_sub(1);
            let within = match ancestor(outer) {
                _ if outer == 0 => None,
                // Unless that is where this server has its top level.
                Some(Some(Role::Inbox)) => (!inbox_is_root).then(|| "Inbox".to_owned()),
                Some(_) => None,
                None => decoded.iter().take(outer).next_back().cloned(),
            };
            let sort_key = key.iter().map(|segment| segment.to_lowercase()).collect();
            let plan = FolderPlan {
                name: folder.name.clone(),
                display_name,
                depth: u32::try_from(depth).unwrap_or(u32::MAX),
                position: 0,
                role: folder.role,
                within,
            };
            (rank, sort_key, plan)
        })
        .collect();
    planned.sort_by(|(rank_a, key_a, _), (rank_b, key_b, _)| (rank_a, key_a).cmp(&(rank_b, key_b)));
    (0..)
        .zip(planned)
        .map(|(position, (_, _, plan))| FolderPlan { position, ..plan })
        .collect()
}

/// Stores the server's folder list: adds new folders, updates names and order, and forgets
/// folders that are gone, with their messages. Run it in a transaction.
///
/// # Arguments
///
/// * `conn` - Connection or transaction to write with
/// * `account` - The account
/// * `listed` - Every folder on the server
///
/// # Returns
///
/// The stored folders, in the order to sync them in.
///
/// # Errors
///
/// Returns the database error.
pub fn store_folders(
    conn: &Connection,
    account: AccountId,
    listed: &[RemoteFolder],
) -> rusqlite::Result<Vec<SyncFolder>> {
    let mut plans = plan_folders(listed);
    plans.sort_by_key(|plan| (sync_rank(plan.role), plan.position));
    mailbox::reconcile_folders(conn, account, &plans)
}

/// Downloaded body parts: for each UID, the sections and their encoded content.
type Bodies = HashMap<u32, Vec<(Section, Vec<u8>)>>;

/// Indexes into a message's parts of the text and HTML bodies to download.
struct BodyPlan {
    text: Option<usize>,
    html: Option<usize>,
}

impl BodyPlan {
    fn new(parts: &[Part]) -> Self {
        let find = |mime_type: &str| {
            parts.iter().position(|part| {
                !part.attachment && part.mime_type == mime_type && part.size <= MAX_BODY_PART
            })
        };
        Self {
            text: find("text/plain"),
            html: find("text/html"),
        }
    }

    fn sections(&self, parts: &[Part]) -> Vec<Section> {
        [self.text, self.html]
            .into_iter()
            .flatten()
            .filter_map(|index| parts.get(index))
            .map(|part| part.section.clone())
            .collect()
    }
}

/// Fetches summaries, splitting the batch when the server's answer cannot be parsed, so one
/// malformed message cannot stop the sync. A message that cannot be read on its own is
/// skipped; the next pass tries it again.
fn fetch_summaries(store: &mut dyn MailStore, uids: &[u32]) -> Result<Vec<Summary>, MailError> {
    match store.summaries(uids) {
        Err(MailError::Imap(imap::Error::Parse(error))) => {
            if let [uid] = uids {
                tracing::warn!(
                    uid,
                    "skipping a message the server describes unreadably: {error}"
                );
                return Ok(Vec::new());
            }
            let (first, second) = uids.split_at(uids.len() / 2);
            let mut summaries = fetch_summaries(store, first)?;
            summaries.extend(fetch_summaries(store, second)?);
            Ok(summaries)
        }
        other => other,
    }
}

/// Downloads the body parts of `messages`. Messages with the same part layout share one
/// FETCH command.
///
/// # Returns
///
/// For each UID, the fetched sections and their encoded content.
fn fetch_bodies(
    store: &mut dyn MailStore,
    messages: &[(Summary, Envelope)],
) -> Result<Bodies, MailError> {
    let mut groups: HashMap<Vec<Section>, Vec<u32>> = HashMap::new();
    for (summary, _) in messages {
        let sections = BodyPlan::new(&summary.parts).sections(&summary.parts);
        if !sections.is_empty() {
            groups.entry(sections).or_default().push(summary.uid);
        }
    }
    let mut bodies = Bodies::new();
    for (sections, uids) in groups {
        for (uid, contents) in store.sections(&uids, &sections)? {
            let fetched = sections
                .iter()
                .cloned()
                .zip(contents)
                .filter_map(|(section, content)| Some((section, content?)));
            bodies.entry(uid).or_default().extend(fetched);
        }
    }
    Ok(bodies)
}

/// Builds the stored form of a message from its summary and downloaded body parts.
fn build_message(
    summary: &Summary,
    envelope: Envelope,
    contents: &[(Section, Vec<u8>)],
) -> NewMessage {
    let plan = BodyPlan::new(&summary.parts);
    let decode = |index: Option<usize>| {
        let part = summary.parts.get(index?)?;
        let (_, content) = contents
            .iter()
            .find(|(section, _)| *section == part.section)?;
        mime::decode_part(part, content)
    };
    let html = decode(plan.html).map(|html| mime::clean_html(&html));
    let text = decode(plan.text).or_else(|| html.as_deref().map(mime::html_to_text));
    // Images the HTML shows by Content-ID belong in the body, not in the list of files.
    let shown: HashSet<String> = html
        .as_deref()
        .map_or_default(display::cid_references)
        .into_iter()
        .collect();
    let date = match (envelope.date, summary.internal_date) {
        (Some(sent), Some(received)) if sent > received.saturating_add(MAX_CLOCK_SKEW) => received,
        (Some(sent), _) => sent,
        (None, received) => received.unwrap_or(0),
    };
    NewMessage {
        message_id: envelope.message_id,
        date,
        subject: envelope.subject,
        from_name: envelope.from_name,
        from_addr: envelope.from_addr,
        to: envelope.to,
        cc: envelope.cc,
        reply_to: envelope.reply_to,
        references: envelope.references,
        list: envelope.list,
        snippet: text.as_deref().map_or_default(mime::snippet),
        text_body: text,
        html_body: html,
        size: summary.size,
        attachments: summary
            .parts
            .iter()
            .filter(|part| part.attachment)
            .map(|part| NewAttachment {
                section: part.section.to_string(),
                filename: part.filename.clone(),
                mime_type: part.mime_type.clone(),
                size: part.size,
                content_id: part.content_id.clone(),
                inline: part.mime_type.starts_with("image/")
                    && part
                        .content_id
                        .as_ref()
                        .is_some_and(|id| shown.contains(id)),
            })
            .collect(),
    }
}

/// Reads one message of the open folder again: its structure and bodies, as a sync would
/// have stored it.
///
/// # Returns
///
/// `None` if the folder no longer has the UID.
///
/// # Errors
///
/// Returns the IMAP failure.
pub fn read_message(store: &mut dyn MailStore, uid: u32) -> Result<Option<NewMessage>, MailError> {
    let Some(summary) = store.summaries(&[uid])?.pop() else {
        return Ok(None);
    };
    let envelope = mime::parse_envelope(&summary.header);
    let fetched = [(summary, envelope)];
    let bodies = fetch_bodies(store, &fetched)?;
    let [(summary, envelope)] = fetched;
    let contents = bodies.get(&uid).map_or(&[][..], Vec::as_slice);
    Ok(Some(build_message(&summary, envelope, contents)))
}

/// Where a folder's new messages are stored, and which of them are news.
struct Intake<'a> {
    account: AccountId,
    folder: &'a SyncFolder,
    /// This is neither the folder's first sync, nor the first since the server gave its
    /// messages new UIDs: only then are messages above `folder.synced_uid` new mail.
    settled: bool,
}

impl Intake<'_> {
    /// Whether the message `uid` arrived in the folder since the last pass, as opposed to
    /// older mail that a first sync or a long backfill fills in.
    fn arrived(&self, uid: u32) -> bool {
        self.settled && uid > self.folder.synced_uid
    }

    /// Lets the mail rules file what arrived in the inbox. `unknown` holds the messages
    /// rsmail had not seen before: one it had is there because the user moved it back, or
    /// is another copy, and stays. In All Mail, notes the messages for the inbox's next
    /// sync instead.
    fn file(
        &self,
        conn: &Connection,
        linked: &[(u32, MessageId, Flags)],
        unknown: &HashSet<MessageId>,
        early: &mut EarlyMail,
    ) -> Result<Filed, SyncError> {
        let arrived = linked
            .iter()
            .filter(|(uid, message, _)| self.arrived(*uid) && unknown.contains(message));
        match self.folder.role {
            Some(Role::Inbox) => {
                let arrivals: Vec<Incoming> = arrived
                    .map(|&(uid, message, flags)| Incoming {
                        message,
                        uid,
                        seen: flags.contains(Flags::SEEN),
                    })
                    .collect();
                rules::file_arrivals(conn, self.account, self.folder.id, &arrivals)
                    .map_err(SyncError::Rules)
            }
            Some(Role::All) => {
                early.0.extend(arrived.map(|(_, message, _)| *message));
                Ok(Filed::default())
            }
            _ => Ok(Filed::default()),
        }
    }
}

/// A batch of new messages once stored.
struct StoredBatch {
    /// The UID, stored message and flags of each.
    linked: Vec<(u32, MessageId, Flags)>,
    /// What the mail rules did with them.
    filed: Filed,
}

/// Downloads and stores one batch of new messages of the open folder, and lets the mail
/// rules file those that just arrived in the inbox, in one transaction. A message whose
/// Message-ID is already stored for the account is linked, not downloaded again.
fn store_batch(
    pool: &Pool,
    store: &mut dyn MailStore,
    intake: &Intake<'_>,
    uids: &[u32],
    early: &mut EarlyMail,
) -> Result<StoredBatch, SyncError> {
    let (account, folder) = (intake.account, intake.folder.id);
    let summaries = fetch_summaries(store, uids)?;
    let mut known: Vec<(u32, MessageId, i64, Flags)> = Vec::new();
    let mut fresh: Vec<(Summary, Envelope)> = Vec::new();
    {
        // A block, so this connection goes back to the pool before the download below.
        let conn = pool.get()?;
        for summary in summaries {
            let envelope = mime::parse_envelope(&summary.header);
            let stored = match &envelope.message_id {
                Some(id) => mailbox::find_message(&conn, account, id)?,
                None => None,
            };
            match stored {
                Some((message, date)) => known.push((summary.uid, message, date, summary.flags)),
                None => fresh.push((summary, envelope)),
            }
        }
    }
    let bodies = fetch_bodies(store, &fresh)?;

    let mut conn = pool.get()?;
    let tx = conn.transaction()?;
    let mut linked = Vec::with_capacity(uids.len());
    // Copies of one message within this batch are stored once too.
    let mut inserted: HashMap<String, (MessageId, i64)> = HashMap::new();
    for (summary, envelope) in fresh {
        if let Some(&(message, date)) = envelope.message_id.as_ref().and_then(|id| inserted.get(id))
        {
            mailbox::link(&tx, folder, summary.uid, message, date, summary.flags)?;
            linked.push((summary.uid, message, summary.flags));
            continue;
        }
        let contents = bodies.get(&summary.uid).map_or(&[][..], Vec::as_slice);
        let message = build_message(&summary, envelope, contents);
        let id = mailbox::insert_message(&tx, account, &message)?;
        mailbox::link(&tx, folder, summary.uid, id, message.date, summary.flags)?;
        linked.push((summary.uid, id, summary.flags));
        if let Some(message_id) = message.message_id {
            inserted.insert(message_id, (id, message.date));
        }
    }
    let mut unknown: HashSet<MessageId> = linked.iter().map(|(_, message, _)| *message).collect();
    for (uid, message, date, flags) in known {
        mailbox::link(&tx, folder, uid, message, date, flags)?;
        linked.push((uid, message, flags));
        if early.0.contains(&message) {
            unknown.insert(message);
        }
    }
    let filed = intake.file(&tx, &linked, &unknown, early)?;
    tx.commit()?;
    Ok(StoredBatch { linked, filed })
}

/// A fingerprint of a STATUS answer, compared with the one stored at the last sync.
fn fingerprint(status: &FolderStatus) -> String {
    // `{:?}` prints an `Option` as `Some(5)` or `None`, which is all a comparison needs.
    format!(
        "{}:{:?}:{}:{:?}:{:?}",
        status.uid_validity, status.uid_next, status.messages, status.unseen, status.highest_modseq
    )
}

/// Whether the flags of every stored message should be compared with the server again.
fn recheck_due(checked_at: i64, condstore: bool, now: i64) -> bool {
    let interval = if condstore {
        FULL_RECHECK
    } else {
        FLAG_RECHECK
    };
    now.saturating_sub(checked_at) >= interval
}

/// Opens a folder, or `None` (after logging why) if the server refuses: the folder was
/// deleted meanwhile, or cannot be opened. The next pass drops it if it is gone.
fn open_folder<F>(
    account: AccountId,
    folder: &SyncFolder,
    open: F,
) -> Result<Option<FolderStatus>, SyncError>
where
    F: FnOnce(&str) -> Result<FolderStatus, MailError>,
{
    match open(&folder.name) {
        Ok(status) => Ok(Some(status)),
        Err(error @ MailError::FolderUnavailable { .. }) => {
            tracing::warn!(
                ?account,
                folder = folder.name,
                "cannot open folder: {error}"
            );
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// Brings the flags of the stored messages in line with the server, and removes the
/// messages it no longer has.
///
/// # Arguments
///
/// * `known` - The stored UIDs and flags
/// * `since` - The mod-sequence of the last check, to fetch only what changed since
/// * `status` - The open folder's state
/// * `unstored` - How many messages of the folder are not stored yet
///
/// # Returns
///
/// Whether anything changed.
fn update_flags(
    pool: &Pool,
    store: &mut dyn MailStore,
    folder: FolderId,
    known: &HashMap<u32, Flags>,
    since: Option<u64>,
    status: &FolderStatus,
    unstored: usize,
) -> Result<bool, SyncError> {
    let Some(&highest) = known.keys().max() else {
        return Ok(false);
    };
    let Some(since) = since else {
        let server = store.flags(highest)?;
        let mut conn = pool.get()?;
        let tx = conn.transaction()?;
        let changed = mailbox::apply_server_flags(&tx, folder, known, &server)?;
        tx.commit()?;
        return Ok(changed);
    };

    let reported = store.changed_flags(highest, since)?;
    let mut changed = {
        let mut conn = pool.get()?;
        let tx = conn.transaction()?;
        let changed = mailbox::apply_flag_changes(&tx, folder, known, &reported)?;
        tx.commit()?;
        changed
    };
    // CHANGEDSINCE does not report expunged messages. When more messages are stored than
    // the server can still hold, find out which are gone.
    let server_count = usize::try_from(status.messages).unwrap_or(usize::MAX);
    if known.len().saturating_add(unstored) > server_count {
        let present: HashSet<u32> = store.uids_after(0)?.into_iter().collect();
        let gone: Vec<u32> = known
            .keys()
            .filter(|uid| !present.contains(uid))
            .copied()
            .collect();
        if !gone.is_empty() {
            mailbox::remove_uids(&*pool.get()?, folder, &gone)?;
            changed = true;
        }
    }
    Ok(changed)
}

/// Stores a folder's new messages batch by batch, reporting each batch as it is there.
///
/// # Arguments
///
/// * `new` - The UIDs to store, in order
fn store_new(
    pool: &Pool,
    store: &mut dyn MailStore,
    intake: &Intake<'_>,
    new: &[u32],
    early: &mut EarlyMail,
    on_event: &mut dyn FnMut(SyncEvent),
) -> Result<(), SyncError> {
    let (account, folder) = (intake.account, intake.folder);
    let inbox = folder.role == Some(Role::Inbox);
    // For the log: what became of the inbox's new mail.
    let (mut news, mut already_read, mut filed) = (0_usize, 0_usize, 0_usize);
    for batch in new.chunks(BATCH) {
        let stored = store_batch(pool, store, intake, batch, early)?;
        mailbox::recount(&*pool.get()?, folder.id)?;
        on_event(SyncEvent::FolderChanged(folder.id));
        filed = filed.saturating_add(stored.filed.count);
        let (read, arrived): (Vec<_>, Vec<_>) = stored
            .linked
            .into_iter()
            .filter(|(uid, _, _)| inbox && intake.arrived(*uid))
            .partition(|(_, _, flags)| flags.contains(Flags::SEEN));
        already_read = already_read.saturating_add(read.len());
        let arrived: Vec<MessageId> = arrived
            .into_iter()
            .map(|(_, message, _)| message)
            .filter(|message| !stored.filed.quiet.contains(message))
            .collect();
        news = news.saturating_add(arrived.len());
        if !arrived.is_empty() {
            let by_rule = arrived.iter().any(|id| stored.filed.read.contains(id));
            let read_by = if by_rule { ReadBy::Rule } else { ReadBy::User };
            on_event(SyncEvent::NewMail(folder.id, arrived, read_by));
        }
    }
    if inbox && !new.is_empty() {
        if intake.settled {
            // Already read on arrival (e.g. sent from this address to itself, by some
            // servers) is not news; older mail filled in by a long backfill neither, nor
            // what a rule files without notifying.
            tracing::info!(
                ?account,
                stored = new.len(),
                news,
                already_read,
                filed,
                "new messages in the inbox"
            );
        } else {
            tracing::info!(
                ?account,
                stored = new.len(),
                "inbox filled in; a first sync is not news"
            );
        }
    }
    Ok(())
}

/// Syncs one folder.
///
/// # Returns
///
/// Whether new messages are left for a later pass.
fn sync_folder(
    pool: &Pool,
    store: &mut dyn MailStore,
    account: AccountId,
    folder: &SyncFolder,
    now: i64,
    early: &mut EarlyMail,
    on_event: &mut dyn FnMut(SyncEvent),
) -> Result<bool, SyncError> {
    // STATUS is one cheap round trip; an unchanged answer means nothing to do.
    let Some(before) = open_folder(account, folder, |name| store.status(name))? else {
        return Ok(false);
    };
    let seen = fingerprint(&before);
    let condstore = before.highest_modseq.is_some();
    if folder.server_status.as_deref() == Some(seen.as_str())
        && !recheck_due(folder.flags_checked_at, condstore, now)
    {
        return Ok(false);
    }
    let Some(status) = open_folder(account, folder, |name| store.examine(name))? else {
        return Ok(false);
    };

    let mut synced_uid = folder.synced_uid;
    let mut since = folder.highest_modseq;
    let mut checked_at = folder.flags_checked_at;
    let mut changed = false;
    let renumbered = folder.uid_validity != Some(status.uid_validity);
    if renumbered {
        // The server renumbered the folder (or this is its first sync): stored UIDs mean
        // nothing any more.
        let mut conn = pool.get()?;
        let tx = conn.transaction()?;
        mailbox::reset_folder(&tx, folder.id, status.uid_validity)?;
        tx.commit()?;
        changed = folder.uid_validity.is_some();
        synced_uid = 0;
        since = None;
        checked_at = 0;
    }

    let known = mailbox::known_flags(&*pool.get()?, folder.id)?;
    let mut new: Vec<u32> = store
        .uids_after(synced_uid)?
        .into_iter()
        .filter(|uid| !known.contains_key(uid))
        .collect();
    if status.highest_modseq.is_none() || recheck_due(checked_at, condstore, now) {
        since = None;
    }
    if since.is_none() {
        checked_at = now;
    }
    changed |= update_flags(pool, store, folder.id, &known, since, &status, new.len())?;

    // Newest first, so a long backfill shows recent mail early.
    new.sort_unstable_by(|a, b| b.cmp(a));
    let backlog = new.len() > PASS_LIMIT;
    new.truncate(PASS_LIMIT);
    let intake = Intake {
        account,
        folder,
        settled: folder.synced_uid > 0 && !renumbered,
    };
    store_new(pool, store, &intake, &new, early, on_event)?;
    if !new.is_empty() {
        // Told batch by batch already.
        changed = false;
    }

    {
        let conn = pool.get()?;
        if !backlog {
            let next = status.uid_next.map_or(0, |next| next.saturating_sub(1));
            let highest_new = new.first().copied().unwrap_or(0);
            let upto = next.max(highest_new).max(synced_uid);
            mailbox::set_synced_uid(&conn, folder.id, upto)?;
        }
        let state = FolderState {
            highest_modseq: status.highest_modseq,
            // With a backlog the folder must not be skipped next time.
            server_status: (!backlog).then_some(seen),
            flags_checked_at: checked_at,
        };
        mailbox::save_folder_state(&conn, folder.id, &state)?;
        if changed {
            mailbox::recount(&conn, folder.id)?;
        }
    }
    if changed {
        on_event(SyncEvent::FolderChanged(folder.id));
    }
    Ok(backlog)
}

/// [`sync_account`] at a given time, for tests.
fn sync_account_at<F>(
    pool: &Pool,
    store: &mut dyn MailStore,
    account: AccountId,
    now: i64,
    early: &mut EarlyMail,
    mut on_event: F,
) -> Result<bool, SyncError>
where
    F: FnMut(SyncEvent),
{
    let listed = store.folders()?;
    let folders = {
        let mut conn = pool.get()?;
        let tx = conn.transaction()?;
        let folders = store_folders(&tx, account, &listed)?;
        tx.commit()?;
        folders
    };
    let mut backlog = false;
    for folder in &folders {
        backlog |= sync_folder(pool, store, account, folder, now, early, &mut on_event)?;
        if folder.role == Some(Role::Inbox) {
            // What the last pass found early is in the inbox by now, or was not headed there.
            early.0.clear();
        }
    }
    Ok(backlog)
}

/// Runs one sync pass over every folder of an account. A folder whose STATUS has not
/// changed since its last complete sync is skipped.
///
/// # Arguments
///
/// * `pool` - Database connections; none is held during network round trips
/// * `store` - The logged-in server session
/// * `account` - The account being synced
/// * `early` - What the account's last pass left, and what this one leaves for the next
/// * `on_event` - Told about changed folders and new mail as the pass goes
///
/// # Returns
///
/// Whether new messages are left for another pass.
///
/// # Errors
///
/// Returns the first server or database failure. Work done before it stays stored.
pub fn sync_account<F>(
    pool: &Pool,
    store: &mut dyn MailStore,
    account: AccountId,
    early: &mut EarlyMail,
    on_event: F,
) -> Result<bool, SyncError>
where
    F: FnMut(SyncEvent),
{
    sync_account_at(pool, store, account, unix_now(), early, on_event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_pool;
    use crate::remote::fake::{FakeFolder, FakeMessage, FakeStore};
    use crate::rules::tests::add_rule;

    /// Subjects of the messages stored in a folder, by UID.
    fn stored_subjects(pool: &Pool, folder_name: &str) -> Vec<String> {
        let conn = pool.get().expect("connection");
        conn.prepare(
            "SELECT m.subject FROM folder_messages fm JOIN folders f ON f.id = fm.folder_id \
             JOIN messages m ON m.id = fm.message_id WHERE f.name = ?1 ORDER BY fm.uid",
        )
        .expect("query prepares")
        .query_map([folder_name], |row| row.get(0))
        .expect("query runs")
        .collect::<Result<_, _>>()
        .expect("rows read")
    }

    fn account(pool: &Pool) -> AccountId {
        let conn = pool.get().expect("connection");
        conn.execute("INSERT INTO users (username) VALUES ('joe')", [])
            .expect("user");
        conn.query_row(
            "INSERT INTO accounts (user_id, label, email, login, password_enc, imap_host, \
             imap_port, smtp_host, smtp_port) \
             VALUES (1, 'joe', 'joe@example.com', 'joe', X'', 'imap', 993, 'smtp', 465) \
             RETURNING id",
            [],
            |row| row.get(0),
        )
        .expect("account")
    }

    fn inbox(messages: Vec<FakeMessage>) -> FakeFolder {
        FakeFolder {
            messages,
            ..FakeFolder::new("INBOX", Some(Role::Inbox))
        }
    }

    fn counts(pool: &Pool, name: &str) -> (u32, u32) {
        pool.get()
            .expect("connection")
            .query_row(
                "SELECT total, unread FROM folders WHERE name = ?1",
                [name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("folder exists")
    }

    fn message_count(pool: &Pool) -> u32 {
        pool.get()
            .expect("connection")
            .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
            .expect("count")
    }

    /// The start of the test clock.
    const T0: i64 = 1_800_000_000;

    /// Syncs, given what the last pass left in `early`.
    fn sync_after(
        pool: &Pool,
        store: &mut FakeStore,
        account: AccountId,
        now: i64,
        early: &mut EarlyMail,
    ) -> (bool, Vec<SyncEvent>) {
        let mut events = Vec::new();
        let backlog = sync_account_at(pool, store, account, now, early, |event| {
            events.push(event);
        })
        .expect("sync succeeds");
        (backlog, events)
    }

    fn sync_at(
        pool: &Pool,
        store: &mut FakeStore,
        account: AccountId,
        now: i64,
    ) -> (bool, Vec<SyncEvent>) {
        let mut early = EarlyMail::default();
        sync_after(pool, store, account, now, &mut early)
    }

    /// Syncs, returning whether a backlog is left and the folders reported as changed.
    fn sync(pool: &Pool, store: &mut FakeStore, account: AccountId) -> (bool, Vec<FolderId>) {
        let (backlog, events) = sync_at(pool, store, account, T0);
        let changed = events
            .into_iter()
            .filter_map(|event| match event {
                SyncEvent::FolderChanged(folder) => Some(folder),
                SyncEvent::NewMail(..) => None,
            })
            .collect();
        (backlog, changed)
    }

    fn stored_flags(pool: &Pool, folder_name: &str) -> Vec<(u32, Flags)> {
        let conn = pool.get().expect("connection");
        conn.prepare(
            "SELECT fm.uid, fm.flags FROM folder_messages fm \
             JOIN folders f ON f.id = fm.folder_id WHERE f.name = ?1 ORDER BY fm.uid",
        )
        .expect("query prepares")
        .query_map([folder_name], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query runs")
        .collect::<Result<_, _>>()
        .expect("rows read")
    }

    #[test]
    fn first_sync_stores_folders_messages_and_counts() {
        let pool = test_pool();
        let account = account(&pool);
        let mut read = FakeMessage::text(2, "b@x", "Second", "Hello again,\n> quoted\nJoe");
        read.flags = Flags::SEEN;
        let mut store = FakeStore::new(vec![
            inbox(vec![FakeMessage::text(1, "a@x", "First", "Hi there"), read]),
            FakeFolder::new("Sent", Some(Role::Sent)),
        ]);

        let (backlog, changed) = sync(&pool, &mut store, account);

        assert!(!backlog);
        assert_eq!(changed.len(), 1);
        assert_eq!(stored_subjects(&pool, "INBOX"), ["First", "Second"]);
        assert_eq!(counts(&pool, "INBOX"), (2, 1));
        let (snippet, body): (String, String) = pool
            .get()
            .expect("connection")
            .query_row(
                "SELECT snippet, text_body FROM messages WHERE subject = 'Second'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("message stored");
        assert_eq!(snippet, "Hello again, Joe");
        assert_eq!(body, "Hello again,\n> quoted\nJoe");
    }

    #[test]
    fn later_syncs_fetch_only_changes() {
        let pool = test_pool();
        let account = account(&pool);
        let mut store = FakeStore::new(vec![inbox(vec![
            FakeMessage::text(1, "a@x", "First", "one"),
            FakeMessage::text(2, "b@x", "Second", "two"),
        ])]);
        sync(&pool, &mut store, account);
        let downloads = store.section_fetches;

        let (_, unchanged) = sync(&pool, &mut store, account);
        let messages = &mut store.folders[0].messages;
        messages.remove(0);
        messages[0].flags = Flags::SEEN;
        messages.push(FakeMessage::text(3, "c@x", "Third", "three"));
        let (_, changed) = sync(&pool, &mut store, account);

        assert_eq!(unchanged.first(), None);
        assert_eq!(store.section_fetches, downloads + 1);
        assert_ne!(changed.first(), None);
        assert_eq!(stored_subjects(&pool, "INBOX"), ["Second", "Third"]);
        assert_eq!(counts(&pool, "INBOX"), (2, 1));
        assert_eq!(message_count(&pool), 2);
    }

    #[test]
    fn a_message_in_two_folders_is_stored_and_downloaded_once() {
        let pool = test_pool();
        let account = account(&pool);
        let message = FakeMessage::text(7, "same@x", "Shared", "body");
        let mut store = FakeStore::new(vec![
            inbox(vec![message.clone()]),
            FakeFolder {
                messages: vec![FakeMessage { uid: 40, ..message }],
                ..FakeFolder::new("[Gmail]/All Mail", Some(Role::All))
            },
        ]);

        sync(&pool, &mut store, account);

        assert_eq!(message_count(&pool), 1);
        assert_eq!(store.section_fetches, 1);
        assert_eq!(stored_subjects(&pool, "[Gmail]/All Mail"), ["Shared"]);
    }

    #[test]
    fn changed_uid_validity_reloads_the_folder() {
        let pool = test_pool();
        let account = account(&pool);
        let mut store = FakeStore::new(vec![inbox(vec![FakeMessage::text(1, "a@x", "Old", "x")])]);
        sync(&pool, &mut store, account);

        store.folders[0].uid_validity = 2;
        store.folders[0].messages = vec![FakeMessage::text(1, "n@x", "New", "y")];
        sync(&pool, &mut store, account);

        assert_eq!(stored_subjects(&pool, "INBOX"), ["New"]);
        assert_eq!(message_count(&pool), 1);
    }

    #[test]
    fn folders_deleted_on_the_server_are_removed() {
        let pool = test_pool();
        let account = account(&pool);
        let mut store = FakeStore::new(vec![
            inbox(Vec::new()),
            FakeFolder {
                messages: vec![FakeMessage::text(1, "a@x", "Old", "x")],
                ..FakeFolder::new("Projects", None)
            },
        ]);
        sync(&pool, &mut store, account);

        store.folders.pop();
        sync(&pool, &mut store, account);

        let folders: u32 = pool
            .get()
            .expect("connection")
            .query_row("SELECT count(*) FROM folders", [], |row| row.get(0))
            .expect("count");
        assert_eq!(folders, 1);
        assert_eq!(message_count(&pool), 0);
    }

    #[test]
    fn large_folders_fill_in_over_several_passes_newest_first() {
        let pool = test_pool();
        let account = account(&pool);
        let total = u32::try_from(PASS_LIMIT).expect("small") + 3;
        let messages = (1..=total)
            .map(|uid| FakeMessage::text(uid, &format!("{uid}@x"), &uid.to_string(), "x"))
            .collect();
        let mut store = FakeStore::new(vec![inbox(messages)]);

        let (first_backlog, _) = sync(&pool, &mut store, account);
        let oldest_missing = !stored_subjects(&pool, "INBOX").contains(&"1".to_owned());
        let (second_backlog, _) = sync(&pool, &mut store, account);

        assert!(first_backlog);
        assert!(oldest_missing);
        assert!(!second_backlog);
        assert_eq!(counts(&pool, "INBOX").0, total);
    }

    #[test]
    fn an_unparsable_message_does_not_stop_its_batch() {
        let pool = test_pool();
        let account = account(&pool);
        let messages = (1..=5)
            .map(|uid| FakeMessage::text(uid, &format!("{uid}@x"), &uid.to_string(), "x"))
            .collect();
        let mut store = FakeStore::new(vec![inbox(messages)]);
        store.unparsable.push(3);

        sync(&pool, &mut store, account);

        assert_eq!(stored_subjects(&pool, "INBOX"), ["1", "2", "4", "5"]);
    }

    #[test]
    fn a_folder_that_cannot_be_opened_is_skipped() {
        let pool = test_pool();
        let account = account(&pool);
        let mut store = FakeStore::new(vec![
            FakeFolder::new("Locked", None),
            inbox(vec![FakeMessage::text(1, "a@x", "Kept", "x")]),
        ]);
        store.refused.push("Locked".to_owned());

        let (_, changed) = sync(&pool, &mut store, account);

        assert_eq!(stored_subjects(&pool, "INBOX"), ["Kept"]);
        assert_eq!(changed.len(), 1);
    }

    #[test]
    fn folders_whose_status_is_unchanged_are_not_opened() {
        let pool = test_pool();
        let account = account(&pool);
        let mut store = FakeStore::new(vec![
            inbox(vec![FakeMessage::text(1, "a@x", "First", "one")]),
            FakeFolder::new("Sent", Some(Role::Sent)),
        ]);
        sync(&pool, &mut store, account);
        let opened = store.examines;

        let (_, quiet) = sync_at(&pool, &mut store, account, T0 + 60);
        let after_quiet = store.examines;
        store.folders[0].deliver(FakeMessage::text(2, "b@x", "Second", "two"));
        let (_, events) = sync_at(&pool, &mut store, account, T0 + 120);

        assert_eq!(quiet.first(), None);
        assert_eq!(after_quiet, opened);
        assert_eq!(store.examines, opened + 1);
        assert_ne!(events.first(), None);
        assert_eq!(stored_subjects(&pool, "INBOX"), ["First", "Second"]);
    }

    #[test]
    fn condstore_fetches_only_changed_flags_and_still_notices_expunges() {
        let pool = test_pool();
        let account = account(&pool);
        let mut store = FakeStore::new(vec![inbox(Vec::new())]);
        store.condstore = true;
        for uid in 1..=3 {
            store.folders[0].deliver(FakeMessage::text(uid, &format!("{uid}@x"), "M", "x"));
        }
        sync(&pool, &mut store, account);
        let full_fetches = store.flag_fetches;

        store.folders[0].set_flags(1, Flags::SEEN | Flags::FLAGGED);
        store.folders[0].expunge(2);
        sync_at(&pool, &mut store, account, T0 + 60);

        assert_eq!(store.flag_fetches, full_fetches);
        assert_eq!(
            stored_flags(&pool, "INBOX"),
            [(1, Flags::SEEN | Flags::FLAGGED), (3, Flags::default())]
        );
        assert_eq!(counts(&pool, "INBOX"), (2, 1));
    }

    #[test]
    fn without_condstore_a_starred_message_shows_at_the_next_recheck() {
        let pool = test_pool();
        let account = account(&pool);
        let mut store = FakeStore::new(vec![inbox(vec![FakeMessage::text(1, "a@x", "A", "x")])]);
        sync(&pool, &mut store, account);
        // Starring changes neither the counts nor the next UID, so STATUS looks the same.
        store.folders[0].messages[0].flags = Flags::FLAGGED;

        sync_at(&pool, &mut store, account, T0 + 60);
        let before_recheck = stored_flags(&pool, "INBOX");
        sync_at(&pool, &mut store, account, T0 + FLAG_RECHECK);

        assert_eq!(before_recheck, [(1, Flags::default())]);
        assert_eq!(stored_flags(&pool, "INBOX"), [(1, Flags::FLAGGED)]);
    }

    #[test]
    fn only_unread_inbox_arrivals_after_the_first_sync_are_new_mail() {
        let pool = test_pool();
        let account = account(&pool);
        let mut store = FakeStore::new(vec![
            inbox(vec![FakeMessage::text(1, "a@x", "Old", "x")]),
            FakeFolder::new("Sent", Some(Role::Sent)),
        ]);
        let (_, first) = sync_at(&pool, &mut store, account, T0);
        store.folders[0].deliver(FakeMessage::text(2, "b@x", "New", "x"));
        let mut read = FakeMessage::text(3, "c@x", "Read elsewhere", "x");
        read.flags = Flags::SEEN;
        store.folders[0].deliver(read);
        store.folders[1].deliver(FakeMessage::text(1, "d@x", "Sent by me", "x"));

        let (_, second) = sync_at(&pool, &mut store, account, T0 + 60);

        assert_eq!(announced(&first).first(), None);
        assert_eq!(announced(&second), [1]);
    }

    /// How many messages each announcement of new mail named.
    fn announced(events: &[SyncEvent]) -> Vec<usize> {
        events
            .iter()
            .filter_map(|event| match event {
                SyncEvent::NewMail(_, messages, _) => Some(messages.len()),
                SyncEvent::FolderChanged(_) => None,
            })
            .collect()
    }

    /// Adds a rule that files mail whose subject contains `text`.
    fn file_subjects(pool: &Pool, account: AccountId, text: &str, folder: &str, notify: bool) {
        let form = serde_json::json!({
            "conditions": [{ "field": "subject", "how": "contains", "text": text }],
            "notify": notify
        });
        add_rule(&pool.get().expect("connection"), account, folder, &form);
    }

    fn queued_jobs(pool: &Pool) -> Vec<String> {
        pool.get()
            .expect("connection")
            .prepare("SELECT payload FROM jobs ORDER BY id")
            .expect("query prepares")
            .query_map([], |row| row.get(0))
            .expect("query runs")
            .collect::<Result<_, _>>()
            .expect("rows read")
    }

    #[test]
    fn rules_file_new_mail_before_it_is_announced_and_leave_the_rest() {
        let pool = test_pool();
        let account = account(&pool);
        let mut store = FakeStore::new(vec![
            inbox(vec![FakeMessage::text(1, "a@x", "Old news", "x")]),
            FakeFolder::new("News", None),
        ]);
        sync(&pool, &mut store, account);
        file_subjects(&pool, account, "news", "News", false);
        file_subjects(&pool, account, "alert", "News", true);
        let mut read = FakeMessage::text(4, "d@x", "News read elsewhere", "x");
        read.flags = Flags::SEEN;
        for message in [
            FakeMessage::text(2, "b@x", "Fresh news", "x"),
            FakeMessage::text(3, "c@x", "Lunch?", "x"),
            read,
            FakeMessage::text(5, "e@x", "Alert", "x"),
            // A second copy of the same message goes the same way.
            FakeMessage::text(6, "b@x", "Fresh news", "x"),
        ] {
            store.folders[0].deliver(message);
        }

        let (_, events) = sync_at(&pool, &mut store, account, T0 + 60);

        assert_eq!(stored_subjects(&pool, "INBOX"), ["Old news", "Lunch?"]);
        assert_eq!(counts(&pool, "INBOX"), (2, 2));
        assert_eq!(announced(&events), [2], "the lunch and the alert");
        let jobs = queued_jobs(&pool);
        assert_eq!(jobs.len(), 2, "{jobs:?}");
    }

    #[test]
    fn rules_leave_the_first_sync_and_renumbered_folders_alone() {
        let pool = test_pool();
        let account = account(&pool);
        let mut store = FakeStore::new(vec![FakeFolder::new("News", None)]);
        sync(&pool, &mut store, account);
        file_subjects(&pool, account, "news", "News", false);
        store
            .folders
            .push(inbox(vec![FakeMessage::text(1, "a@x", "Old news", "x")]));

        sync_at(&pool, &mut store, account, T0 + 60);
        let first = stored_subjects(&pool, "INBOX");
        store.folders[1].uid_validity = 2;
        store.folders[1].messages = vec![FakeMessage::text(9, "b@x", "Other news", "y")];
        sync_at(&pool, &mut store, account, T0 + 120);

        assert_eq!(first, ["Old news"]);
        assert_eq!(stored_subjects(&pool, "INBOX"), ["Other news"]);
        assert_eq!(queued_jobs(&pool).first(), None);
    }

    #[test]
    fn mail_the_user_moves_back_to_the_inbox_stays_there() {
        let pool = test_pool();
        let account = account(&pool);
        let mut store = FakeStore::new(vec![
            inbox(vec![FakeMessage::text(1, "a@x", "Hello", "x")]),
            FakeFolder {
                messages: vec![FakeMessage::text(1, "b@x", "Good news", "x")],
                ..FakeFolder::new("News", None)
            },
        ]);
        sync(&pool, &mut store, account);
        file_subjects(&pool, account, "news", "News", false);

        // Moved in another app: gone from News, and new in the inbox.
        store.folders[1].expunge(1);
        store.folders[0].deliver(FakeMessage::text(2, "b@x", "Good news", "x"));
        sync_at(&pool, &mut store, account, T0 + 60);

        assert_eq!(stored_subjects(&pool, "INBOX"), ["Hello", "Good news"]);
        assert_eq!(queued_jobs(&pool).first(), None);
    }

    #[test]
    fn mail_seen_in_all_mail_before_the_inbox_is_filed_all_the_same() {
        let pool = test_pool();
        let account = account(&pool);
        let mut store = FakeStore::new(vec![
            inbox(vec![FakeMessage::text(1, "a@x", "Hello", "x")]),
            FakeFolder {
                messages: vec![FakeMessage::text(1, "a@x", "Hello", "x")],
                ..FakeFolder::new("[Gmail]/All Mail", Some(Role::All))
            },
            FakeFolder::new("News", None),
        ]);
        let mut early = EarlyMail::default();
        sync_after(&pool, &mut store, account, T0, &mut early);
        let after_first_sync = early.0.len();
        file_subjects(&pool, account, "news", "News", false);

        // It arrives between the pass's look at the inbox and its look at All Mail.
        store.folders[1].deliver(FakeMessage::text(2, "b@x", "Good news", "x"));
        sync_after(&pool, &mut store, account, T0 + 60, &mut early);
        store.folders[0].deliver(FakeMessage::text(2, "b@x", "Good news", "x"));
        let (_, events) = sync_after(&pool, &mut store, account, T0 + 120, &mut early);

        assert_eq!(after_first_sync, 0, "a first sync is not news");
        assert_eq!(stored_subjects(&pool, "INBOX"), ["Hello"]);
        assert_eq!(announced(&events).first(), None);
        assert_eq!(queued_jobs(&pool).len(), 1);
        assert_eq!(early.0.len(), 0, "forgotten once the inbox was synced");
    }

    #[test]
    fn plan_orders_special_folders_first_then_the_tree() {
        let folder = |name: &str, role| RemoteFolder {
            name: name.to_owned(),
            delimiter: Some(".".to_owned()),
            role,
            ..RemoteFolder::default()
        };
        let remote = [
            folder("INBOX.Zeta", None),
            folder("INBOX.Trash", Some(Role::Trash)),
            folder("INBOX", Some(Role::Inbox)),
            folder("INBOX.Alpha.Child", None),
            folder("INBOX.Alpha", None),
            folder("INBOX.Sent", Some(Role::Sent)),
            folder("INBOX.Sent.2025.May", None),
            folder("INBOX.Sent.2025", None),
            folder("Entw&APw-rfe", None),
        ];

        let plans = plan_folders(&remote);

        let shown: Vec<(&str, u32, u32)> = plans
            .iter()
            .map(|plan| (plan.display_name.as_str(), plan.depth, plan.position))
            .collect();
        assert_eq!(
            shown,
            vec![
                ("Inbox", 0, 0),
                ("Sent", 0, 1),
                ("2025", 1, 2),
                ("May", 2, 3),
                ("Trash", 0, 4),
                ("Alpha", 0, 5),
                ("Child", 1, 6),
                ("Entwürfe", 0, 7),
                ("Zeta", 0, 8),
            ]
        );
    }

    #[test]
    fn a_folder_says_what_it_is_in_when_the_sidebar_does_not_show_it() {
        let within = |delimiter: &str, names: &[&str]| -> Vec<Option<String>> {
            let remote: Vec<RemoteFolder> = names
                .iter()
                .map(|name| RemoteFolder {
                    name: (*name).to_owned(),
                    delimiter: Some(delimiter.to_owned()),
                    role: (*name == "INBOX").then_some(Role::Inbox),
                    ..RemoteFolder::default()
                })
                .collect();
            let mut plans = plan_folders(&remote);
            // In the order given, not the sidebar's.
            plans.sort_by_key(|plan| names.iter().position(|name| *name == plan.name));
            plans.into_iter().map(|plan| plan.within).collect()
        };
        let text = |name: &str| Some(name.to_owned());

        // "Old" is not listed, and the inbox is never shown as a parent.
        assert_eq!(
            within(
                "/",
                &["INBOX", "Old/Work", "Old/Work/A", "INBOX/Lists", "Home"]
            ),
            [None, text("Old"), None, text("Inbox"), None]
        );
        // Here the inbox is where the top level is.
        assert_eq!(
            within(".", &["INBOX", "INBOX.Work", "INBOX.Old.Work"]),
            [None, None, text("Old")]
        );
    }
}
