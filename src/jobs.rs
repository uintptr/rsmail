//! The durable job queue and the per-account worker threads that run it.
//!
//! Request handlers never touch the network. They insert a job row and wake the account's
//! worker. The worker takes the account's jobs one at a time, oldest first, deleting each
//! row as it takes it. Jobs survive a restart because they are rows in SQLite.

use std::collections::HashMap;
use std::fmt::Display;
use std::mem;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use anyhow::Context;

use crate::accounts::{self, AccountError, Credentials};
use crate::cache;
use crate::compose::{self, Built, Outgoing, OutgoingFile};
use crate::db::{AccountId, DraftId, FolderId, MessageId, UserId};
use crate::drafts::{self, Copied, Pending};
use crate::events::Event;
use crate::extract::{self, ToRead};
use crate::folders::{self, Emptying, Refusal, Spot, Target};
use crate::mail::MailError;
use crate::mailbox::{self, MessageFlag, Place, Subscription};
use crate::mime;
use crate::notify::Notice;
use crate::pushes::{self, ReadBy};
use crate::remote::{Change, Flags, MailStore, Section, Summary};
use crate::rules;
use crate::services::Services;
use crate::sync::{self, EarlyMail, SyncError, SyncEvent};
use crate::traced::Purpose;
use crate::unsubscribe::{self, Method, UnsubscribeMail};

/// How long a worker keeps its IMAP session after the last sync. A watcher's ping or a
/// refresh within this time reuses it instead of logging in again.
const SESSION_IDLE: Duration = Duration::from_mins(5);
/// Seconds after a failed SMTP check until the next one.
const SMTP_RECHECK: i64 = 120;
/// The folder watched for new mail. IMAP reserves the name (in any case) for the inbox.
const INBOX: &str = "INBOX";
/// Largest part (as sent, encoded) downloaded for the reader. It is held in memory while
/// it is decoded.
const MAX_PART_BYTES: u64 = 100 * 1024 * 1024;
/// Gmail's IMAP server. Gmail files mail sent through its SMTP server in Sent by itself.
const GMAIL_IMAP: [&str; 2] = ["imap.gmail.com", "imap.googlemail.com"];
/// Most messages in one `SetFlags` job.
const FLAG_BATCH: usize = 500;
/// Messages per job when a folder is emptied, or when mail rules file mail: as with
/// `FLAG_BATCH`, one job's UID list stays a short IMAP command.
const MOVE_BATCH: usize = 500;
/// How often a change to a folder is tried when the server is lost on the way each time, but
/// answers in between.
const CHANGE_TRIES: u32 = 5;
/// The `run_at` of a job that waits for the next sync, which runs it first; see [`Unfinished`].
/// No clock gets there.
const WITH_SYNC: i64 = i64::MAX;

/// A message's structure, and sections of it as fetched (`None` where the server sent
/// nothing).
type Fetched = (Summary, Vec<(Section, Option<Vec<u8>>)>);

/// Work for an account's worker. Stored as JSON, tagged by `kind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Job {
    /// Log in to IMAP and SMTP and record the result on the account.
    CheckConnection,
    /// Run a sync pass over the account's folders.
    Sync,
    /// Copy a flag change, already made locally, to the server.
    SetFlag {
        /// The message.
        message: MessageId,
        /// The flag.
        flag: MessageFlag,
        /// Set (`true`) or cleared.
        on: bool,
    },
    /// Copy a flag change on many messages, already made locally, to the server: one write
    /// per folder that holds them, rather than one per message.
    SetFlags {
        /// The messages, at most `FLAG_BATCH` of them.
        messages: Vec<MessageId>,
        /// The flag.
        flag: MessageFlag,
        /// Set (`true`) or cleared.
        on: bool,
    },
    /// Move a message, already taken out of `folder` locally, to the folder `to`.
    Move {
        /// The message.
        message: MessageId,
        /// The folder it is in on the server.
        folder: FolderId,
        /// Its UID there.
        uid: u32,
        /// Where it goes.
        to: FolderId,
        /// Mark it read on the way (an unread message put in Trash), so Trash does not
        /// count it as new. `#[serde(default)]` reads a job queued before this field
        /// existed as `false`, and `skip_serializing_if` leaves the field out when it is
        /// `false`, so such a job is written exactly as before (which keeps the check for
        /// a job already queued working across versions).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        mark_read: bool,
    },
    /// Delete a message for good, already taken out of `folder` locally.
    Delete {
        /// The message.
        message: MessageId,
        /// The folder it is in on the server.
        folder: FolderId,
        /// Its UID there.
        uid: u32,
    },
    /// Delete for good a batch of the messages of a folder that was emptied (Trash or
    /// Junk), already taken out of it locally.
    Empty {
        /// The folder.
        folder: FolderId,
        /// The messages, each with its UID in the folder; at most `MOVE_BATCH` of them.
        messages: Vec<(MessageId, u32)>,
    },
    /// Move messages that a mail rule matched, already taken out of `folder` locally, to
    /// the folder `to`.
    File {
        /// The folder they are in on the server: the inbox.
        folder: FolderId,
        /// The messages, each with its UID there; at most `MOVE_BATCH` of them.
        messages: Vec<(MessageId, u32)>,
        /// Where they go.
        to: FolderId,
        /// Mark them read on the way.
        mark_read: bool,
        /// They are new, and the user was not notified because the rule files them. If they
        /// cannot be moved they stay in the inbox, and the user is notified then.
        quiet: bool,
    },
    /// Forget a moved message if no folder picked it up (the sync after a move links it
    /// to its new folder; a message without a Message-ID cannot be matched and was
    /// downloaded again).
    Purge {
        /// The message.
        message: MessageId,
    },
    /// The same for messages that moved together.
    PurgeAll {
        /// The messages.
        messages: Vec<MessageId>,
    },
    /// Download parts of a message into the cache: a file the user opened, or the images
    /// its HTML shows. A `parts_ready` event reports the outcome.
    FetchParts {
        /// The message.
        message: MessageId,
        /// The parts' IMAP sections, sorted, so the same request queues once.
        sections: Vec<String>,
    },
    /// Download a message's whole header block, which the user asked to see. A
    /// `headers_ready` event reports the outcome.
    FetchHeaders {
        /// The message.
        message: MessageId,
    },
    /// Read a message again from the server: one stored before Content-IDs were kept,
    /// whose images could not be shown. A `message_changed` event follows.
    Refresh {
        /// The message.
        message: MessageId,
    },
    /// Send a draft whose undo window has passed. A `send_result` event reports how it
    /// went.
    Send {
        /// The draft.
        draft: DraftId,
    },
    /// Copy a draft's latest version to the Drafts folder, replacing its last copy.
    SaveDraft {
        /// The draft.
        draft: DraftId,
    },
    /// Delete the copy of a discarded draft from the Drafts folder.
    DeleteDraftCopy {
        /// The copy's Message-ID, without angle brackets.
        message_id: String,
    },
    /// Read the text of a batch of attachments for search (extract.rs), then queue the
    /// next batch.
    ReadAttachments,
    /// Ask the sender of a list's message to stop sending the account mail, as the
    /// message offers: a one-click request or a mail. An `unsubscribe_result` event
    /// reports how it went.
    Unsubscribe {
        /// The message.
        message: MessageId,
    },
    /// Create a folder. A `folder_result` event reports how it went, as for the next two.
    CreateFolder {
        /// The folder to put it in; `None` for the top level.
        parent: Option<FolderId>,
        /// What the user called it.
        name: String,
        /// What the tab that asked calls this request; the event says it again.
        request: String,
    },
    /// Rename a folder, move it into another, or both.
    RenameFolder(Rename),
    /// Move a folder's messages to Trash, then delete it. On Gmail the messages stay in All
    /// Mail.
    DeleteFolder(Deletion),
}

/// A folder's new name or place; see [`Job::RenameFolder`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rename {
    /// The folder.
    pub folder: FolderId,
    /// Where it goes.
    pub spot: Spot<FolderId>,
    /// What the user called it.
    pub name: String,
    /// What the tab that asked calls this request; the event says it again.
    pub request: String,
    /// Its new name on the server, once that is known and nothing there is called that. A job
    /// that was interrupted then knows a folder of that name for its own doing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Target>,
}

/// A folder to delete; see [`Job::DeleteFolder`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deletion {
    /// The folder.
    pub folder: FolderId,
    /// As in [`Rename`].
    pub request: String,
    /// Where its messages go, once that is known: from then on some may be there. A job that
    /// was interrupted then finds them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emptying: Option<Emptying>,
}

impl Job {
    /// Whether the job has to be done to the end, also when rsmail stops in the middle.
    ///
    /// Most such jobs finish a change made here first, taking mail out of a folder that
    /// still has it on the server. Were the job lost, the message would stay missing here:
    /// a sync only looks for messages newer than those it knows. A folder renamed on the
    /// server but not here would look like a new one, and its rules would lose it; one
    /// half deleted would stay, with part of its mail in Trash.
    fn must_finish(&self) -> bool {
        matches!(
            self,
            Self::Move { .. }
                | Self::Delete { .. }
                | Self::Empty { .. }
                | Self::File { .. }
                | Self::RenameFolder(_)
                | Self::DeleteFolder(_)
        )
    }
}

/// A change to a folder that lost the server on the way: it may be made, or half made. Its job
/// stays queued, and the next sync runs it first (a sync alone would take a folder renamed
/// on the server for a new one).
#[derive(Debug, Error)]
#[error("{0:#}. rsmail will finish this once the mail server answers again.")]
struct Unfinished(anyhow::Error);

fn is_unfinished(outcome: &anyhow::Result<()>) -> bool {
    outcome.as_ref().is_err_and(anyhow::Error::is::<Unfinished>)
}

/// What kept a change from being finished, where nobody waits for that change.
fn cause(error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<Unfinished>() {
        Ok(Unfinished(cause)) => cause,
        Err(error) => error,
    }
}

/// Queues `job` for `account`, unless the same job is already waiting. Call
/// [`Workers::wake`] once the transaction has committed.
///
/// # Errors
///
/// Returns an error if the job cannot be serialized or inserted.
pub fn enqueue(conn: &Connection, account: AccountId, job: &Job) -> anyhow::Result<()> {
    enqueue_at(conn, account, job, 0)
}

/// Like [`enqueue`], for a job that may not run before `run_at` (Unix seconds).
///
/// # Errors
///
/// Returns an error if the job cannot be serialized or inserted.
pub fn enqueue_at(
    conn: &Connection,
    account: AccountId,
    job: &Job,
    run_at: i64,
) -> anyhow::Result<()> {
    let payload = serde_json::to_string(job)?;
    conn.prepare_cached(
        "INSERT INTO jobs (account_id, payload, run_at) SELECT ?1, ?2, ?3 \
         WHERE NOT EXISTS (SELECT 1 FROM jobs WHERE account_id = ?1 AND payload = ?2)",
    )?
    .execute(params![account, payload, run_at])?;
    Ok(())
}

/// Whether the same job as `job` is waiting.
fn is_waiting(conn: &Connection, account: AccountId, job: &Job) -> anyhow::Result<bool> {
    let payload = serde_json::to_string(job)?;
    let waiting = conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM jobs WHERE account_id = ?1 AND payload = ?2)",
        )?
        .query_row(params![account, payload], |row| row.get(0))?;
    Ok(waiting)
}

/// Queues a sync, which links `messages` in the folder they moved to, and the purge of those it
/// does not find.
fn enqueue_relinking(
    conn: &Connection,
    account: AccountId,
    messages: &[MessageId],
) -> anyhow::Result<()> {
    enqueue(conn, account, &Job::Sync)?;
    for batch in messages.chunks(MOVE_BATCH) {
        let messages = batch.to_vec();
        enqueue(conn, account, &Job::PurgeAll { messages })?;
    }
    Ok(())
}

/// Drops a job that is still waiting.
///
/// # Returns
///
/// Whether it was waiting (a job the worker took already runs, or ran).
///
/// # Errors
///
/// Returns an error if the job cannot be serialized or the queue written.
pub fn cancel(conn: &Connection, account: AccountId, job: &Job) -> anyhow::Result<bool> {
    let payload = serde_json::to_string(job)?;
    let deleted = conn
        .prepare_cached("DELETE FROM jobs WHERE account_id = ?1 AND payload = ?2")?
        .execute(params![account, payload])?;
    Ok(deleted > 0)
}

/// Queues a connection check that runs at once, also if one is waiting for later (see
/// [`SMTP_RECHECK`]), which [`enqueue`] alone would leave at its later time.
///
/// # Errors
///
/// Returns an error if the queue cannot be written.
pub fn enqueue_check(conn: &Connection, account: AccountId) -> anyhow::Result<()> {
    cancel(conn, account, &Job::CheckConnection)?;
    enqueue(conn, account, &Job::CheckConnection)
}

/// Queues copying a flag change to the server. A waiting job for the opposite change is
/// dropped first: only the latest choice matters, and the deduplication of [`enqueue`]
/// would otherwise keep an older job that undoes it.
///
/// # Errors
///
/// Returns an error if the jobs cannot be serialized or written.
pub fn enqueue_flag(
    conn: &Connection,
    account: AccountId,
    message: MessageId,
    flag: MessageFlag,
    on: bool,
) -> anyhow::Result<()> {
    let opposite = serde_json::to_string(&Job::SetFlag {
        message,
        flag,
        on: !on,
    })?;
    conn.prepare_cached("DELETE FROM jobs WHERE account_id = ?1 AND payload = ?2")?
        .execute(params![account, opposite])?;
    enqueue(conn, account, &Job::SetFlag { message, flag, on })
}

/// Queues a flag change on many messages, already made locally, in jobs of at most
/// `FLAG_BATCH` messages each, so one job's UID list stays a short IMAP command.
///
/// # Errors
///
/// Returns the database error.
pub fn enqueue_flags(
    conn: &Connection,
    account: AccountId,
    messages: &[MessageId],
    flag: MessageFlag,
    on: bool,
) -> anyhow::Result<()> {
    for batch in messages.chunks(FLAG_BATCH) {
        enqueue(
            conn,
            account,
            &Job::SetFlags {
                messages: batch.to_vec(),
                flag,
                on,
            },
        )?;
    }
    Ok(())
}

/// Queues the deletion for good of the messages an emptied folder held, already taken out
/// of it locally, in jobs of at most `MOVE_BATCH` messages each.
///
/// # Errors
///
/// Returns the database error.
pub fn enqueue_empty(
    conn: &Connection,
    account: AccountId,
    folder: FolderId,
    messages: &[(MessageId, u32)],
) -> anyhow::Result<()> {
    for batch in messages.chunks(MOVE_BATCH) {
        enqueue(
            conn,
            account,
            &Job::Empty {
                folder,
                messages: batch.to_vec(),
            },
        )?;
    }
    Ok(())
}

/// How a mail rule files messages; see [`Job::File`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Filing {
    /// The folder they go to.
    pub to: FolderId,
    /// Mark them read on the way.
    pub mark_read: bool,
    /// The user was not notified of them, and is if they cannot be moved.
    pub quiet: bool,
}

/// Queues the move of messages a mail rule matched, already taken out of `folder` locally,
/// in jobs of at most `MOVE_BATCH` messages each.
///
/// # Errors
///
/// Returns the database error.
pub fn enqueue_filing(
    conn: &Connection,
    account: AccountId,
    folder: FolderId,
    filing: Filing,
    messages: &[(MessageId, u32)],
) -> anyhow::Result<()> {
    let Filing {
        to,
        mark_read,
        quiet,
    } = filing;
    for batch in messages.chunks(MOVE_BATCH) {
        enqueue(
            conn,
            account,
            &Job::File {
                folder,
                messages: batch.to_vec(),
                to,
                mark_read,
                quiet,
            },
        )?;
    }
    Ok(())
}

/// A job taken off the queue.
struct Taken {
    /// Its row. A job that must be finished keeps it while it runs.
    row: i64,
    /// The job as stored, for the log.
    payload: String,
    /// The job, unless it cannot be read.
    job: serde_json::Result<Job>,
}

/// Takes the account's oldest job that may run at `now` off the queue. The job is deleted
/// as it is taken, so a job queued while it runs (a refresh during a sync) is a new row and
/// runs afterwards.
///
/// One that must be finished stays until it is done: if rsmail stops in the middle, the next
/// start runs it again. It keeps its place, before the jobs queued after it: a sync that ran
/// first would take a folder renamed on the server for a new one.
fn take_job(conn: &Connection, account: AccountId, now: i64) -> rusqlite::Result<Option<Taken>> {
    loop {
        let oldest = conn
            .prepare_cached(
                "SELECT id, payload FROM jobs WHERE account_id = ?1 AND run_at <= ?2 \
                 ORDER BY id LIMIT 1",
            )?
            .query_row(params![account, now], |row| {
                Ok((row.get(0)?, row.get::<_, String>(1)?))
            })
            .optional()?;
        let Some((row, payload)) = oldest else {
            return Ok(None);
        };
        let job = serde_json::from_str::<Job>(&payload);
        let taken = job.as_ref().is_ok_and(Job::must_finish)
            || conn
                .prepare_cached("DELETE FROM jobs WHERE id = ?1 AND payload = ?2")?
                .execute(params![row, payload])?
                > 0;
        // Otherwise it was cancelled since it was read (an undone send): look again.
        if taken {
            return Ok(Some(Taken { row, payload, job }));
        }
    }
}

/// Whether `folder` is waiting to be deleted, or being deleted right now.
///
/// # Errors
///
/// Returns the database error.
pub fn is_deleting(conn: &Connection, folder: FolderId) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM jobs WHERE payload ->> 'kind' = 'delete_folder' \
         AND payload ->> 'folder' = ?1)",
    )?
    .query_row([folder], |row| row.get(0))
}

/// How long until the account's next waiting job may run; `None` without one.
fn next_due(conn: &Connection, account: AccountId, now: i64) -> rusqlite::Result<Option<Duration>> {
    let run_at: Option<i64> = conn
        .prepare_cached("SELECT min(run_at) FROM jobs WHERE account_id = ?1 AND run_at < ?2")?
        .query_row(params![account, WITH_SYNC], |row| row.get(0))?;
    Ok(run_at.map(|run_at| {
        let left = run_at.saturating_sub(now);
        Duration::from_secs(u64::try_from(left).unwrap_or(0))
    }))
}

/// Saves the result of a login and tells the owner's open tabs.
fn record_status(
    services: &Services,
    account: AccountId,
    error: Option<&str>,
) -> anyhow::Result<()> {
    let conn = services.pool.get()?;
    if let Some((user, status)) = accounts::record_check(&conn, account, error)? {
        services.events.publish(
            user,
            &Event::AccountStatus {
                account_id: account,
                status: &status,
            },
        );
    }
    Ok(())
}

/// Loads an account's login details. A password that no longer decrypts is recorded as
/// the account's status.
///
/// # Returns
///
/// `None` if the account is gone or its password is unreadable.
fn load_credentials(
    services: &Services,
    account: AccountId,
) -> anyhow::Result<Option<Credentials>> {
    // A temporary in a `let` is dropped at the end of the statement, so the pooled
    // connection goes back to the pool here. In a `match` scrutinee it would live until
    // the end of the match.
    let credentials = accounts::credentials(&*services.pool.get()?, &services.cipher, account);
    match credentials {
        Ok(credentials) => Ok(Some(credentials)),
        Err(AccountError::NotFound) => Ok(None),
        Err(AccountError::Crypto(error)) => {
            tracing::warn!(?account, "cannot use the account's password: {error}");
            record_status(services, account, Some(&error.to_string()))?;
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// Logs in with the account's stored credentials, saves the result and tells the owner's
/// open tabs. No pooled connection is held during the network round trips.
///
/// An SMTP failure that may pass is checked again after [`SMTP_RECHECK`]: unlike IMAP, which
/// is in use all the time, nothing else would notice that SMTP works again, and the account
/// would go on showing the failure.
///
/// # Returns
///
/// Whether the IMAP server was the reason the check failed.
fn check_connection(services: &Services, account: AccountId) -> anyhow::Result<bool> {
    let Some(credentials) = load_credentials(services, account)? else {
        return Ok(false);
    };
    let error = services.connector.check(&credentials).err();
    let message = error.as_ref().map(ToString::to_string);
    if let Some(message) = &message {
        tracing::warn!(?account, "connection check failed: {message}");
    } else {
        tracing::info!(?account, "connection check passed: IMAP and SMTP work");
    }
    record_status(services, account, message.as_deref())?;
    if error.as_ref().is_some_and(MailError::smtp_may_recover) {
        let conn = services.pool.get()?;
        // The account may have been deleted meanwhile.
        if accounts::owner(&conn, account)?.is_some() {
            let later = sync::unix_now().saturating_add(SMTP_RECHECK);
            enqueue_at(&conn, account, &Job::CheckConnection, later)?;
        }
    }
    Ok(error.is_some_and(|error| !error.is_smtp()))
}

/// The message a draft makes, with `files` attached.
fn outgoing<'a>(pending: &'a Pending, files: &'a [OutgoingFile]) -> anyhow::Result<Outgoing<'a>> {
    Ok(Outgoing {
        from: compose::sender(pending.sender_name.as_deref(), &pending.sender_email)?,
        to: &pending.to,
        cc: &pending.cc,
        bcc: &pending.bcc,
        subject: &pending.subject,
        body: &pending.body,
        in_reply_to: pending.in_reply_to.as_deref(),
        references: pending.refs.as_deref(),
        files,
    })
}

/// Failures in a row of something that is tried again and again, so the log can say when
/// it works again, and after how long.
#[derive(Debug, Default)]
struct Outage {
    failures: u32,
    /// The first failure.
    since: Option<Instant>,
}

impl Outage {
    fn failed(&mut self) {
        self.failures = self.failures.saturating_add(1);
        self.since.get_or_insert_with(Instant::now);
    }

    /// Ends the outage and logs that `what` works again; does nothing without one.
    fn end(&mut self, account: AccountId, what: &str) {
        if let Some(since) = self.since.take() {
            let minutes = since.elapsed().as_secs_f64() / 60.0;
            tracing::info!(
                ?account,
                failures = self.failures,
                "{what} works again after {minutes:.1} min"
            );
            self.failures = 0;
        }
    }
}

/// One account's worker: runs its jobs one after another, keeping the IMAP session open
/// between syncs so a burst of syncs logs in once.
struct Worker<'a> {
    services: &'a Services,
    account: AccountId,
    /// The session of the last sync, closed once it has been unused for [`SESSION_IDLE`].
    session: Option<Box<dyn MailStore>>,
    /// Whether the account shows that its IMAP server could not be used. The next login
    /// that works then checks the connection again, so the account does not go on
    /// showing a failure that has passed.
    imap_failed: bool,
    /// The syncs that failed since the last one that worked.
    sync_outage: Outage,
    /// Whether the user's status bar shows that attachments are being read, so it is told
    /// when reading stops.
    reading_shown: bool,
    /// What the last sync pass leaves for the next one.
    early: EarlyMail,
}

impl<'a> Worker<'a> {
    fn new(services: &'a Services, account: AccountId) -> Self {
        Self {
            services,
            account,
            session: None,
            imap_failed: false,
            sync_outage: Outage::default(),
            reading_shown: false,
            early: EarlyMail::default(),
        }
    }

    fn close_session(&mut self) {
        if let Some(mut session) = self.session.take()
            && let Err(error) = session.logout()
        {
            tracing::debug!(account = ?self.account, "logout failed: {error}");
        }
    }

    fn log_replaced(&self, error: &impl Display) {
        tracing::info!(
            account = ?self.account,
            "the kept IMAP session failed, trying again on a new one: {error}"
        );
    }

    fn open_session(&mut self, credentials: &Credentials) -> anyhow::Result<Box<dyn MailStore>> {
        let connector = &self.services.connector;
        match connector.open_store(credentials, Purpose::Work) {
            Ok(store) => {
                if self.imap_failed {
                    // A full check, not just "connected": this login says nothing about SMTP.
                    enqueue_check(&*self.services.pool.get()?, self.account)?;
                    self.imap_failed = false;
                }
                Ok(store)
            }
            Err(error) => {
                // A refused login also shows on the account, like a failed connection check.
                self.imap_failed = true;
                record_status(self.services, self.account, Some(&error.to_string()))?;
                Err(error.into())
            }
        }
    }

    /// Tells the owner's tabs that a folder's messages or counts changed.
    fn publish_change(&self, owner: UserId, folder: FolderId) {
        self.services.events.publish(
            owner,
            &Event::MailboxChanged {
                account_id: self.account,
                folder_id: folder,
            },
        );
    }

    /// Remembers the push about new messages of the inbox, to remove it once they are read.
    ///
    /// # Returns
    ///
    /// Its ID; `None` when it stays on the phone.
    fn remember_push(
        &self,
        inbox: FolderId,
        messages: &[MessageId],
        read_by: ReadBy,
    ) -> anyhow::Result<Option<String>> {
        if read_by == ReadBy::Rule {
            return Ok(None);
        }
        let mut conn = self.services.pool.get()?;
        let tx = conn.transaction()?;
        let push = pushes::remember(&tx, self.account, inbox, messages, sync::unix_now())?;
        tx.commit()?;
        Ok(push)
    }

    /// Looks up new messages and tells the owner's tabs and phone about them.
    fn announce(
        &self,
        owner: UserId,
        folder: FolderId,
        messages: &[MessageId],
        read_by: ReadBy,
    ) -> anyhow::Result<()> {
        let (arrivals, label) = {
            let conn = self.services.pool.get()?;
            let arrivals = mailbox::arrivals(&conn, messages)?;
            let label = accounts::label(&conn, self.account)?.unwrap_or_default();
            (arrivals, label)
        };
        if arrivals.is_empty() {
            return Ok(());
        }
        self.services.events.publish(
            owner,
            &Event::NewMail {
                account_id: self.account,
                folder_id: folder,
                messages: &arrivals,
            },
        );
        // New mail is announced only once, so the push goes out even if it cannot be
        // remembered (the database is busy or full): it just stays on the phone then.
        let push = self
            .remember_push(folder, messages, read_by)
            .unwrap_or_else(|error| {
                tracing::warn!(account = ?self.account, "cannot remember a push: {error:#}");
                None
            });
        self.services.notifier.send(Notice::NewMail {
            user: owner,
            account: self.account,
            label,
            arrivals,
            push,
        });
        Ok(())
    }

    /// Runs one sync pass on `store`, telling the owner's tabs as folders change.
    fn pass(&mut self, store: &mut dyn MailStore, owner: UserId) -> Result<bool, SyncError> {
        // Out of `self` for the pass, since the closure below borrows all of `self`.
        let mut early = mem::take(&mut self.early);
        let outcome = sync::sync_account(
            &self.services.pool,
            store,
            self.account,
            &mut early,
            |event| match event {
                SyncEvent::FolderChanged(folder) => self.publish_change(owner, folder),
                SyncEvent::NewMail(folder, messages, read_by) => {
                    if let Err(error) = self.announce(owner, folder, &messages, read_by) {
                        tracing::warn!(account = ?self.account, "cannot announce new mail: {error:#}");
                    }
                }
            },
        );
        self.early = early;
        // Mail may have been read or moved elsewhere, even if the pass failed halfway.
        self.services.notifier.send(Notice::MailChanged {
            user: owner,
            account: self.account,
        });
        outcome
    }

    /// Runs one sync pass, on the kept session if there is one.
    ///
    /// # Returns
    ///
    /// Whether new messages are left for another pass.
    fn sync_pass(&mut self, owner: UserId, credentials: &Credentials) -> anyhow::Result<bool> {
        self.finish_changes(i64::MAX).map_err(cause)?;
        let reused = self.session.is_some();
        let mut store = match self.session.take() {
            Some(store) => store,
            None => self.open_session(credentials)?,
        };
        let mut outcome = self.pass(store.as_mut(), owner);
        if reused && let Err(SyncError::Mail(error)) = &outcome {
            // The server may have dropped the kept session meanwhile: one more try on a
            // new one.
            self.log_replaced(error);
            store = self.open_session(credentials)?;
            outcome = self.pass(store.as_mut(), owner);
        }
        // On failure the session is dropped (`?` returns before it is kept): it may be
        // broken.
        let backlog = outcome?;
        // A quota that cannot be read costs only its update: the sync went fine, and the
        // next pass asks again.
        if let Err(error) = self.update_quota(store.as_mut(), owner) {
            tracing::warn!(account = ?self.account, "cannot read the quota: {error:#}");
        }
        self.session = Some(store);
        Ok(backlog)
    }

    /// Asks the server how full the mailbox is, and tells the owner's tabs when that
    /// changed.
    fn update_quota(&self, store: &mut dyn MailStore, owner: UserId) -> anyhow::Result<()> {
        let quota = store.quota()?;
        if accounts::record_quota(&*self.services.pool.get()?, self.account, quota)? {
            self.services.events.publish(
                owner,
                &Event::QuotaChanged {
                    account_id: self.account,
                    quota,
                },
            );
        }
        Ok(())
    }

    /// Runs a sync pass, queueing another while a backlog remains. Failures are reported
    /// to the owner's tabs and logged; the next sync retries.
    fn sync(&mut self) -> anyhow::Result<()> {
        let Some(credentials) = load_credentials(self.services, self.account)? else {
            return Ok(());
        };
        let owner = accounts::owner(&*self.services.pool.get()?, self.account)?;
        let Some(owner) = owner else {
            return Ok(());
        };
        let account = self.account;
        self.services.events.publish(
            owner,
            &Event::SyncStarted {
                account_id: account,
            },
        );
        let started = Instant::now();
        let outcome = self.sync_pass(owner, &credentials);
        tracing::debug!(?account, elapsed = ?started.elapsed(), ok = outcome.is_ok(), "sync pass ended");
        let error = outcome.as_ref().err().map(|error| format!("{error:#}"));
        self.services.events.publish(
            owner,
            &Event::SyncFinished {
                account_id: account,
                error: error.as_deref(),
            },
        );
        if outcome.is_ok() {
            self.sync_outage.end(account, "syncing");
        } else {
            self.sync_outage.failed();
        }
        match outcome {
            Ok(true) => enqueue(&*self.services.pool.get()?, account, &Job::Sync),
            // Synced: new mail may bring attachments to read.
            Ok(false) if !self.services.readable.is_empty() => {
                enqueue(&*self.services.pool.get()?, account, &Job::ReadAttachments)
            }
            Ok(false) => Ok(()),
            Err(error) => {
                tracing::warn!(?account, "sync failed: {error:#}");
                Ok(())
            }
        }
    }

    /// Runs `work` once, on the kept session or a new one; see [`Self::on_server`].
    fn on_session<T, F>(&mut self, work: F) -> anyhow::Result<Option<T>>
    where
        F: FnOnce(&mut dyn MailStore) -> Result<T, MailError>,
    {
        let Some(credentials) = load_credentials(self.services, self.account)? else {
            // No credentials: the account was deleted, or its password no longer decrypts
            // (already shown on the account).
            let exists = accounts::owner(&*self.services.pool.get()?, self.account)?.is_some();
            anyhow::ensure!(!exists, "the account's password cannot be decrypted");
            return Ok(None);
        };
        let mut store = match self.session.take() {
            Some(store) => store,
            None => self.open_session(&credentials)?,
        };
        // A session that failed may be broken: `?` drops it, and only a good one is kept.
        let done = work(store.as_mut())?;
        self.session = Some(store);
        Ok(Some(done))
    }

    /// Runs `work` (a write, or a download) on the kept session, or a new one. A kept
    /// session may have been dropped by the server meanwhile, so a failure there gets one
    /// more try on a new session; all such work can safely be repeated.
    ///
    /// # Returns
    ///
    /// What `work` gave, or `None` for an account that was deleted meanwhile (nothing is
    /// done for it).
    ///
    /// # Errors
    ///
    /// Any reason the work did not happen: the password cannot be decrypted, the login is
    /// refused, or the server refuses.
    fn on_server<T, F>(&mut self, work: F) -> anyhow::Result<Option<T>>
    where
        F: Fn(&mut dyn MailStore) -> Result<T, MailError>,
    {
        let reused = self.session.is_some();
        match self.on_session(&work) {
            Err(error) if reused => {
                self.log_replaced(&error);
                self.on_session(work)
            }
            outcome => outcome,
        }
    }

    /// Like [`Self::on_server`], for a change to the folders that takes up what an earlier try
    /// left. It is tried again only when the connection is lost on the way, also if it was a
    /// new one: the server may have made the change before that, and only another look tells.
    ///
    /// # Errors
    ///
    /// Returns `Unfinished` when the server cannot be asked any more, and otherwise what
    /// `on_server` does.
    fn change_on_server<T, F>(&mut self, work: F) -> anyhow::Result<Option<T>>
    where
        F: Fn(&mut dyn MailStore) -> Result<T, MailError>,
    {
        let mut tries = CHANGE_TRIES;
        loop {
            let error = match self.on_session(&work) {
                Err(error) => error,
                done => return done,
            };
            let failure = error.downcast_ref::<MailError>();
            if failure.is_some_and(MailError::is_no_session) {
                return Err(Unfinished(error).into());
            }
            tries = tries.saturating_sub(1);
            if !failure.is_some_and(MailError::is_lost) {
                return Err(error);
            }
            if let Err(down) = self.on_server(|store| store.folders()) {
                return Err(Unfinished(down).into());
            }
            // The server is there, and it is this change that it breaks off on.
            if tries == 0 {
                return Err(error);
            }
            tracing::info!(account = ?self.account, "trying the folder change again: {error:#}");
        }
    }

    /// After a write the server refused: the next sync compares every flag of `folders`
    /// again, so the local copy goes back to what the server says.
    fn resync(&self, folders: &[FolderId]) -> anyhow::Result<()> {
        let conn = self.services.pool.get()?;
        mailbox::recheck_flags(&conn, folders)?;
        enqueue(&conn, self.account, &Job::Sync)
    }

    /// Copies a flag change to every folder that holds the message.
    fn set_flag(&mut self, message: MessageId, flag: MessageFlag, on: bool) -> anyhow::Result<()> {
        let places = mailbox::places(&*self.services.pool.get()?, message)?;
        if places.is_empty() {
            // Deleted meanwhile.
            return Ok(());
        }
        let written = self
            .on_server(|store| {
                places.iter().try_for_each(|place| {
                    store.set_flags(&place.name, &[place.uid], flag.flags(), on)
                })
            })
            .map(|_| ());
        if written.is_err() {
            let folders: Vec<FolderId> = places.iter().map(|place| place.folder).collect();
            self.resync(&folders)?;
        }
        written
    }

    /// Copies a flag change on many messages to the server: their UIDs are gathered by
    /// folder, and each folder gets one write. A refused write is undone by a resync, as
    /// for a single message.
    fn set_flags(
        &mut self,
        messages: &[MessageId],
        flag: MessageFlag,
        on: bool,
    ) -> anyhow::Result<()> {
        // (folder, its name, the UIDs there), in the order the folders are first seen.
        let mut by_folder: Vec<(FolderId, String, Vec<u32>)> = Vec::new();
        {
            let conn = self.services.pool.get()?;
            for message in messages {
                // Messages deleted meanwhile have no places left.
                for place in mailbox::places(&conn, *message)? {
                    match by_folder
                        .iter_mut()
                        .find(|(folder, ..)| *folder == place.folder)
                    {
                        Some((.., uids)) => uids.push(place.uid),
                        None => by_folder.push((place.folder, place.name, vec![place.uid])),
                    }
                }
            }
        }
        if by_folder.is_empty() {
            return Ok(());
        }
        let written = self
            .on_server(|store| {
                by_folder
                    .iter()
                    .try_for_each(|(_, name, uids)| store.set_flags(name, uids, flag.flags(), on))
            })
            .map(|_| ());
        if written.is_err() {
            let folders: Vec<FolderId> = by_folder.iter().map(|(folder, ..)| *folder).collect();
            self.resync(&folders)?;
        }
        written
    }

    /// Moves (`to` is a folder) or deletes for good (`to` is `None`) messages on the server,
    /// each given with its UID in `folder`, which they were already taken out of locally. If
    /// the server refuses, they are put back and the folder is checked again. With
    /// `mark_read`, messages that move are marked read first, where they still are: the move
    /// keeps their flags, so they arrive read.
    fn relocate(
        &mut self,
        folder: FolderId,
        messages: &[(MessageId, u32)],
        to: Option<FolderId>,
        mark_read: bool,
    ) -> anyhow::Result<()> {
        let (from, target) = {
            let conn = self.services.pool.get()?;
            let from = mailbox::folder_name(&conn, folder)?;
            // `transpose` turns an `Option<Result<..>>` inside out, for the `?`. A target
            // that is gone stays apart from no target at all, which deletes for good.
            let target = to.map(|to| mailbox::folder_name(&conn, to)).transpose()?;
            (from, target)
        };
        let Some(from) = from else {
            // The folder is gone, and its messages with it.
            return Ok(());
        };
        let uids: Vec<u32> = messages.iter().map(|(_, uid)| *uid).collect();
        let written = match target {
            Some(None) => Err(anyhow::anyhow!("the folder to move to is gone")),
            Some(Some(target)) => self
                .on_server(|store| {
                    if mark_read {
                        store.set_flags(&from, &uids, Flags::SEEN, true)?;
                    }
                    store.move_messages(&from, &uids, &target)
                })
                .map(|_| ()),
            None => self
                .on_server(|store| store.delete_messages(&from, &uids))
                .map(|_| ()),
        };
        let conn = self.services.pool.get()?;
        let ids: Vec<MessageId> = messages.iter().map(|(id, _)| *id).collect();
        match written {
            Err(error) => {
                // Whatever stopped it (login, password, server), the messages are still there.
                mailbox::relink(&conn, folder, messages)?;
                if let Some(owner) = accounts::owner(&conn, self.account)? {
                    self.publish_change(owner, folder);
                }
                drop(conn);
                self.resync(&[folder])?;
                Err(error)
            }
            Ok(()) if to.is_some() => {
                // The sync finds the messages in their new folder and links them; the purge
                // after it forgets those it found nothing to link for.
                enqueue(&conn, self.account, &Job::Sync)?;
                let purge = match ids.as_slice() {
                    [message] => Job::Purge { message: *message },
                    _ => Job::PurgeAll { messages: ids },
                };
                enqueue(&conn, self.account, &purge)
            }
            Ok(()) => Ok(mailbox::delete_orphans(&conn, &ids)?),
        }
    }

    /// Moves messages a mail rule matched on the server. New mail the user was not told
    /// about, since the rule takes it out of the inbox, is announced after all if it stays
    /// there.
    fn file(
        &mut self,
        folder: FolderId,
        messages: &[(MessageId, u32)],
        filing: Filing,
    ) -> anyhow::Result<()> {
        let filed = self.relocate(folder, messages, Some(filing.to), filing.mark_read);
        if filed.is_err() && filing.quiet {
            let owner = accounts::owner(&*self.services.pool.get()?, self.account)?;
            if let Some(owner) = owner {
                let ids: Vec<MessageId> = messages.iter().map(|(id, _)| *id).collect();
                // The server may have marked it read before it refused the move.
                let read_by = if filing.mark_read {
                    ReadBy::Rule
                } else {
                    ReadBy::User
                };
                self.announce(owner, folder, &ids, read_by)?;
            }
        }
        filed
    }

    /// Fetches sections of the message at `place`, with its structure, which gives each
    /// part's encoding and size. Parts too large to hold in memory are not fetched.
    ///
    /// # Returns
    ///
    /// The structure, and each section fetched with its content (`None` where the server
    /// sent nothing); `None` if the message or the account is gone.
    fn fetch_sections(
        &mut self,
        place: &Place,
        wanted: &[Section],
    ) -> anyhow::Result<Option<Fetched>> {
        let fetched = self.on_server(|store| {
            store.examine(&place.name)?;
            let Some(summary) = store.summaries(&[place.uid])?.pop() else {
                return Ok(None);
            };
            let fits: Vec<Section> = wanted
                .iter()
                .filter(|section| {
                    summary.parts.iter().any(|part| {
                        part.section == **section && u64::from(part.size) <= MAX_PART_BYTES
                    })
                })
                .cloned()
                .collect();
            let mut contents = if fits.is_empty() {
                HashMap::new()
            } else {
                store.sections(&[place.uid], &fits)?
            };
            let contents = contents.remove(&place.uid).unwrap_or_default();
            Ok(Some((
                summary,
                fits.into_iter().zip(contents).collect::<Vec<_>>(),
            )))
        })?;
        // `flatten` turns "no account" and "no message" into one `None`.
        Ok(fetched.flatten())
    }

    /// Downloads parts of a message into the cache, skipping those already there.
    fn download_parts(&mut self, message: MessageId, sections: &[String]) -> anyhow::Result<()> {
        let (place, missing) = {
            let conn = self.services.pool.get()?;
            let missing: Vec<String> = sections
                .iter()
                .filter(|section| {
                    let key = cache::stored_key(&conn, message, section).ok().flatten();
                    !key.is_some_and(|key| self.services.cache.has(&key))
                })
                .cloned()
                .collect();
            (mailbox::places(&conn, message)?.into_iter().next(), missing)
        };
        if missing.is_empty() {
            return Ok(());
        }
        let place = place.context("the message is no longer on the server")?;
        let wanted: Vec<Section> = missing
            .iter()
            .map(|section| section.parse())
            .collect::<Result<_, _>>()?;
        let Some((summary, contents)) = self.fetch_sections(&place, &wanted)? else {
            anyhow::bail!("the message is no longer on the server");
        };
        let conn = self.services.pool.get()?;
        let now = sync::unix_now();
        for (section, name) in wanted.iter().zip(&missing) {
            let part = summary
                .parts
                .iter()
                .find(|part| part.section == *section)
                .with_context(|| format!("the message has no part {name} any more"))?;
            anyhow::ensure!(
                u64::from(part.size) <= MAX_PART_BYTES,
                "the attachment is too large to download here ({} MB)",
                part.size / 1_000_000
            );
            let content = contents
                .iter()
                .find(|(fetched, _)| fetched == section)
                .and_then(|(_, content)| content.as_deref())
                .with_context(|| format!("the server sent nothing for part {name}"))?;
            let decoded = mime::decode_binary(&part.encoding, content);
            let key = self.services.cache.put(&decoded)?;
            let size = u64::try_from(decoded.len()).unwrap_or(u64::MAX);
            cache::record(&conn, message, name, &key, size, now)?;
        }
        if cache::evict(&conn, self.services.cache.limit())? > 0 {
            self.services.cache.sweep(&conn)?;
        }
        Ok(())
    }

    /// Reads the text of one message's attachments, in `group`.
    ///
    /// # Returns
    ///
    /// Each attachment's text, `None` where it has none or could not be read.
    fn read_texts(&mut self, group: &[ToRead]) -> anyhow::Result<Vec<Option<String>>> {
        let Some(first) = group.first() else {
            return Ok(Vec::new());
        };
        let place = mailbox::places(&*self.services.pool.get()?, first.message)?
            .into_iter()
            .next();
        let wanted: Vec<Section> = group
            .iter()
            .map(|item| item.section.parse())
            .collect::<Result<_, _>>()?;
        let fetched = match place {
            Some(place) => self.fetch_sections(&place, &wanted)?,
            None => None,
        };
        Ok(wanted
            .iter()
            .zip(group)
            .map(|(section, item)| {
                let (summary, contents) = fetched.as_ref()?;
                let part = summary.parts.iter().find(|part| part.section == *section)?;
                let (_, content) = contents.iter().find(|(fetched, _)| fetched == section)?;
                extract::text_of(item.format, part, content.as_deref()?)
            })
            .collect())
    }

    /// Tells the user's tabs how many of the account's attachments are left to read; 0
    /// when reading stops.
    fn publish_reading(&self, left: usize) -> anyhow::Result<()> {
        if let Some(owner) = accounts::owner(&*self.services.pool.get()?, self.account)? {
            self.services.events.publish(
                owner,
                &Event::ReadingAttachments {
                    account_id: self.account,
                    left,
                },
            );
        }
        Ok(())
    }

    /// Reads the text of a batch of attachments for search (see
    /// [`Worker::read_attachment_batch`]). Reading that takes more than one batch shows in
    /// the user's status bar until it stops.
    fn read_attachments(&mut self) -> anyhow::Result<()> {
        let outcome = self.read_attachment_batch();
        // Anything but another batch right away ends what the status bar shows.
        if self.reading_shown && !matches!(outcome, Ok(true)) {
            self.reading_shown = false;
            if let Err(error) = self.publish_reading(0) {
                tracing::warn!(account = ?self.account, "could not end the reading status: {error:#}");
            }
        }
        outcome.map(drop)
    }

    /// Reads the text of a batch of attachments for search, newest mail first, within the
    /// account's daily allowance. The next batch is queued behind the jobs that came in
    /// meanwhile, or, once the allowance is spent, for when it grows again.
    ///
    /// # Returns
    ///
    /// Whether the next batch was queued to run right away.
    fn read_attachment_batch(&mut self) -> anyhow::Result<bool> {
        let started = Instant::now();
        let now = sync::unix_now();
        let (batch, spent, first, unread) = {
            let conn = self.services.pool.get()?;
            let (spent, first) = extract::spent(&conn, self.account, now)?;
            let readable = &self.services.readable;
            let batch = extract::to_read(&conn, self.account, readable, extract::BATCH)?;
            let unread = extract::unread_count(&conn, self.account, readable)?;
            (batch, spent, first, unread)
        };
        // As many as the allowance has room for, in order.
        let mut left = extract::DAILY_BYTES.saturating_sub(spent);
        let mut fitting = Vec::new();
        for item in &batch {
            let Some(rest) = left.checked_sub(item.size) else {
                break;
            };
            left = rest;
            fitting.push(item.clone());
        }
        if fitting.is_empty() {
            if !batch.is_empty() {
                // It grows again a day after the first download it counts.
                let at = first.unwrap_or(now).saturating_add(extract::DAY);
                enqueue_at(
                    &*self.services.pool.get()?,
                    self.account,
                    &Job::ReadAttachments,
                    at,
                )?;
            }
            return Ok(false);
        }
        // More than this batch to read: the status bar shows it until reading stops.
        if self.reading_shown || unread > fitting.len() {
            self.reading_shown = true;
            self.publish_reading(unread)?;
        }
        let mut read = 0;
        let mut with_text = 0;
        // The batch is sorted by message: one download per message.
        for group in fitting.chunk_by(|a, b| a.message == b.message) {
            if started.elapsed() > extract::BATCH_TIME {
                break;
            }
            let texts = self.read_texts(group);
            let conn = self.services.pool.get()?;
            // A message the server will not give is marked read too, so it cannot hold
            // up the ones after it; the error stops the batch until the next sync.
            let failed = texts.as_ref().err().map(|error| format!("{error:#}"));
            let texts = texts.unwrap_or_default();
            for (index, item) in group.iter().enumerate() {
                let text = texts.get(index).cloned().flatten();
                with_text = usize::from(text.is_some()).saturating_add(with_text);
                extract::save(
                    &conn,
                    item.message,
                    &item.section,
                    text.as_deref(),
                    sync::unix_now(),
                )?;
            }
            read = group.len().saturating_add(read);
            if let Some(error) = failed {
                anyhow::bail!("reading attachments: {error}");
            }
        }
        tracing::debug!(account = ?self.account, read, with_text, "read attachments for search");
        // A full batch, or one cut short, leaves more to read.
        let more = read < batch.len() || batch.len() == extract::BATCH;
        if more {
            enqueue(
                &*self.services.pool.get()?,
                self.account,
                &Job::ReadAttachments,
            )?;
        }
        Ok(more)
    }

    /// Downloads parts and tells the user's tabs how it went.
    fn fetch_parts(&mut self, message: MessageId, sections: &[String]) -> anyhow::Result<()> {
        let outcome = self.download_parts(message, sections);
        let error = outcome.as_ref().err().map(|error| format!("{error:#}"));
        if let Some(owner) = accounts::owner(&*self.services.pool.get()?, self.account)? {
            self.services.events.publish(
                owner,
                &Event::PartsReady {
                    account_id: self.account,
                    message_id: message,
                    sections,
                    error: error.as_deref(),
                },
            );
        }
        outcome
    }

    /// Downloads a message's whole header block, keeps it with the message, and tells the
    /// user's tabs how it went.
    fn fetch_headers(&mut self, message: MessageId) -> anyhow::Result<()> {
        let outcome = self.download_headers(message);
        let error = outcome.as_ref().err().map(|error| format!("{error:#}"));
        if let Some(owner) = accounts::owner(&*self.services.pool.get()?, self.account)? {
            self.services.events.publish(
                owner,
                &Event::HeadersReady {
                    account_id: self.account,
                    message_id: message,
                    error: error.as_deref(),
                },
            );
        }
        outcome
    }

    fn download_headers(&mut self, message: MessageId) -> anyhow::Result<()> {
        let place = mailbox::places(&*self.services.pool.get()?, message)?
            .into_iter()
            .next()
            .context("the message is no longer on the server")?;
        // A summary carries the whole header block (`BODY.PEEK[HEADER]`), as at sync.
        let summary = self.on_server(|store| {
            store.examine(&place.name)?;
            Ok(store.summaries(&[place.uid])?.pop())
        })?;
        let summary = summary
            .flatten()
            .context("the message is no longer on the server")?;
        mailbox::store_headers(&*self.services.pool.get()?, message, &summary.header)?;
        Ok(())
    }

    /// Asks the sender of a list's message to stop sending the account mail, then tells
    /// the user's tabs how it went.
    fn unsubscribe(&self, message: MessageId) -> anyhow::Result<()> {
        let outcome = self.ask_to_unsubscribe(message);
        let error = outcome.as_ref().err().map(|error| format!("{error:#}"));
        if let Some(owner) = accounts::owner(&*self.services.pool.get()?, self.account)? {
            self.services.events.publish(
                owner,
                &Event::UnsubscribeResult {
                    account_id: self.account,
                    message_id: message,
                    error: error.as_deref(),
                },
            );
        }
        outcome
    }

    /// Unsubscribes as the message offers, and records that the account asked its sender.
    fn ask_to_unsubscribe(&self, message: MessageId) -> anyhow::Result<()> {
        let found = mailbox::subscription(&*self.services.pool.get()?, message)?
            .context("the message was deleted")?;
        let method = found
            .list
            .as_ref()
            .and_then(|list| unsubscribe::method(&list.value, list.one_click));
        match method {
            Some(Method::OneClick(url)) => {
                unsubscribe::post_one_click(&unsubscribe::agent(), &url)?;
            }
            Some(Method::Mail(mail)) => self.send_unsubscribe_mail(&found, &mail)?,
            Some(Method::Link(_)) | None => {
                anyhow::bail!("the message offers no way for rsmail to unsubscribe")
            }
        }
        mailbox::record_unsubscribe(
            &*self.services.pool.get()?,
            self.account,
            &found.from_addr,
            sync::unix_now(),
        )?;
        Ok(())
    }

    /// Sends the mail a list asks for to unsubscribe. No copy goes in Sent: it is a request
    /// to a machine, not mail the user wrote.
    fn send_unsubscribe_mail(
        &self,
        found: &Subscription,
        mail: &UnsubscribeMail,
    ) -> anyhow::Result<()> {
        let built = Outgoing {
            from: compose::sender(found.account_name.as_deref(), &found.account_email)?,
            to: &mail.to,
            cc: "",
            bcc: "",
            subject: &mail.subject,
            body: &mail.body,
            in_reply_to: None,
            references: None,
            files: &[],
        }
        .build(SystemTime::now())?;
        let credentials = load_credentials(self.services, self.account)?
            .context("the account's password cannot be decrypted")?;
        self.services
            .connector
            .send(&credentials, &built.envelope, &built.sent)?;
        Ok(())
    }

    /// Reads a message again from the server and stores what it gives, then tells the
    /// user's tabs to show the new version.
    fn refresh(&mut self, message: MessageId) -> anyhow::Result<()> {
        let place = mailbox::places(&*self.services.pool.get()?, message)?
            .into_iter()
            .next();
        let Some(place) = place else {
            // Deleted meanwhile.
            return Ok(());
        };
        let read = self.on_server(|store| {
            store.examine(&place.name)?;
            sync::read_message(store, place.uid)
        })?;
        let Some(read) = read else {
            return Ok(());
        };
        let conn = self.services.pool.get()?;
        match read {
            Some(new) => mailbox::update_message(&conn, message, &new)?,
            // Gone from where it was: the next sync sorts that out.
            None => mailbox::mark_refreshed(&conn, message)?,
        }
        if let Some(owner) = accounts::owner(&conn, self.account)? {
            self.services.events.publish(
                owner,
                &Event::MessageChanged {
                    account_id: self.account,
                    message_id: message,
                },
            );
            for place in mailbox::places(&conn, message)? {
                // The list's paperclip may have changed.
                self.services.events.publish(
                    owner,
                    &Event::MailboxChanged {
                        account_id: self.account,
                        folder_id: place.folder,
                    },
                );
            }
        }
        Ok(())
    }

    /// The account's folder with `role`, as the server names it.
    fn folder(&self, role: &str) -> anyhow::Result<Option<String>> {
        let found = mailbox::folder_with_role(&*self.services.pool.get()?, self.account, role)?;
        Ok(found.map(|(_, name)| name))
    }

    /// Reads a draft's files from the cache, downloading forwarded parts that are not there
    /// yet. With `strict` a file that cannot be had is an error; otherwise it is left out
    /// (the draft's copy in the Drafts folder can do without).
    fn draft_files(
        &mut self,
        pending: &Pending,
        strict: bool,
    ) -> anyhow::Result<Vec<OutgoingFile>> {
        let mut missing: HashMap<MessageId, Vec<String>> = HashMap::new();
        {
            let conn = self.services.pool.get()?;
            for file in &pending.files {
                if let (None, Some(source), Some(section)) = (&file.key, file.source, &file.section)
                {
                    let cached = cache::stored_key(&conn, source, section)?
                        .is_some_and(|key| self.services.cache.has(&key));
                    if !cached {
                        missing.entry(source).or_default().push(section.clone());
                    }
                }
            }
        }
        for (source, sections) in missing {
            let fetched = self.download_parts(source, &sections);
            match fetched {
                Err(error) if strict => return Err(error),
                Err(error) => tracing::debug!(account = ?self.account, "file left out: {error:#}"),
                Ok(()) => {}
            }
        }
        let conn = self.services.pool.get()?;
        let mut files = Vec::new();
        for file in &pending.files {
            let key = match (&file.key, file.source, &file.section) {
                (Some(key), _, _) => Some(key.clone()),
                (None, Some(source), Some(section)) => cache::stored_key(&conn, source, section)?,
                _ => None,
            };
            match key.map(|key| self.services.cache.read(&key)) {
                Some(Ok(content)) => files.push(OutgoingFile {
                    filename: file.filename.clone(),
                    mime_type: file.mime_type.clone(),
                    content,
                }),
                _ if !strict => {}
                Some(Err(error)) => {
                    return Err(anyhow::Error::new(error)
                        .context(format!("{} cannot be read", file.filename)));
                }
                None => anyhow::bail!("{} is no longer available", file.filename),
            }
        }
        Ok(files)
    }

    /// Sends a draft whose undo window has passed, and tells the user's tabs how it went.
    /// A draft that could not be sent becomes a draft again, with the reason.
    fn send(&mut self, draft: DraftId) -> anyhow::Result<()> {
        if !drafts::begin_sending(&*self.services.pool.get()?, draft)? {
            // Taken back, or discarded, meanwhile.
            return Ok(());
        }
        let outcome = self.deliver(draft);
        let conn = self.services.pool.get()?;
        let error = outcome.as_ref().err().map(|error| format!("{error:#}"));
        if let Some(reason) = &error {
            drafts::send_failed(&conn, draft, reason)?;
        }
        if let Some(owner) = accounts::owner(&conn, self.account)? {
            self.services.events.publish(
                owner,
                &Event::SendResult {
                    account_id: self.account,
                    draft_id: draft,
                    error: error.as_deref(),
                },
            );
        }
        outcome
    }

    /// Builds a draft's message and hands it to the SMTP server, then files it.
    fn deliver(&mut self, draft: DraftId) -> anyhow::Result<()> {
        let pending = drafts::pending(&*self.services.pool.get()?, draft)?
            .context("the draft was deleted")?;
        let files = self.draft_files(&pending, true)?;
        let built = outgoing(&pending, &files)?.build(SystemTime::now())?;
        let credentials = load_credentials(self.services, self.account)?
            .context("the account's password cannot be decrypted")?;
        self.services
            .connector
            .send(&credentials, &built.envelope, &built.sent)?;
        // It went out. Nothing after this may fail the send: the user would send it again.
        if let Err(error) = self.file_sent(draft, &pending, &built, &credentials) {
            tracing::error!(account = ?self.account, "sent, but not filed: {error:#}");
        }
        Ok(())
    }

    /// After a send: forgets the draft, puts a copy in Sent (Gmail does that itself),
    /// deletes the draft's copy from Drafts, and marks the message it answers.
    fn file_sent(
        &mut self,
        draft: DraftId,
        pending: &Pending,
        built: &Built,
        credentials: &Credentials,
    ) -> anyhow::Result<()> {
        {
            let conn = self.services.pool.get()?;
            drafts::sent(&conn, draft)?;
            if let (Some(message), Some(owner)) =
                (pending.answering, accounts::owner(&conn, self.account)?)
                && let Some(change) =
                    mailbox::set_flag(&conn, owner, message, MessageFlag::Answered, true)?
                && !change.folders.is_empty()
            {
                enqueue_flag(&conn, self.account, message, MessageFlag::Answered, true)?;
            }
        }
        let gmail = GMAIL_IMAP
            .iter()
            .any(|host| credentials.imap_host.eq_ignore_ascii_case(host));
        let sent = self.folder("sent")?.filter(|_| !gmail);
        let saved = self.folder("drafts")?.zip(pending.saved_id.clone());
        if sent.is_some() || saved.is_some() {
            self.on_server(|store| {
                // A retry after a dropped connection must not file it twice.
                if let Some(sent) = &sent
                    && store.find_message_id(sent, &built.message_id)?.is_empty()
                {
                    store.append(sent, &built.copy, Flags::SEEN)?;
                }
                if let Some((folder, saved_id)) = &saved {
                    let uids = store.find_message_id(folder, saved_id)?;
                    store.delete_messages(folder, &uids)?;
                }
                Ok(())
            })?;
        }
        // The sync finds the copy in Sent, and the draft's copy gone from Drafts.
        enqueue(&*self.services.pool.get()?, self.account, &Job::Sync)
    }

    /// Copies a draft's latest version to the Drafts folder, then deletes the copy before
    /// it. Each copy has its own Message-ID: the sync stores a message once per
    /// Message-ID, so a copy that kept the first one would never show its changes.
    fn save_draft(&mut self, draft: DraftId) -> anyhow::Result<()> {
        let Some(pending) = drafts::pending(&*self.services.pool.get()?, draft)? else {
            return Ok(());
        };
        if pending.state != "editing" {
            // Being sent: the send deletes the last copy.
            return Ok(());
        }
        let Some(folder) = self.folder("drafts")? else {
            // No Drafts folder: the draft lives here only.
            return Ok(());
        };
        let files = self.draft_files(&pending, false)?;
        let (content, saved_id) = outgoing(&pending, &files)?.build_draft(SystemTime::now())?;
        self.on_server(|store| {
            if store.find_message_id(&folder, &saved_id)?.is_empty() {
                store.append(&folder, &content, Flags::SEEN | Flags::DRAFT)?;
            }
            Ok(())
        })?;
        let copied = drafts::copied(
            &*self.services.pool.get()?,
            draft,
            &saved_id,
            pending.version,
            sync::unix_now(),
        )?;
        let stale = match copied {
            Copied::Replaced(previous) => previous,
            // Discarded or sent while the copy was being written: it goes too.
            Copied::Gone => Some(saved_id),
        };
        if let Some(stale) = stale {
            self.delete_copy(&folder, &stale)?;
        }
        enqueue(&*self.services.pool.get()?, self.account, &Job::Sync)
    }

    /// Deletes the messages with Message-ID `message_id` from `folder`.
    fn delete_copy(&mut self, folder: &str, message_id: &str) -> anyhow::Result<()> {
        self.on_server(|store| {
            let uids = store.find_message_id(folder, message_id)?;
            store.delete_messages(folder, &uids)
        })?;
        Ok(())
    }

    /// Deletes the copy of a discarded draft from the Drafts folder.
    fn delete_draft_copy(&mut self, message_id: &str) -> anyhow::Result<()> {
        let Some(folder) = self.folder("drafts")? else {
            return Ok(());
        };
        self.delete_copy(&folder, message_id)?;
        enqueue(&*self.services.pool.get()?, self.account, &Job::Sync)
    }

    /// A folder's name on the server, for a change that needs it to be there.
    fn name_of(&self, folder: FolderId) -> anyhow::Result<String> {
        mailbox::folder_name(&*self.services.pool.get()?, folder)?.context(Refusal::Gone)
    }

    /// Stores what the job in `row` has found out, for when it has to be run again.
    fn save_progress(&self, row: i64, job: &Job) -> anyhow::Result<()> {
        self.services.pool.get()?.execute(
            "UPDATE jobs SET payload = ?2 WHERE id = ?1",
            params![row, serde_json::to_string(job)?],
        )?;
        Ok(())
    }

    /// Creates a folder on the server, then here.
    ///
    /// # Returns
    ///
    /// The new folder; `None` for an account that was deleted meanwhile.
    fn create_folder(
        &mut self,
        parent: Option<FolderId>,
        name: &str,
    ) -> anyhow::Result<Option<FolderId>> {
        let parent = parent.map(|parent| self.name_of(parent)).transpose()?;
        // Two steps, so a retry of the second does not take the folder the first try made
        // for one that was there before.
        let target = self.on_server(|store| folders::new_target(store, parent.as_deref(), name))?;
        let Some(target) = target.transpose()? else {
            return Ok(None);
        };
        let created = self.change_on_server(|store| folders::create(store, &target))?;
        let Some((path, listed)) = created.transpose()? else {
            return Ok(None);
        };
        let mut conn = self.services.pool.get()?;
        let tx = conn.transaction()?;
        let stored = sync::store_folders(&tx, self.account, &listed)?;
        tx.commit()?;
        Ok(stored
            .into_iter()
            .find(|folder| folder.name == path)
            .map(|folder| folder.id))
    }

    /// Works out what the folder `from` is to be called on the server; `None` for an account
    /// that was deleted meanwhile.
    fn rename_target(&mut self, from: &str, rename: &Rename) -> anyhow::Result<Option<Target>> {
        let spot = match &rename.spot {
            Spot::Stay => Spot::Stay,
            Spot::Top => Spot::Top,
            Spot::Inside(parent) => Spot::Inside(self.name_of(*parent)?),
        };
        let target =
            self.on_server(|store| folders::rename_target(store, from, &spot, &rename.name))?;
        Ok(target.transpose()?)
    }

    /// Renames a folder on the server, then here: it keeps its messages, and its rules
    /// follow it. So do the folders inside it. `row` is the job's.
    fn rename_folder(&mut self, row: i64, mut rename: Rename) -> anyhow::Result<()> {
        let from = self.name_of(rename.folder)?;
        if rename.target.is_none() {
            rename.target = self.rename_target(&from, &rename)?;
            self.save_progress(row, &Job::RenameFolder(rename.clone()))?;
        }
        let Some(target) = rename.target.filter(|target| target.path != from) else {
            return Ok(());
        };
        let renamed = self.change_on_server(|store| folders::rename(store, &from, &target))?;
        let Some(renamed) = renamed.transpose()? else {
            return Ok(());
        };
        let mut conn = self.services.pool.get()?;
        let tx = conn.transaction()?;
        for (old, new) in &renamed.names {
            mailbox::rename_folder(&tx, self.account, old, new)?;
        }
        sync::store_folders(&tx, self.account, &renamed.listed)?;
        for (old, new) in &renamed.names {
            rules::follow_folder(&tx, self.account, old, new)?;
        }
        Ok(tx.commit()?)
    }

    /// Has the next sync look for the messages of a folder where they are now, after a
    /// deletion that failed: those that went to Trash and back are new ones to the server.
    fn look_again(&self, folder: FolderId) -> anyhow::Result<()> {
        let mut conn = self.services.pool.get()?;
        let tx = conn.transaction()?;
        let held = mailbox::detach_messages(&tx, folder)?;
        enqueue_relinking(&tx, self.account, &held)?;
        Ok(tx.commit()?)
    }

    /// Deletes a folder on the server, its messages moved to Trash first, then here. The
    /// next sync finds the messages in Trash. `row` is the job's.
    fn delete_folder(&mut self, row: i64, mut deletion: Deletion) -> anyhow::Result<()> {
        let folder = deletion.folder;
        let Some(name) = mailbox::folder_name(&*self.services.pool.get()?, folder)? else {
            // Gone, as asked: another tab was first, or a sync found it deleted.
            return Ok(());
        };
        if deletion.emptying.is_none() {
            let emptying = self.on_server(|store| folders::emptying(store, &name))?;
            deletion.emptying = emptying.transpose()?.flatten();
            self.save_progress(row, &Job::DeleteFolder(deletion.clone()))?;
        }
        let emptying = deletion.emptying.as_ref();
        let deleted = self.change_on_server(|store| folders::delete(store, &name, emptying));
        let listed = match deleted {
            Ok(Some(listed)) => listed,
            Ok(None) => return Ok(()),
            Err(error) if emptying.is_none() || error.is::<Unfinished>() => return Err(error),
            Err(error) => {
                self.look_again(folder)?;
                let lost = error
                    .downcast_ref::<MailError>()
                    .is_some_and(MailError::is_lost);
                return Err(if lost {
                    error.context("Some of its messages may now be in Trash")
                } else {
                    error
                });
            }
        };
        let mut conn = self.services.pool.get()?;
        let tx = conn.transaction()?;
        let held = mailbox::remove_folder(&tx, folder)?;
        sync::store_folders(&tx, self.account, &listed)?;
        enqueue_relinking(&tx, self.account, &held)?;
        Ok(tx.commit()?)
    }

    /// Tells the owner's tabs how a change to a folder went, and has the folders looked at
    /// again: after a refusal the ones here may not be the server's. One that is not finished
    /// is told once, and waits for the next sync. `row` is the job's.
    fn report_folder(
        &self,
        row: i64,
        request: &str,
        folder: Option<FolderId>,
        outcome: anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let conn = self.services.pool.get()?;
        let unfinished = is_unfinished(&outcome);
        let told_before = unfinished
            && conn.execute(
                "UPDATE jobs SET run_at = ?2 WHERE id = ?1 AND run_at != ?2",
                params![row, WITH_SYNC],
            )? == 0;
        if let Some(owner) = accounts::owner(&conn, self.account)?.filter(|_| !told_before) {
            let error = outcome.as_ref().err().map(|error| format!("{error:#}"));
            self.services.events.publish(
                owner,
                &Event::FolderResult {
                    account_id: self.account,
                    request,
                    folder_id: folder,
                    error: error.as_deref(),
                },
            );
            if !unfinished {
                enqueue(&conn, self.account, &Job::Sync)?;
            }
        }
        match outcome {
            // The user was told what to change. Nothing is wrong here.
            Err(error) if error.is::<Refusal>() => {
                tracing::info!(account = ?self.account, "folder left as it was: {error}");
                Ok(())
            }
            other => other,
        }
    }

    /// Forgets the moved messages of the purge `job` that no folder picked up. While a sync
    /// waits the job goes behind it: a pass links only so many messages of a folder, and
    /// queues another for the rest.
    fn purge(&self, job: &Job, messages: &[MessageId]) -> anyhow::Result<()> {
        let conn = self.services.pool.get()?;
        if is_waiting(&conn, self.account, &Job::Sync)? {
            return enqueue(&conn, self.account, job);
        }
        Ok(mailbox::delete_orphans(&conn, messages)?)
    }

    /// Takes the job in `row` off the queue.
    fn forget(&self, row: i64) -> anyhow::Result<()> {
        self.services.pool.get()?.execute(
            "DELETE FROM jobs WHERE id = ?1 AND account_id = ?2",
            params![row, self.account],
        )?;
        Ok(())
    }

    /// Runs a job that was just taken off the queue. One that must be finished is still on it,
    /// in `row`, and leaves it once it is.
    fn run_taken(&mut self, row: i64, job: Job) -> anyhow::Result<()> {
        let stays = job.must_finish();
        let outcome = self.run_job(row, job);
        if stays && !is_unfinished(&outcome) {
            self.forget(row)?;
        }
        outcome
    }

    /// Finishes the changes to folders that lost the server on the way, of the jobs queued
    /// before the one in `row`, in their order.
    ///
    /// # Errors
    ///
    /// Returns `Unfinished` if the server is still not there. Other failures are reported as
    /// each change's own, and are not in the way of what comes next.
    fn finish_changes(&mut self, row: i64) -> anyhow::Result<()> {
        let waiting: Vec<(i64, String)> = {
            let conn = self.services.pool.get()?;
            let mut query = conn.prepare_cached(
                "SELECT id, payload FROM jobs WHERE account_id = ?1 AND run_at = ?2 AND id < ?3 \
                 ORDER BY id",
            )?;
            query
                .query_map(params![self.account, WITH_SYNC, row], |found| {
                    Ok((found.get(0)?, found.get(1)?))
                })?
                .collect::<Result<_, _>>()?
        };
        for (row, payload) in waiting {
            let finished = match serde_json::from_str(&payload) {
                Ok(job) => self.run_taken(row, job),
                Err(error) => self.forget(row).and(Err(error.into())),
            };
            if is_unfinished(&finished) {
                return finished;
            }
            if let Err(error) = finished {
                tracing::error!(account = ?self.account, job = %payload, "job failed: {error:#}");
            }
        }
        Ok(())
    }

    fn run_job(&mut self, row: i64, job: Job) -> anyhow::Result<()> {
        match job {
            Job::CheckConnection => {
                // Checks follow a save: the kept session may use the old password.
                self.close_session();
                self.imap_failed = check_connection(self.services, self.account)?;
                Ok(())
            }
            Job::Sync => self.sync(),
            Job::SetFlag { message, flag, on } => self.set_flag(message, flag, on),
            Job::SetFlags { messages, flag, on } => self.set_flags(&messages, flag, on),
            Job::Move {
                message,
                folder,
                uid,
                to,
                mark_read,
            } => self.relocate(folder, &[(message, uid)], Some(to), mark_read),
            Job::Delete {
                message,
                folder,
                uid,
            } => self.relocate(folder, &[(message, uid)], None, false),
            Job::Empty { folder, messages } => self.relocate(folder, &messages, None, false),
            Job::File {
                folder,
                messages,
                to,
                mark_read,
                quiet,
            } => {
                let filing = Filing {
                    to,
                    mark_read,
                    quiet,
                };
                self.file(folder, &messages, filing)
            }
            Job::Purge { message } => self.purge(&job, &[message]),
            Job::PurgeAll { ref messages } => self.purge(&job, messages),
            Job::FetchParts { message, sections } => self.fetch_parts(message, &sections),
            Job::FetchHeaders { message } => self.fetch_headers(message),
            Job::Refresh { message } => self.refresh(message),
            Job::Send { draft } => self.send(draft),
            Job::SaveDraft { draft } => self.save_draft(draft),
            Job::DeleteDraftCopy { message_id } => self.delete_draft_copy(&message_id),
            Job::ReadAttachments => self.read_attachments(),
            Job::Unsubscribe { message } => self.unsubscribe(message),
            Job::CreateFolder {
                parent,
                name,
                request,
            } => {
                // A folder that was made after all shows up with the next sync.
                let created = self
                    .finish_changes(row)
                    .and_then(|()| self.create_folder(parent, &name))
                    .map_err(cause);
                let folder = created.as_ref().ok().copied().flatten();
                self.report_folder(row, &request, folder, created.map(drop))
            }
            Job::RenameFolder(rename) => {
                let (folder, request) = (rename.folder, rename.request.clone());
                let renamed = self
                    .finish_changes(row)
                    .and_then(|()| self.rename_folder(row, rename));
                self.report_folder(row, &request, Some(folder), renamed)
            }
            Job::DeleteFolder(deletion) => {
                let (folder, request) = (deletion.folder, deletion.request.clone());
                let deleted = self
                    .finish_changes(row)
                    .and_then(|()| self.delete_folder(row, deletion));
                self.report_folder(row, &request, Some(folder), deleted)
            }
        }
    }

    /// Runs the account's queued jobs that are due until none are left. A job that fails
    /// is logged and dropped; connection checks and syncs are queued again by the next
    /// save, refresh, change on the server or restart.
    ///
    /// # Returns
    ///
    /// How many jobs ran.
    fn drain(&mut self) -> anyhow::Result<usize> {
        let account = self.account;
        let mut ran = 0;
        loop {
            // Not `while let`: its scrutinee's temporaries (the pooled connection) would
            // stay alive for the whole loop body, including the job's network calls.
            let next = take_job(&*self.services.pool.get()?, account, sync::unix_now())?;
            let Some(Taken { row, payload, job }) = next else {
                return Ok(ran);
            };
            ran = ran.saturating_add(1);
            match job {
                Ok(job) => {
                    if let Err(error) = self.run_taken(row, job) {
                        tracing::error!(?account, job = %payload, "job failed: {error:#}");
                    }
                }
                Err(error) => {
                    tracing::error!(?account, "dropping unreadable job {payload}: {error}");
                }
            }
        }
    }
}

fn run_worker(services: &Services, account: AccountId, wake: &Receiver<()>) {
    let mut worker = Worker::new(services, account);
    let mut last_work = Instant::now();
    loop {
        // Wait for a wake-up, but no longer than until the next delayed job is due, nor,
        // while a session is kept, until it has been idle too long.
        let due = services
            .pool
            .get()
            .map_err(anyhow::Error::from)
            .and_then(|conn| Ok(next_due(&conn, account, sync::unix_now())?))
            .unwrap_or_else(|error| {
                tracing::error!(?account, "cannot read the job queue: {error:#}");
                None
            });
        let idle_left = worker
            .session
            .is_some()
            .then(|| SESSION_IDLE.saturating_sub(last_work.elapsed()));
        let limit = due.into_iter().chain(idle_left).min();
        // A failed receive means the registry dropped the sender (the account was deleted).
        let woken = match limit {
            Some(limit) => !matches!(
                wake.recv_timeout(limit),
                Err(RecvTimeoutError::Disconnected)
            ),
            None => wake.recv().is_ok(),
        };
        if !woken {
            break;
        }
        if worker.session.is_some() && last_work.elapsed() >= SESSION_IDLE {
            worker.close_session();
        }
        // Several wake-ups that arrived together need only one pass over the queue.
        while wake.try_recv().is_ok() {}
        match worker.drain() {
            Ok(0) => {}
            Ok(_) => last_work = Instant::now(),
            Err(error) => tracing::error!(?account, "cannot read the job queue: {error:#}"),
        }
    }
    worker.close_session();
}

fn spawn_worker(services: &Arc<Services>, account: AccountId) -> Sender<()> {
    let (sender, receiver) = mpsc::channel();
    let services = Arc::clone(services);
    let spawned = thread::Builder::new()
        .name(format!("account-{}", i64::from(account)))
        .spawn(move || run_worker(&services, account, &receiver));
    if let Err(error) = spawned {
        // The receiver was dropped with the closure, so the next `wake` tries again.
        tracing::error!(?account, "could not start worker thread: {error}");
    }
    sender
}

/// How the watcher paces itself. Tests use shorter times.
#[derive(Debug, Clone, Copy)]
struct Timing {
    /// Longest single IDLE. Each one that ends also triggers a sync, which catches changes
    /// in the other folders. RFC 2177 asks for less than 29 minutes; five keeps NAT
    /// gateways and proxies from dropping the quiet connection.
    idle: Duration,
    /// Time between syncs when the server has no IDLE.
    poll: Duration,
    /// First wait before reconnecting after a failure; it doubles up to `retry_max`.
    retry_min: Duration,
    /// Longest wait before reconnecting.
    retry_max: Duration,
}

const LIVE_TIMING: Timing = Timing {
    idle: Duration::from_mins(5),
    poll: Duration::from_mins(2),
    retry_min: Duration::from_secs(5),
    retry_max: Duration::from_mins(5),
};

/// Whether the watcher was told to stop. Any message, or a dropped sender, means stop.
fn stop_requested(stop: &Receiver<()>) -> bool {
    !matches!(stop.try_recv(), Err(TryRecvError::Empty))
}

/// How a watcher that lost its connection goes about getting it back.
struct Backoff {
    /// The wait before the next try.
    delay: Duration,
    outage: Outage,
}

impl Backoff {
    fn new(delay: Duration) -> Self {
        Self {
            delay,
            outage: Outage::default(),
        }
    }
}

/// Watches the inbox on a connection of its own until told to stop, calling
/// `request_sync` whenever mail may have changed. That callback returns `false` once the
/// watcher is no longer wanted.
///
/// # Returns
///
/// `Ok` when the watcher should end, `Err` when the connection failed and should be
/// retried. A refused login ends the watcher: retrying it could get the account locked,
/// and saving the account with a new password starts a new watcher.
fn watch<F>(
    services: &Services,
    account: AccountId,
    timing: &Timing,
    stop: &Receiver<()>,
    backoff: &mut Backoff,
    mut request_sync: F,
) -> anyhow::Result<()>
where
    F: FnMut() -> anyhow::Result<bool>,
{
    let Some(credentials) = load_credentials(services, account)? else {
        return Ok(());
    };
    let mut store = match services.connector.open_store(&credentials, Purpose::Watch) {
        Ok(store) => store,
        Err(MailError::LoginRefused(reason)) => {
            tracing::warn!(
                ?account,
                "not watching for new mail: login refused: {reason}"
            );
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    backoff.delay = timing.retry_min;
    backoff.outage.end(account, "watching for new mail");
    tracing::debug!(?account, "watcher connected");
    // Mail may have arrived while the watcher was not connected.
    if !request_sync()? {
        return Ok(());
    }
    loop {
        if stop_requested(stop) {
            break;
        }
        let change = store.wait_for_change(INBOX, timing.idle)?;
        tracing::debug!(?account, ?change, "watcher woke");
        // The account may have been deleted during the wait: then there is nothing to sync.
        if stop_requested(stop) {
            break;
        }
        match change {
            Change::Changed | Change::TimedOut => {
                if !request_sync()? {
                    break;
                }
            }
            Change::Unsupported => {
                // Nothing to wait on: drop the connection and poll instead.
                if let Err(error) = store.logout() {
                    tracing::debug!(?account, "logout failed: {error}");
                }
                tracing::info!(?account, "server has no IDLE; polling for new mail");
                // `recv_timeout` doubles as the sleep: a stop request ends it early.
                while let Err(RecvTimeoutError::Timeout) = stop.recv_timeout(timing.poll) {
                    if !request_sync()? {
                        break;
                    }
                }
                return Ok(());
            }
        }
    }
    if let Err(error) = store.logout() {
        tracing::debug!(?account, "logout failed: {error}");
    }
    Ok(())
}

/// Queues a sync and wakes the worker.
///
/// # Returns
///
/// `false` if the registry is gone, i.e. the server is shutting down.
fn queue_sync(
    services: &Services,
    workers: &Weak<Workers>,
    account: AccountId,
) -> anyhow::Result<bool> {
    // `upgrade` turns the weak reference back into a strong one, if the registry still
    // exists.
    let Some(workers) = workers.upgrade() else {
        return Ok(false);
    };
    enqueue(&*services.pool.get()?, account, &Job::Sync)?;
    workers.wake(account);
    Ok(true)
}

fn run_watcher(
    services: &Services,
    workers: &Weak<Workers>,
    account: AccountId,
    stop: &Receiver<()>,
) {
    let timing = LIVE_TIMING;
    let mut backoff = Backoff::new(timing.retry_min);
    loop {
        let outcome = watch(services, account, &timing, stop, &mut backoff, || {
            queue_sync(services, workers, account)
        });
        match outcome {
            Ok(()) => return,
            Err(error) => {
                backoff.outage.failed();
                tracing::warn!(
                    ?account,
                    "watching for new mail failed, retrying in {:?}: {error:#}",
                    backoff.delay
                );
            }
        }
        if !matches!(
            stop.recv_timeout(backoff.delay),
            Err(RecvTimeoutError::Timeout)
        ) {
            return;
        }
        backoff.delay = backoff.delay.saturating_mul(2).min(timing.retry_max);
    }
}

/// A running watcher thread.
struct Watcher {
    /// Dropping it tells the thread to stop. A thread blocked in IDLE notices at the end of
    /// that IDLE.
    _stop: Sender<()>,
    thread: JoinHandle<()>,
}

/// Starts, wakes and stops the per-account worker and watcher threads.
pub struct Workers {
    services: Arc<Services>,
    /// The registry itself, handed to watchers so they can wake workers. A `Weak`
    /// reference, so watchers do not keep the registry alive.
    this: Weak<Workers>,
    /// Whether accounts get a watcher; off in tests that only exercise the queue.
    watching: bool,
    /// Whether waking starts workers; off in tests that check what a request queued (and
    /// its effect on the local copy) without a worker undoing it.
    working: bool,
    // A Mutex rather than an RwLock: waking may insert a new worker, so most accesses write.
    wakers: Mutex<HashMap<AccountId, Sender<()>>>,
    watchers: Mutex<HashMap<AccountId, Watcher>>,
}

impl Workers {
    fn build(services: Arc<Services>, watching: bool, working: bool) -> Arc<Self> {
        // `new_cyclic` hands the closure a weak reference to the `Arc` being built, so the
        // registry can refer to itself.
        Arc::new_cyclic(|this| Self {
            services,
            this: Weak::clone(this),
            watching,
            working,
            wakers: Mutex::default(),
            watchers: Mutex::default(),
        })
    }

    /// Creates an empty registry. Workers start on demand; watchers start with
    /// [`Workers::resume`] and [`Workers::account_saved`].
    pub fn new(services: Arc<Services>) -> Arc<Self> {
        Self::build(services, true, true)
    }

    /// A registry that never starts watchers, for tests of the job queue.
    #[cfg(test)]
    pub fn without_watchers(services: Arc<Services>) -> Arc<Self> {
        Self::build(services, false, true)
    }

    /// A registry that starts nothing: jobs stay queued. For tests of what requests do
    /// locally, which a worker failing to log in would otherwise undo at any moment.
    #[cfg(test)]
    pub fn idle(services: Arc<Services>) -> Arc<Self> {
        Self::build(services, false, false)
    }

    /// Makes `account`'s worker look at its queue, starting the worker if needed (also if
    /// a previous worker thread died).
    pub fn wake(&self, account: AccountId) {
        if !self.working {
            return;
        }
        let mut wakers = self.wakers.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(sender) = wakers.get(&account)
            && sender.send(()).is_ok()
        {
            return;
        }
        let sender = spawn_worker(&self.services, account);
        // Failing here means the thread did not start; `spawn_worker` already logged it.
        let _ = sender.send(());
        wakers.insert(account, sender);
    }

    /// Starts watching `account` for new mail, replacing a running watcher when `restart`
    /// is set (its login details changed).
    fn watch(&self, account: AccountId, restart: bool) {
        if !self.watching {
            return;
        }
        let mut watchers = self.watchers.lock().unwrap_or_else(PoisonError::into_inner);
        if !restart
            && watchers
                .get(&account)
                .is_some_and(|watcher| !watcher.thread.is_finished())
        {
            return;
        }
        let (stop, stopped) = mpsc::channel();
        let services = Arc::clone(&self.services);
        let workers = Weak::clone(&self.this);
        let spawned = thread::Builder::new()
            .name(format!("watch-{}", i64::from(account)))
            .spawn(move || run_watcher(&services, &workers, account, &stopped));
        match spawned {
            // Inserting drops the previous watcher's sender, which stops it.
            Ok(thread) => {
                watchers.insert(
                    account,
                    Watcher {
                        _stop: stop,
                        thread,
                    },
                );
            }
            Err(error) => tracing::error!(?account, "could not start watcher thread: {error}"),
        }
    }

    /// After an account was created or edited: (re)starts its watcher and wakes its
    /// worker for the queued check and sync.
    pub fn account_saved(&self, account: AccountId) {
        self.watch(account, true);
        self.wake(account);
    }

    /// Stops `account`'s worker after its current job, and its watcher. Its queued jobs
    /// were deleted together with the account.
    pub fn stop(&self, account: AccountId) {
        self.wakers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&account);
        self.watchers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&account);
    }

    /// At startup: queues a connection check and a sync for every account, wakes the
    /// workers (which also run jobs left over from before the restart) and starts the
    /// watchers.
    ///
    /// # Errors
    ///
    /// Returns an error if the queue cannot be written.
    pub fn resume(&self) -> anyhow::Result<()> {
        let mut conn = self.services.pool.get()?;
        let accounts: Vec<AccountId> = conn
            .prepare("SELECT id FROM accounts")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let tx = conn.transaction()?;
        for &account in &accounts {
            enqueue_check(&tx, account)?;
            enqueue(&tx, account, &Job::Sync)?;
        }
        // Sends whose job was lost go now; drafts with changes not yet copied get copied.
        let recovered = drafts::recover(&tx)?;
        for (account, draft) in recovered.queued {
            enqueue(&tx, account, &Job::Send { draft })?;
        }
        for (account, draft) in recovered.unsaved {
            enqueue(&tx, account, &Job::SaveDraft { draft })?;
        }
        tx.commit()?;
        drop(conn);
        for account in accounts {
            self.wake(account);
            self.watch(account, false);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::panic::{self, AssertUnwindSafe};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use secrecy::{ExposeSecret, SecretBox};
    use serde_json::{Value, json};

    use super::*;
    use crate::accounts::{AccountInput, AccountStatus};
    use crate::cache::PartCache;
    use crate::crypto::SecretCipher;
    use crate::db::{UserId, test_pool};
    use crate::events::EventBus;
    use crate::extract::{Readable, TextKind};
    use crate::mail::MailConnector;
    use crate::mailbox::FolderColor;
    use crate::notify::Notifier;
    use crate::remote::fake::{FakeFolder, FakeMessage, FakeStore, SharedStore};
    use crate::remote::{Flags, FolderKind, Quota, Role};
    use crate::rules::tests::add_rule;
    use crate::search::SearchIndex;
    use crate::traced::tests::logged;

    /// Accepts the password "right" and refuses anything else, without any network. Each
    /// session works on a copy of `server`, which starts with one message in the inbox.
    /// Sent mail is kept in `outbox`; with `refuse_mail` the SMTP server refuses it. While
    /// `silent` is set, IMAP logins time out.
    pub(crate) struct FakeConnector {
        server: Arc<Mutex<FakeStore>>,
        opened: Arc<AtomicUsize>,
        silent: Arc<AtomicBool>,
        outbox: Arc<Mutex<Outbox>>,
    }

    /// What the fake SMTP server received: each message's recipients and content.
    #[derive(Debug, Default)]
    pub(crate) struct Outbox {
        pub sent: Vec<(Vec<String>, String)>,
        pub refuse_mail: bool,
    }

    impl FakeConnector {
        /// Fails the way a read on a silent connection does.
        fn answer(&self) -> Result<(), MailError> {
            if self.silent.load(Ordering::SeqCst) {
                let timeout = std::io::Error::from(std::io::ErrorKind::WouldBlock);
                return Err(imap::Error::Io(timeout).into());
            }
            Ok(())
        }
    }

    impl MailConnector for FakeConnector {
        fn check(&self, credentials: &Credentials) -> Result<(), MailError> {
            self.answer()?;
            let refuse_mail = self.outbox.lock().expect("outbox lock").refuse_mail;
            if credentials.password.expose_secret() == "right" && !refuse_mail {
                Ok(())
            } else {
                Err(MailError::SmtpNoResponse)
            }
        }

        fn open_store(
            &self,
            credentials: &Credentials,
            _: Purpose,
        ) -> Result<Box<dyn MailStore>, MailError> {
            self.answer()?;
            if credentials.password.expose_secret() != "right" {
                return Err(MailError::LoginRefused("Invalid credentials".to_owned()));
            }
            self.opened.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(SharedStore(Arc::clone(&self.server))))
        }

        fn send(
            &self,
            credentials: &Credentials,
            envelope: &lettre::address::Envelope,
            message: &[u8],
        ) -> Result<(), MailError> {
            let mut outbox = self.outbox.lock().expect("outbox lock");
            if credentials.password.expose_secret() != "right" || outbox.refuse_mail {
                return Err(MailError::SmtpNoResponse);
            }
            let recipients = envelope.to().iter().map(ToString::to_string).collect();
            outbox
                .sent
                .push((recipients, String::from_utf8_lossy(message).into_owned()));
            Ok(())
        }
    }

    /// Test services, with a handle on the fake server, a count of sessions opened, a
    /// switch that makes the server stop answering, and the notices for the notifier thread.
    pub(crate) struct TestServices {
        pub services: Arc<Services>,
        pub server: Arc<Mutex<FakeStore>>,
        pub opened: Arc<AtomicUsize>,
        pub silent: Arc<AtomicBool>,
        pub notices: Receiver<Notice>,
        pub outbox: Arc<Mutex<Outbox>>,
    }

    pub(crate) fn test_services() -> TestServices {
        let server = Arc::new(Mutex::new(FakeStore::new(vec![FakeFolder {
            messages: vec![FakeMessage::text(1, "hello@x", "Hello", "Welcome")],
            ..FakeFolder::new("INBOX", Some(Role::Inbox))
        }])));
        let opened = Arc::new(AtomicUsize::new(0));
        let silent = Arc::new(AtomicBool::new(false));
        let outbox = Arc::new(Mutex::new(Outbox::default()));
        let (notifier, notices) = Notifier::new();
        let services = Arc::new(Services {
            pool: test_pool(),
            cipher: SecretCipher::new(&SecretBox::new(Box::new([9; 32]))),
            events: EventBus::default(),
            connector: Box::new(FakeConnector {
                server: Arc::clone(&server),
                opened: Arc::clone(&opened),
                silent: Arc::clone(&silent),
                outbox: Arc::clone(&outbox),
            }),
            notifier,
            cache: PartCache::temporary(1024 * 1024),
            search: SearchIndex::in_memory(),
            readable: Readable::new(&[TextKind::Pdf, TextKind::Text]),
        });
        TestServices {
            services,
            server,
            opened,
            silent,
            notices,
            outbox,
        }
    }

    impl TestServices {
        /// The notices about new mail so far. Every sync also sends one that mail may have
        /// changed.
        fn new_mail(&self) -> Vec<Notice> {
            self.notices
                .try_iter()
                .filter(|notice| matches!(notice, Notice::NewMail { .. }))
                .collect()
        }
    }

    pub(crate) fn services() -> Arc<Services> {
        test_services().services
    }

    /// Runs the queue on a new worker, which logs in afresh.
    fn drain(services: &Services, account: AccountId) -> anyhow::Result<()> {
        Worker::new(services, account).drain().map(drop)
    }

    pub(crate) fn account_with_password(
        services: &Services,
        password: &str,
    ) -> (UserId, AccountId) {
        let conn = services.pool.get().expect("connection");
        let user: UserId = conn
            .query_row(
                "INSERT INTO users (username) VALUES ('joe') RETURNING id",
                [],
                |row| row.get(0),
            )
            .expect("user inserted");
        let input: AccountInput = serde_json::from_value(json!({
            "email": "joe@example.com", "password": password,
            "imap_host": "imap.example.com", "imap_port": 993,
            "smtp_host": "smtp.example.com", "smtp_port": 465
        }))
        .expect("form deserializes");
        let account = accounts::create(&conn, &services.cipher, user, &input).expect("created");
        (user, account.id())
    }

    fn queue(services: &Services, account: AccountId, jobs: &[Job]) {
        let conn = services.pool.get().expect("connection");
        for job in jobs {
            enqueue(&conn, account, job).expect("queued");
        }
    }

    fn pending(services: &Services) -> Vec<String> {
        let conn = services.pool.get().expect("connection");
        conn.prepare("SELECT payload FROM jobs ORDER BY id")
            .expect("query prepares")
            .query_map([], |row| row.get(0))
            .expect("query runs")
            .collect::<Result<_, _>>()
            .expect("rows read")
    }

    fn status_of(services: &Services, user: UserId) -> Option<AccountStatus> {
        let conn = services.pool.get().expect("connection");
        accounts::list(&conn, user)
            .expect("listed")
            .first()
            .map(|account| account.status().clone())
    }

    fn received(tab: &Receiver<Arc<str>>) -> Vec<String> {
        tab.try_iter().map(|message| message.to_string()).collect()
    }

    #[test]
    fn passing_check_marks_account_connected_and_notifies_owner() {
        let services = services();
        let (user, account) = account_with_password(&services, "right");
        queue(&services, account, &[Job::CheckConnection]);
        let tab = services.events.subscribe(user);

        drain(&services, account).expect("queue drains");

        assert_eq!(status_of(&services, user), Some(AccountStatus::Connected));
        let events = received(&tab);
        assert!(
            events
                .iter()
                .any(|event| event.contains(r#""state":"connected""#)),
            "{events:?}"
        );
        assert_eq!(pending(&services).first(), None);
    }

    #[test]
    fn failing_check_records_the_reason() {
        let services = services();
        let (user, account) = account_with_password(&services, "wrong");
        queue(&services, account, &[Job::CheckConnection]);

        drain(&services, account).expect("queue drains");

        assert_eq!(
            status_of(&services, user),
            Some(AccountStatus::Failed {
                message: "SMTP server did not respond".to_owned()
            })
        );
    }

    #[test]
    fn a_failed_smtp_check_is_repeated_until_it_passes() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = account_with_password(services, "right");
        let run_at = || -> Vec<i64> {
            let conn = services.pool.get().expect("connection");
            conn.prepare("SELECT run_at FROM jobs")
                .expect("query prepares")
                .query_map([], |row| row.get(0))
                .expect("query runs")
                .collect::<Result<_, _>>()
                .expect("rows read")
        };
        test.outbox.lock().expect("outbox lock").refuse_mail = true;
        queue(services, account, &[Job::CheckConnection]);
        let before = sync::unix_now();

        drain(services, account).expect("queue drains");

        assert!(matches!(
            status_of(services, user),
            Some(AccountStatus::Failed { .. })
        ));
        assert_eq!(pending(services), [r#"{"kind":"check_connection"}"#]);
        assert!(run_at().iter().all(|&at| at >= before + SMTP_RECHECK));

        // Saving the account checks at once, not at the later time.
        test.outbox.lock().expect("outbox lock").refuse_mail = false;
        let conn = services.pool.get().expect("connection");
        enqueue_check(&conn, account).expect("queued");
        drop(conn);
        assert_eq!(run_at(), [0]);
        drain(services, account).expect("queue drains");

        assert_eq!(status_of(services, user), Some(AccountStatus::Connected));
        assert_eq!(pending(services).first(), None, "nothing left to check");
    }

    #[test]
    fn sync_stores_mail_and_reports_progress() {
        let services = services();
        let (user, account) = account_with_password(&services, "right");
        queue(&services, account, &[Job::Sync]);
        let tab = services.events.subscribe(user);

        drain(&services, account).expect("queue drains");

        let events = received(&tab);
        let kinds: Vec<&str> = ["sync_started", "mailbox_changed", "sync_finished"]
            .into_iter()
            .filter(|kind| events.iter().any(|event| event.contains(kind)))
            .collect();
        assert_eq!(kinds.len(), 3, "{events:?}");
        assert!(
            events.iter().any(|event| event.contains(r#""error":null"#)),
            "{events:?}"
        );
        let subject: String = services
            .pool
            .get()
            .expect("connection")
            .query_row("SELECT subject FROM messages", [], |row| row.get(0))
            .expect("message stored");
        assert_eq!(subject, "Hello");
    }

    #[test]
    fn sync_with_a_refused_login_marks_the_account_failed() {
        let services = services();
        let (user, account) = account_with_password(&services, "wrong");
        queue(&services, account, &[Job::Sync]);
        let tab = services.events.subscribe(user);

        drain(&services, account).expect("queue drains");

        assert!(matches!(
            status_of(&services, user),
            Some(AccountStatus::Failed { .. })
        ));
        let events = received(&tab);
        assert!(
            events
                .iter()
                .any(|event| event.contains("sync_finished") && event.contains("login refused")),
            "{events:?}"
        );
    }

    #[test]
    fn a_login_that_works_again_clears_the_failure() {
        let test = test_services();
        let (user, account) = account_with_password(&test.services, "right");
        let mut worker = Worker::new(&test.services, account);
        for job in [Job::Sync, Job::CheckConnection] {
            test.silent.store(true, Ordering::SeqCst);
            queue(&test.services, account, &[job]);
            worker.drain().expect("queue drains");
            assert_eq!(
                status_of(&test.services, user),
                Some(AccountStatus::Failed {
                    message: "the IMAP server did not answer a command in time".to_owned()
                })
            );

            test.silent.store(false, Ordering::SeqCst);
            queue(&test.services, account, &[Job::Sync]);
            worker.drain().expect("queue drains");
            assert_eq!(
                status_of(&test.services, user),
                Some(AccountStatus::Connected)
            );
        }
    }

    #[test]
    fn the_log_says_once_when_syncing_works_again() {
        let test = test_services();
        let (_, account) = account_with_password(&test.services, "right");
        let mut worker = Worker::new(&test.services, account);
        let mut sync = |silent: bool| {
            logged(|| {
                test.silent.store(silent, Ordering::SeqCst);
                queue(&test.services, account, &[Job::Sync]);
                worker.drain().expect("queue drains");
            })
        };

        let failing = sync(true) + &sync(true);
        let recovered = sync(false);
        let working = sync(false);

        assert_eq!(failing.matches("sync failed").count(), 2, "{failing}");
        assert!(recovered.contains("syncing works again"), "{recovered}");
        assert!(recovered.contains("failures=2"), "{recovered}");
        assert!(!working.contains("works again"), "{working}");
    }

    #[test]
    fn a_working_imap_login_does_not_hide_an_smtp_failure() {
        let test = test_services();
        let (user, account) = account_with_password(&test.services, "right");
        test.outbox.lock().expect("outbox lock").refuse_mail = true;

        let log = logged(|| {
            queue(&test.services, account, &[Job::CheckConnection, Job::Sync]);
            drain(&test.services, account).expect("queue drains");
        });

        assert_eq!(
            status_of(&test.services, user),
            Some(AccountStatus::Failed {
                message: "SMTP server did not respond".to_owned()
            })
        );
        let line = "connection check failed: SMTP server did not respond";
        assert!(log.contains(line), "{log}");
    }

    #[test]
    fn identical_waiting_jobs_are_queued_once() {
        let services = services();
        let (_, account) = account_with_password(&services, "right");

        queue(
            &services,
            account,
            &[Job::Sync, Job::CheckConnection, Job::Sync],
        );

        assert_eq!(
            pending(&services),
            [r#"{"kind":"sync"}"#, r#"{"kind":"check_connection"}"#]
        );
    }

    #[test]
    fn unreadable_jobs_are_dropped() {
        let services = services();
        let (_, account) = account_with_password(&services, "right");
        queue(&services, account, &[Job::CheckConnection]);
        services
            .pool
            .get()
            .expect("connection")
            .execute(
                "UPDATE jobs SET payload = '{\"kind\":\"from_the_future\"}'",
                [],
            )
            .expect("payload replaced");

        drain(&services, account).expect("queue drains");

        assert_eq!(pending(&services).first(), None);
    }

    #[test]
    fn resume_checks_and_syncs_every_account_in_the_background() {
        let services = services();
        let (user, account) = account_with_password(&services, "right");
        let tab = services.events.subscribe(user);
        let workers = Workers::without_watchers(Arc::clone(&services));

        workers.resume().expect("resumes");

        let mut events = Vec::new();
        while !events
            .iter()
            .any(|event: &String| event.contains("sync_finished"))
        {
            let event = tab
                .recv_timeout(Duration::from_secs(5))
                .expect("worker published an event");
            events.push(event.to_string());
        }
        assert!(
            events.iter().any(|event| event.contains("account_status")),
            "{events:?}"
        );
        workers.stop(account);
    }

    #[test]
    fn the_quota_is_read_after_each_sync_and_announced_when_it_changes() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = account_with_password(services, "right");
        let tab = services.events.subscribe(user);
        let set_quota = |used: u64| {
            test.server.lock().expect("server lock").quota = Some(Quota {
                used,
                limit: 1 << 30,
            });
        };
        let sync = || {
            queue(services, account, &[Job::Sync]);
            drain(services, account).expect("sync");
            received(&tab)
                .into_iter()
                .filter(|event| event.contains("quota_changed"))
                .collect::<Vec<_>>()
        };

        set_quota(1 << 20);
        let first = sync();
        let unchanged = sync();
        set_quota(2 << 20);
        let grown = sync();
        test.server.lock().expect("server lock").quota = None;
        let dropped = sync();

        assert_eq!(first.len(), 1, "{first:?}");
        assert!(first[0].contains(r#""quota":{"used":1048576,"limit":1073741824}"#));
        assert!(unchanged.is_empty(), "{unchanged:?}");
        assert_eq!(grown.len(), 1, "{grown:?}");
        assert!(grown[0].contains(r#""used":2097152"#));
        assert_eq!(dropped.len(), 1, "{dropped:?}");
        assert!(dropped[0].contains(r#""quota":null"#));
        let conn = services.pool.get().expect("connection");
        let listed = accounts::list(&conn, user).expect("listed");
        let shown = serde_json::to_value(&listed[0]).expect("serializes");
        assert_eq!(shown["quota"], json!(null));
    }

    #[test]
    fn new_inbox_mail_is_announced_to_tabs_and_the_notifier() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = account_with_password(services, "right");
        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("first sync");
        let tab = services.events.subscribe(user);
        {
            let mut server = test.server.lock().expect("server lock");
            let inbox = &mut server.folders[0];
            inbox.deliver(FakeMessage::text(2, "new@x", "Lunch?", "Noon"));
            let mut read = FakeMessage::text(3, "read@x", "Already read", "x");
            read.flags = Flags::SEEN;
            inbox.deliver(read);
        }

        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("second sync");

        let events = received(&tab);
        let announced: Vec<&String> = events
            .iter()
            .filter(|event| event.contains("new_mail"))
            .collect();
        assert_eq!(announced.len(), 1, "{events:?}");
        assert!(announced[0].contains("Lunch?") && !announced[0].contains("Already read"));
        let notices = test.new_mail();
        let [
            Notice::NewMail {
                arrivals, label, ..
            },
        ] = notices.as_slice()
        else {
            panic!("one new-mail notice expected: {notices:?}");
        };
        assert_eq!(label, "joe@example.com");
        assert_eq!(arrivals.len(), 1);
        assert_eq!(arrivals[0].subject, "Lunch?");
    }

    fn turn_pushes_on(services: &Services, account: AccountId) {
        let conn = services.pool.get().expect("connection");
        conn.execute(
            "INSERT INTO notifications (account_id, push, ntfy_url, ntfy_topic, ntfy_detail, \
             ntfy_open) VALUES (?1, 1, 'https://ntfy.example.com', 'mail', 'full', 'rsmail')",
            [account],
        )
        .expect("pushes on");
    }

    /// The IDs of the pushes about new mail so far.
    fn push_ids(test: &TestServices) -> Vec<Option<String>> {
        let id = |notice| match notice {
            Notice::NewMail { push, .. } => push,
            _ => None,
        };
        test.new_mail().into_iter().map(id).collect()
    }

    #[test]
    fn a_push_about_mail_that_a_rule_marks_read_stays_on_the_phone() {
        let run = |form: &Value, refuse: bool| {
            let test = test_services();
            let (_, account, _, _) = digests_arrive(&test, form);
            turn_pushes_on(&test.services, account);
            test.server.lock().expect("server lock").refuse_writes = refuse;
            drain(&test.services, account).expect("drained");
            push_ids(&test)
        };

        let unread = run(&json!({ "notify": true }), false);
        let read = run(&json!({ "notify": true, "mark_read": true }), false);
        // Announced since it stays in the inbox, where the server has it as read.
        let refused = run(&json!({ "mark_read": true }), true);

        assert!(matches!(unread.as_slice(), [Some(_)]), "{unread:?}");
        assert_eq!([read, refused], [[None], [None]]);
    }

    #[test]
    fn a_renumbered_inbox_ends_no_push() {
        let test = test_services();
        let services = &test.services;
        let (_, account) = account_with_password(services, "right");
        turn_pushes_on(services, account);
        let sync = || {
            queue(services, account, &[Job::Sync]);
            drain(services, account).expect("synced");
            let conn = services.pool.get().expect("connection");
            pushes::over(&conn, account).expect("read")
        };
        sync();
        let deliver = |uid, id| {
            let mut server = test.server.lock().expect("server lock");
            server.folders[0].deliver(FakeMessage::text(uid, id, "Lunch?", "Noon"));
        };
        deliver(2, "new@x");
        sync();
        let ids = push_ids(&test);

        test.server.lock().expect("server lock").folders[0].uid_validity = 2;
        let renumbered = sync();
        test.server.lock().expect("server lock").folders[0].messages[1].flags = Flags::SEEN;

        assert_eq!(renumbered.first(), None);
        let [Some(id)] = ids.as_slice() else {
            panic!("one push to remember expected: {ids:?}");
        };
        assert_eq!(sync(), [id.as_str()]);
    }

    #[test]
    fn new_mail_is_announced_even_when_its_push_cannot_be_remembered() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = account_with_password(services, "right");
        turn_pushes_on(services, account);
        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("first sync");
        {
            let conn = services.pool.get().expect("connection");
            conn.execute_batch("ALTER TABLE pushes RENAME TO elsewhere")
                .expect("broken");
        }
        let tab = services.events.subscribe(user);
        {
            let mut server = test.server.lock().expect("server lock");
            server.folders[0].deliver(FakeMessage::text(2, "new@x", "Lunch?", "Noon"));
        }

        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("second sync");

        assert_eq!(push_ids(&test), [None]);
        assert!(
            received(&tab)
                .iter()
                .any(|event| event.contains("new_mail"))
        );
    }

    #[test]
    fn a_push_is_over_after_the_sync_that_finds_its_mail_read_elsewhere() {
        let test = test_services();
        let services = &test.services;
        let (_, account) = account_with_password(services, "right");
        turn_pushes_on(services, account);
        let sync = || {
            queue(services, account, &[Job::Sync]);
            drain(services, account).expect("synced");
        };
        let over = || {
            let conn = services.pool.get().expect("connection");
            pushes::over(&conn, account).expect("read")
        };
        sync();
        {
            let mut server = test.server.lock().expect("server lock");
            server.folders[0].deliver(FakeMessage::text(2, "new@x", "Lunch?", "Noon"));
        }

        sync();
        let notices = test.new_mail();
        let before = over();
        {
            let mut server = test.server.lock().expect("server lock");
            server.folders[0].messages[1].flags = Flags::SEEN;
        }
        sync();

        let [Notice::NewMail { push: Some(id), .. }] = notices.as_slice() else {
            panic!("one push to remember expected: {notices:?}");
        };
        assert_eq!(before.first(), None);
        assert_eq!(over(), [id.as_str()]);
        let last = test.notices.try_iter().last();
        assert!(matches!(last, Some(Notice::MailChanged { .. })), "{last:?}");
    }

    fn first_message(services: &Services) -> MessageId {
        services
            .pool
            .get()
            .expect("connection")
            .query_row("SELECT id FROM messages ORDER BY id LIMIT 1", [], |row| {
                row.get(0)
            })
            .expect("a message")
    }

    fn mark_locally(
        services: &Services,
        user: UserId,
        message: MessageId,
        seen: bool,
    ) -> AccountId {
        let conn = services.pool.get().expect("connection");
        let change = mailbox::set_flag(&conn, user, message, MessageFlag::Seen, seen)
            .expect("marked")
            .expect("found");
        enqueue_flag(&conn, change.account, message, MessageFlag::Seen, seen).expect("queued");
        change.account
    }

    #[test]
    fn marking_read_reaches_the_server_and_the_latest_choice_wins() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = account_with_password(services, "right");
        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("first sync");
        let message = first_message(services);

        mark_locally(services, user, message, true);
        mark_locally(services, user, message, false);
        mark_locally(services, user, message, true);
        let waiting: i64 = services
            .pool
            .get()
            .expect("connection")
            .query_row("SELECT count(*) FROM jobs", [], |row| row.get(0))
            .expect("count");
        drain(services, account).expect("written");

        let server = test.server.lock().expect("server lock");
        assert_eq!(waiting, 1);
        assert_eq!(server.writes, 1);
        assert!(server.folders[0].messages[0].flags.contains(Flags::SEEN));
    }

    #[test]
    fn marking_a_folder_read_writes_once_per_folder() {
        let test = test_services();
        let services = &test.services;
        {
            let mut server = test.server.lock().expect("server lock");
            for uid in 2..=3 {
                let message_id = format!("m{uid}@x");
                server.folders[0].deliver(FakeMessage::text(uid, &message_id, "More", "Text"));
            }
        }
        let (user, account) = account_with_password(services, "right");
        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("first sync");
        {
            let conn = services.pool.get().expect("connection");
            let inbox: FolderId = conn
                .query_row("SELECT id FROM folders WHERE role = 'inbox'", [], |row| {
                    row.get(0)
                })
                .expect("inbox");
            let marked = mailbox::mark_folder_read(&conn, user, inbox)
                .expect("marked")
                .expect("found");
            enqueue_flags(&conn, account, &marked.messages, MessageFlag::Seen, true)
                .expect("queued");
        }
        let waiting = pending(services).len();
        drain(services, account).expect("written");

        let server = test.server.lock().expect("server lock");
        assert_eq!(waiting, 1);
        assert_eq!(server.writes, 1);
        assert_eq!(server.folders[0].messages.len(), 3);
        assert!(
            server.folders[0]
                .messages
                .iter()
                .all(|message| message.flags.contains(Flags::SEEN))
        );
    }

    #[test]
    fn flag_batches_hold_at_most_500_messages() {
        let test = test_services();
        let services = &test.services;
        let (_, account) = account_with_password(services, "right");
        let messages: Vec<MessageId> = (1..=1001).map(MessageId::from).collect();

        enqueue_flags(
            &services.pool.get().expect("connection"),
            account,
            &messages,
            MessageFlag::Seen,
            true,
        )
        .expect("queued");

        let sizes: Vec<usize> = pending(services)
            .iter()
            .map(
                |payload| match serde_json::from_str(payload).expect("a job") {
                    Job::SetFlags { messages, .. } => messages.len(),
                    other => panic!("a flag batch expected: {other:?}"),
                },
            )
            .collect();
        assert_eq!(sizes, [500, 500, 1]);
    }

    #[test]
    fn a_refused_write_is_undone_by_the_next_sync() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = account_with_password(services, "right");
        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("first sync");
        let message = first_message(services);
        test.server.lock().expect("server lock").refuse_writes = true;

        mark_locally(services, user, message, true);
        drain(services, account).expect("drained");

        let conn = services.pool.get().expect("connection");
        let shown = mailbox::get_message(&conn, user, message)
            .expect("read")
            .expect("found");
        let unread: u32 = conn
            .query_row(
                "SELECT unread FROM folders WHERE role = 'inbox'",
                [],
                |row| row.get(0),
            )
            .expect("count");
        assert!(
            !serde_json::to_string(&shown)
                .expect("json")
                .contains("\"seen\":true")
        );
        assert_eq!(unread, 1);
    }

    /// An account synced from a server with an inbox (one message) and an archive.
    fn synced_with_archive(test: &TestServices) -> (UserId, AccountId, FolderId, FolderId) {
        test.server
            .lock()
            .expect("server lock")
            .folders
            .push(FakeFolder::new("Archive", Some(Role::Archive)));
        let services = &test.services;
        let (user, account) = account_with_password(services, "right");
        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("first sync");
        let conn = services.pool.get().expect("connection");
        let folder = |role: &str| -> FolderId {
            conn.query_row("SELECT id FROM folders WHERE role = ?1", [role], |row| {
                row.get(0)
            })
            .expect("folder")
        };
        (user, account, folder("inbox"), folder("archive"))
    }

    /// Takes the first message out of `folder` locally and queues `job` built from its UID.
    fn relocate_locally<F>(services: &Services, user: UserId, folder: FolderId, job: F)
    where
        F: FnOnce(MessageId, u32) -> Job,
    {
        let message = first_message(services);
        let conn = services.pool.get().expect("connection");
        let unlinked = mailbox::unlink(&conn, user, message, folder)
            .expect("unlinked")
            .expect("found");
        enqueue(&conn, unlinked.account, &job(message, unlinked.uid)).expect("queued");
    }

    fn links(services: &Services, folder: FolderId) -> i64 {
        services
            .pool
            .get()
            .expect("connection")
            .query_row(
                "SELECT count(*) FROM folder_messages WHERE folder_id = ?1",
                [folder],
                |row| row.get(0),
            )
            .expect("count")
    }

    #[test]
    fn a_moved_message_is_linked_in_its_new_folder_without_downloading_it_again() {
        let test = test_services();
        let services = &test.services;
        let (user, account, inbox, archive) = synced_with_archive(&test);
        let message = first_message(services);
        let fetches_before = test.server.lock().expect("server lock").section_fetches;

        relocate_locally(services, user, inbox, |message, uid| Job::Move {
            message,
            folder: inbox,
            uid,
            to: archive,
            mark_read: false,
        });
        drain(services, account).expect("moved");

        let server = test.server.lock().expect("server lock");
        assert!(server.folders[0].messages.is_empty());
        assert_eq!(server.folders[1].messages.len(), 1);
        assert_eq!(
            server.section_fetches, fetches_before,
            "not downloaded again"
        );
        assert_eq!((links(services, inbox), links(services, archive)), (0, 1));
        assert_eq!(first_message(services), message);
    }

    #[test]
    fn a_move_marking_mail_read_sets_the_flag_before_moving_it() {
        let test = test_services();
        let services = &test.services;
        let (user, account, inbox, archive) = synced_with_archive(&test);

        relocate_locally(services, user, inbox, |message, uid| Job::Move {
            message,
            folder: inbox,
            uid,
            to: archive,
            mark_read: true,
        });
        drain(services, account).expect("moved");

        let server = test.server.lock().expect("server lock");
        assert!(server.folders[0].messages.is_empty());
        assert!(
            server.folders[1].messages[0].flags.contains(Flags::SEEN),
            "it arrives read"
        );
        let unread: u32 = services
            .pool
            .get()
            .expect("connection")
            .query_row(
                "SELECT unread FROM folders WHERE id = ?1",
                [archive],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(links(services, archive), 1);
        assert_eq!(unread, 0, "read in the local copy too, after the sync");
    }

    #[test]
    fn a_refused_move_puts_the_message_back() {
        let test = test_services();
        let services = &test.services;
        let (user, account, inbox, archive) = synced_with_archive(&test);
        test.server.lock().expect("server lock").refuse_writes = true;

        relocate_locally(services, user, inbox, |message, uid| Job::Move {
            message,
            folder: inbox,
            uid,
            to: archive,
            mark_read: false,
        });
        let taken_out = links(services, inbox);
        drain(services, account).expect("drained");

        assert_eq!(taken_out, 0);
        assert_eq!((links(services, inbox), links(services, archive)), (1, 0));
        let unread: u32 = services
            .pool
            .get()
            .expect("connection")
            .query_row("SELECT unread FROM folders WHERE id = ?1", [inbox], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(unread, 1, "flags rechecked from the server");
    }

    #[test]
    fn a_move_that_cannot_log_in_is_undone() {
        let test = test_services();
        let services = &test.services;
        let (user, account, inbox, archive) = synced_with_archive(&test);
        services
            .pool
            .get()
            .expect("connection")
            .execute("UPDATE accounts SET password_enc = X'00'", [])
            .expect("password damaged");

        relocate_locally(services, user, inbox, |message, uid| Job::Move {
            message,
            folder: inbox,
            uid,
            to: archive,
            mark_read: false,
        });
        drain(services, account).expect("drained");

        assert_eq!((links(services, inbox), links(services, archive)), (1, 0));
        assert_eq!(test.server.lock().expect("server lock").writes, 0);
    }

    #[test]
    fn a_move_to_a_folder_that_is_gone_keeps_the_message() {
        let test = test_services();
        let services = &test.services;
        let (user, account, inbox, archive) = synced_with_archive(&test);

        relocate_locally(services, user, inbox, |message, uid| Job::Move {
            message,
            folder: inbox,
            uid,
            to: archive,
            mark_read: false,
        });
        // A sync that ran first dropped the folder, which another app deleted.
        services
            .pool
            .get()
            .expect("connection")
            .execute("DELETE FROM folders WHERE id = ?1", [archive])
            .expect("folder dropped");
        drain(services, account).expect("drained");

        let server = test.server.lock().expect("server lock");
        assert_eq!(server.folders[0].messages.len(), 1, "never deleted");
        assert_eq!(server.writes, 0);
        assert_eq!(links(services, inbox), 1, "back where it was");
    }

    #[test]
    fn a_move_cut_short_by_a_restart_runs_again() {
        let test = test_services();
        let services = &test.services;
        let (user, account, inbox, archive) = synced_with_archive(&test);
        let job = Job::Move {
            message: first_message(services),
            folder: inbox,
            uid: 1,
            to: archive,
            mark_read: false,
        };
        let payload = serde_json::to_string(&job).expect("serializes");
        test.server.lock().expect("server lock").crash_writes = true;

        relocate_locally(services, user, inbox, |_, _| job);
        // A panic in the middle of the move stands for rsmail being stopped there.
        let crashed = panic::catch_unwind(AssertUnwindSafe(|| drain(services, account)));
        let after_crash = pending(services);
        test.server.clear_poison();
        test.server.lock().expect("server lock").crash_writes = false;
        drain(services, account).expect("moved");

        assert!(crashed.is_err());
        assert!(after_crash.contains(&payload), "still to do");
        assert_eq!((links(services, inbox), links(services, archive)), (0, 1));
        assert_eq!(pending(services).first(), None, "and done once");
    }

    /// Syncs an account with a rule that files "Digest" mail in the archive, then delivers
    /// two such messages and syncs again, which queues their move.
    fn digests_arrive(
        test: &TestServices,
        form: &Value,
    ) -> (UserId, AccountId, FolderId, FolderId) {
        let (user, account, inbox, archive) = synced_with_archive(test);
        let services = &test.services;
        let mut form = form.clone();
        form["conditions"] = json!([{ "field": "subject", "how": "contains", "text": "digest" }]);
        add_rule(
            &services.pool.get().expect("connection"),
            account,
            "Archive",
            &form,
        );
        {
            let mut server = test.server.lock().expect("server lock");
            for uid in [2, 3] {
                let id = format!("{uid}@x");
                server.folders[0].deliver(FakeMessage::text(uid, &id, "Weekly digest", "x"));
            }
        }
        queue(services, account, &[Job::Sync]);
        (user, account, inbox, archive)
    }

    #[test]
    fn mail_a_rule_matches_moves_on_the_server_in_one_go_and_quietly() {
        let test = test_services();
        let services = &test.services;
        let (user, account, inbox, archive) = digests_arrive(&test, &json!({ "mark_read": true }));
        let tab = services.events.subscribe(user);

        drain(services, account).expect("filed");

        let server = test.server.lock().expect("server lock");
        assert_eq!(server.folders[0].messages.len(), 1);
        assert_eq!(server.folders[1].messages.len(), 2);
        assert!(
            server.folders[1]
                .messages
                .iter()
                .all(|message| message.flags.contains(Flags::SEEN))
        );
        assert_eq!(server.writes, 2, "one to mark both read, one to move both");
        assert_eq!((links(services, inbox), links(services, archive)), (1, 2));
        assert!(
            !received(&tab)
                .iter()
                .any(|event| event.contains("new_mail"))
        );
        assert_eq!(test.new_mail().len(), 0);
        assert_eq!(pending(services).first(), None);
    }

    #[test]
    fn a_rule_that_notifies_announces_its_mail_once() {
        let test = test_services();
        let services = &test.services;
        let (_, account, inbox, _) = digests_arrive(&test, &json!({ "notify": true }));
        test.server.lock().expect("server lock").refuse_writes = true;

        drain(services, account).expect("drained");

        assert_eq!(links(services, inbox), 3, "refused, so back in the inbox");
        assert_eq!(test.new_mail().len(), 1);
    }

    #[test]
    fn mail_a_rule_could_not_move_shows_in_the_inbox_and_is_announced() {
        let test = test_services();
        let services = &test.services;
        let (user, account, inbox, archive) = digests_arrive(&test, &json!({}));
        test.server.lock().expect("server lock").refuse_writes = true;
        let tab = services.events.subscribe(user);

        drain(services, account).expect("drained");

        assert_eq!((links(services, inbox), links(services, archive)), (3, 0));
        let announced = received(&tab)
            .iter()
            .filter(|event| event.contains("new_mail"))
            .count();
        assert_eq!(announced, 1);
        let notices = test.new_mail();
        let [Notice::NewMail { arrivals, .. }] = notices.as_slice() else {
            panic!("one new-mail notice expected: {notices:?}");
        };
        assert_eq!(arrivals.len(), 2);
        assert_eq!(pending(services).first(), None, "not tried over and over");
    }

    #[test]
    fn deleting_for_good_removes_the_message_everywhere() {
        let test = test_services();
        let services = &test.services;
        let (user, account, inbox, _) = synced_with_archive(&test);

        relocate_locally(services, user, inbox, |message, uid| Job::Delete {
            message,
            folder: inbox,
            uid,
        });
        drain(services, account).expect("deleted");

        let messages: i64 = services
            .pool
            .get()
            .expect("connection")
            .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
            .expect("count");
        assert!(
            test.server.lock().expect("server lock").folders[0]
                .messages
                .is_empty()
        );
        assert_eq!(messages, 0);
    }

    /// An account synced with a Trash of two messages; the user, account and Trash.
    fn synced_with_trash(test: &TestServices) -> (UserId, AccountId, FolderId) {
        let mut trash = FakeFolder::new("Trash", Some(Role::Trash));
        trash.deliver(FakeMessage::text(1, "old@x", "Old news", "x"));
        trash.deliver(FakeMessage::text(2, "older@x", "Older news", "y"));
        test.server.lock().expect("server lock").folders.push(trash);
        let services = &test.services;
        let (user, account) = account_with_password(services, "right");
        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("first sync");
        let trash = services
            .pool
            .get()
            .expect("connection")
            .query_row("SELECT id FROM folders WHERE role = 'trash'", [], |row| {
                row.get(0)
            })
            .expect("Trash");
        (user, account, trash)
    }

    /// Empties `folder` locally and queues its jobs, as the request does.
    fn empty_locally(services: &Services, user: UserId, folder: FolderId) -> Vec<MessageId> {
        let conn = services.pool.get().expect("connection");
        let emptied = mailbox::empty_folder(&conn, user, folder)
            .expect("emptied")
            .expect("Trash");
        enqueue_empty(&conn, emptied.account, folder, &emptied.messages).expect("queued");
        emptied.messages.iter().map(|(id, _)| *id).collect()
    }

    #[test]
    fn emptying_trash_deletes_what_it_held_for_good_and_nothing_else() {
        let test = test_services();
        let services = &test.services;
        let (user, account, trash) = synced_with_trash(&test);

        let emptied = empty_locally(services, user, trash);
        // Deleted in another app after the click: it is not what the user emptied.
        test.server.lock().expect("server lock").folders[1].deliver(FakeMessage::text(
            3,
            "new@x",
            "Just deleted",
            "z",
        ));
        drain(services, account).expect("emptied");

        let left: Vec<u32> = test.server.lock().expect("server lock").folders[1]
            .messages
            .iter()
            .map(|message| message.uid)
            .collect();
        let rows: i64 = services
            .pool
            .get()
            .expect("connection")
            .query_row(
                "SELECT count(*) FROM messages WHERE id IN (?1, ?2)",
                params![emptied[0], emptied[1]],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(emptied.len(), 2);
        assert_eq!(left, [3]);
        assert_eq!(rows, 0, "the deleted messages are forgotten");
    }

    #[test]
    fn a_refused_empty_puts_the_messages_back() {
        let test = test_services();
        let services = &test.services;
        let (user, account, trash) = synced_with_trash(&test);
        test.server.lock().expect("server lock").refuse_writes = true;

        empty_locally(services, user, trash);
        let taken_out = links(services, trash);
        drain(services, account).expect("drained");

        assert_eq!(taken_out, 0);
        assert_eq!(links(services, trash), 2);
        assert_eq!(
            test.server.lock().expect("server lock").folders[1]
                .messages
                .len(),
            2
        );
    }

    #[test]
    fn a_worker_reuses_its_session_until_a_check_follows_a_save() {
        let test = test_services();
        let (_, account) = account_with_password(&test.services, "right");
        let mut worker = Worker::new(&test.services, account);

        for _ in 0..2 {
            queue(&test.services, account, &[Job::Sync]);
            worker.drain().expect("sync");
        }
        let after_syncs = test.opened.load(Ordering::SeqCst);
        queue(&test.services, account, &[Job::CheckConnection, Job::Sync]);
        worker.drain().expect("check and sync");

        assert_eq!(after_syncs, 1);
        assert_eq!(test.opened.load(Ordering::SeqCst), 2);
    }

    const FAST: Timing = Timing {
        idle: Duration::from_millis(10),
        poll: Duration::from_millis(10),
        retry_min: Duration::from_millis(10),
        retry_max: Duration::from_millis(20),
    };

    #[test]
    fn the_watcher_syncs_on_changes_and_falls_back_to_polling() {
        let test = test_services();
        test.server.lock().expect("server lock").idle = vec![Change::Changed, Change::TimedOut];
        let (_, account) = account_with_password(&test.services, "right");
        let (_stop, stopped) = mpsc::channel::<()>();
        let mut backoff = Backoff::new(Duration::from_secs(60));
        backoff.outage.failed();
        let mut requests = 0;

        let log = logged(|| {
            watch(
                &test.services,
                account,
                &FAST,
                &stopped,
                &mut backoff,
                || {
                    requests += 1;
                    // After connect, Changed, TimedOut and one poll: the watcher is not wanted.
                    Ok(requests < 4)
                },
            )
            .expect("ends without error");
        });

        assert_eq!(requests, 4);
        assert_eq!(backoff.delay, FAST.retry_min);
        assert!(log.contains("watching for new mail works again"), "{log}");
    }

    #[test]
    fn a_refused_login_ends_the_watcher_without_retrying() {
        let test = test_services();
        let (_, account) = account_with_password(&test.services, "wrong");
        let (_stop, stopped) = mpsc::channel::<()>();
        let mut backoff = Backoff::new(FAST.retry_min);
        let mut requests = 0;

        let outcome = watch(
            &test.services,
            account,
            &FAST,
            &stopped,
            &mut backoff,
            || {
                requests += 1;
                Ok(true)
            },
        );

        assert!(outcome.is_ok());
        assert_eq!(requests, 0);
    }

    /// An account synced with one message: HTML showing an image, and a PDF attachment.
    fn synced_with_attachments(test: &TestServices) -> (UserId, AccountId, MessageId) {
        test.server.lock().expect("server lock").folders[0].messages =
            vec![FakeMessage::with_image_and_pdf(1, "logo@x")];
        let services = &test.services;
        let (user, account) = account_with_password(services, "right");
        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("first sync");
        (user, account, first_message(services))
    }

    /// The parts of `message`: section, inline, cache key.
    fn parts_of(services: &Services, message: MessageId) -> Vec<(String, bool, Option<String>)> {
        services
            .pool
            .get()
            .expect("connection")
            .prepare("SELECT section, inline, cache_key FROM attachments WHERE message_id = ?1 ORDER BY section")
            .expect("query")
            .query_map([message], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("parts")
    }

    #[test]
    fn an_image_the_html_shows_is_not_listed_as_a_file() {
        let test = test_services();
        let (_, _, message) = synced_with_attachments(&test);

        let parts = parts_of(&test.services, message);

        assert_eq!(
            parts,
            [("2".to_owned(), true, None), ("3".to_owned(), false, None)]
        );
    }

    #[test]
    fn requested_parts_are_downloaded_decoded_into_the_cache() {
        let test = test_services();
        let services = &test.services;
        let (user, account, message) = synced_with_attachments(&test);
        let tab = services.events.subscribe(user);
        let sections = vec!["2".to_owned(), "3".to_owned()];

        queue(
            services,
            account,
            &[Job::FetchParts {
                message,
                sections: sections.clone(),
            }],
        );
        drain(services, account).expect("downloaded");

        let parts = parts_of(services, message);
        let keys: Vec<String> = parts.into_iter().filter_map(|(_, _, key)| key).collect();
        assert_eq!(keys.len(), 2);
        assert_eq!(services.cache.read(&keys[0]).expect("image"), b"\x89PNG");
        assert_eq!(services.cache.read(&keys[1]).expect("pdf"), b"%PDF-1");
        let events = received(&tab);
        assert!(
            events
                .iter()
                .any(|event| event.contains(r#""type":"parts_ready""#)
                    && event.contains(r#""sections":["2","3"]"#)
                    && event.contains(r#""error":null"#)),
            "{events:?}"
        );

        // Asked again: nothing is downloaded twice.
        let fetches = test.server.lock().expect("server lock").section_fetches;
        queue(services, account, &[Job::FetchParts { message, sections }]);
        drain(services, account).expect("nothing to do");
        assert_eq!(
            test.server.lock().expect("server lock").section_fetches,
            fetches
        );
    }

    /// The whole header block kept for `message`, if any.
    fn kept_headers(services: &Services, user: UserId, message: MessageId) -> Option<Vec<u8>> {
        mailbox::headers(&services.pool.get().expect("connection"), user, message)
            .expect("read")
            .expect("the user's message")
            .raw
    }

    #[test]
    fn a_message_s_whole_header_is_downloaded_when_asked_for() {
        let test = test_services();
        let services = &test.services;
        let (user, account, message) = synced_with_attachments(&test);
        let tab = services.events.subscribe(user);
        let before = kept_headers(services, user, message);

        queue(services, account, &[Job::FetchHeaders { message }]);
        drain(services, account).expect("downloaded");

        let raw =
            String::from_utf8(kept_headers(services, user, message).expect("kept")).expect("text");
        assert_eq!(before, None);
        assert!(raw.contains("Subject: Logo and report"), "{raw}");
        let events = received(&tab);
        assert!(
            events
                .iter()
                .any(|event| event.contains(r#""type":"headers_ready""#)
                    && event.contains(r#""error":null"#)),
            "{events:?}"
        );
    }

    /// A synced inbox with one list message, whose header holds `fields`.
    fn synced_list_message(test: &TestServices, fields: &str) -> (UserId, AccountId, MessageId) {
        let mut newsletter = FakeMessage::text(1, "news@x", "News", "Winter hikes");
        newsletter.header = format!("{fields}{}", newsletter.header);
        test.server.lock().expect("server lock").folders[0].messages = vec![newsletter];
        let services = &test.services;
        let (user, account) = account_with_password(services, "right");
        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("first sync");
        (user, account, first_message(services))
    }

    /// When the reader says the account last asked the message's sender to unsubscribe.
    fn unsubscribed_at(services: &Services, user: UserId, message: MessageId) -> Value {
        let view = mailbox::get_message(&services.pool.get().expect("connection"), user, message)
            .expect("read")
            .expect("the user's message");
        serde_json::to_value(view).expect("serializable")["unsubscribed_at"].clone()
    }

    #[test]
    fn a_list_that_asks_for_mail_is_sent_one() {
        let test = test_services();
        let services = &test.services;
        let (user, account, message) = synced_list_message(
            &test,
            "List-Unsubscribe: <mailto:leave@list.example?subject=stop%20please>\r\n",
        );
        let tab = services.events.subscribe(user);

        queue(services, account, &[Job::Unsubscribe { message }]);
        drain(services, account).expect("unsubscribed");

        let outbox = test.outbox.lock().expect("outbox lock");
        let [(recipients, mail)] = outbox.sent.as_slice() else {
            panic!("one mail sent: {:?}", outbox.sent);
        };
        assert_eq!(recipients, &["leave@list.example"]);
        assert!(mail.contains("Subject: stop please"), "{mail}");
        assert!(mail.contains("From: joe@example.com"), "{mail}");
        drop(outbox);
        let events = received(&tab);
        assert!(
            events
                .iter()
                .any(|event| event.contains(r#""type":"unsubscribe_result""#)
                    && event.contains(r#""error":null"#)),
            "{events:?}"
        );
        assert!(unsubscribed_at(services, user, message).is_i64());
    }

    #[test]
    fn a_one_click_request_to_a_local_host_is_not_made() {
        let test = test_services();
        let services = &test.services;
        let (user, account, message) = synced_list_message(
            &test,
            "List-Unsubscribe: <https://127.0.0.1/u>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n",
        );
        let tab = services.events.subscribe(user);

        queue(services, account, &[Job::Unsubscribe { message }]);
        drain(services, account).expect("the queue goes on");

        let events = received(&tab);
        assert!(
            events
                .iter()
                .any(|event| event.contains(r#""type":"unsubscribe_result""#)
                    && event.contains("not on the public internet")),
            "{events:?}"
        );
        assert_eq!(test.outbox.lock().expect("outbox lock").sent.first(), None);
        assert_eq!(unsubscribed_at(services, user, message), Value::Null);
    }

    #[test]
    fn a_list_that_only_has_a_page_is_not_unsubscribed_here() {
        let test = test_services();
        let services = &test.services;
        let (user, account, message) =
            synced_list_message(&test, "List-Unsubscribe: <https://list.example/u>\r\n");
        let tab = services.events.subscribe(user);

        queue(services, account, &[Job::Unsubscribe { message }]);
        drain(services, account).expect("the queue goes on");

        let events = received(&tab);
        assert!(
            events
                .iter()
                .any(|event| event.contains(r#""type":"unsubscribe_result""#)
                    && event.contains("no way for rsmail")),
            "{events:?}"
        );
        assert_eq!(unsubscribed_at(services, user, message), Value::Null);
    }

    #[test]
    fn a_header_download_that_fails_says_why() {
        let test = test_services();
        let services = &test.services;
        let (user, account, message) = synced_with_attachments(&test);
        test.server.lock().expect("server lock").folders[0]
            .messages
            .clear();
        let tab = services.events.subscribe(user);

        queue(services, account, &[Job::FetchHeaders { message }]);
        drain(services, account).expect("the queue goes on");

        let events = received(&tab);
        assert!(
            events
                .iter()
                .any(|event| event.contains(r#""type":"headers_ready""#)
                    && event.contains("no longer on the server")),
            "{events:?}"
        );
        assert_eq!(kept_headers(services, user, message), None);
    }

    #[test]
    fn a_download_that_fails_says_why() {
        let test = test_services();
        let services = &test.services;
        let (user, account, message) = synced_with_attachments(&test);
        test.server.lock().expect("server lock").folders[0]
            .messages
            .clear();
        let tab = services.events.subscribe(user);

        queue(
            services,
            account,
            &[Job::FetchParts {
                message,
                sections: vec!["3".to_owned()],
            }],
        );
        drain(services, account).expect("the queue goes on");

        let events = received(&tab);
        assert!(
            events
                .iter()
                .any(|event| event.contains(r#""type":"parts_ready""#)
                    && event.contains("no longer on the server")),
            "{events:?}"
        );
        assert_eq!(parts_of(services, message)[1].2, None);
    }

    #[test]
    fn a_message_stored_before_content_ids_were_kept_is_read_again() {
        let test = test_services();
        let services = &test.services;
        let (user, account, message) = synced_with_attachments(&test);
        // As migration 5 leaves a message stored by an older version.
        services
            .pool
            .get()
            .expect("connection")
            .execute_batch(
                "UPDATE messages SET refresh = 1, html_body = '<p>Our logo:</p><img alt=\"logo\">';
                 UPDATE attachments SET inline = 0, content_id = NULL;",
            )
            .expect("aged");
        let tab = services.events.subscribe(user);

        queue(services, account, &[Job::Refresh { message }]);
        drain(services, account).expect("read again");

        let conn = services.pool.get().expect("connection");
        let (html, refresh, files): (String, bool, bool) = conn
            .query_row(
                "SELECT html_body, refresh, has_attachments FROM messages WHERE id = ?1",
                [message],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("message");
        assert!(html.contains("cid:logo@x"), "{html}");
        assert!(!refresh && files);
        drop(conn);
        assert_eq!(parts_of(services, message)[0], ("2".to_owned(), true, None));
        let events = received(&tab);
        assert!(
            events
                .iter()
                .any(|event| event.contains(r#""type":"message_changed""#)),
            "{events:?}"
        );
    }

    /// A synced account whose server also has Sent and Drafts folders.
    fn synced_with_sent_and_drafts(test: &TestServices) -> (UserId, AccountId) {
        {
            let mut server = test.server.lock().expect("server lock");
            server
                .folders
                .push(FakeFolder::new("Sent", Some(Role::Sent)));
            server
                .folders
                .push(FakeFolder::new("Drafts", Some(Role::Drafts)));
        }
        let services = &test.services;
        let (user, account) = account_with_password(services, "right");
        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("first sync");
        (user, account)
    }

    /// Starts a draft (a reply to the first message, or a new one) with `to` and `body`.
    fn draft(
        services: &Services,
        user: UserId,
        account: AccountId,
        reply: bool,
        to: &str,
        body: &str,
    ) -> DraftId {
        let message = reply.then(|| first_message(services));
        let conn = services.pool.get().expect("connection");
        let input = drafts::NewDraft {
            account,
            kind: if reply {
                drafts::Kind::Reply
            } else {
                drafts::Kind::New
            },
            message,
            date_text: String::new(),
            to: String::new(),
            cc: String::new(),
            bcc: String::new(),
            subject: "Lunch".to_owned(),
            body: String::new(),
        };
        let draft = drafts::create(&conn, user, &input, sync::unix_now()).expect("created");
        let typed: drafts::DraftInput =
            serde_json::from_value(json!({ "to": to, "subject": "Re: Hello", "body": body }))
                .expect("input");
        drafts::update(&conn, user, draft.id(), &typed, sync::unix_now()).expect("saved");
        draft.id()
    }

    fn queue_send(services: &Services, user: UserId, draft: DraftId) {
        let conn = services.pool.get().expect("connection");
        let account = drafts::queue_send(&conn, user, draft).expect("queued");
        enqueue(&conn, account, &Job::Send { draft }).expect("send queued");
    }

    fn folder_messages(test: &TestServices, name: &str) -> Vec<FakeMessage> {
        let server = test.server.lock().expect("server lock");
        server
            .folders
            .iter()
            .find(|folder| folder.name == name)
            .map_or_default(|folder| folder.messages.clone())
    }

    #[test]
    fn a_sent_reply_goes_out_lands_in_sent_and_marks_the_original() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = synced_with_sent_and_drafts(&test);
        let tab = services.events.subscribe(user);
        let id = draft(
            services,
            user,
            account,
            true,
            "Ann <ann@example.com>",
            "Sure!",
        );

        queue_send(services, user, id);
        drain(services, account).expect("sent");

        let outbox = test.outbox.lock().expect("outbox lock");
        let [(recipients, message)] = outbox.sent.as_slice() else {
            panic!("one message sent: {:?}", outbox.sent);
        };
        assert_eq!(recipients, &["ann@example.com"]);
        assert!(message.contains("In-Reply-To: <hello@x>"), "{message}");
        assert!(message.contains("Sure!"), "{message}");
        drop(outbox);
        let sent = folder_messages(&test, "Sent");
        assert_eq!(sent.len(), 1);
        assert!(sent[0].flags.contains(Flags::SEEN));
        let inbox = folder_messages(&test, "INBOX");
        assert!(
            inbox[0].flags.contains(Flags::ANSWERED),
            "{:?}",
            inbox[0].flags
        );
        let conn = services.pool.get().expect("connection");
        assert!(drafts::get(&conn, user, id).expect("read").is_none());
        let sent_locally: i64 = conn
            .query_row(
                "SELECT count(*) FROM folder_messages fm JOIN folders f ON f.id = fm.folder_id \
                 WHERE f.role = 'sent'",
                [],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(sent_locally, 1, "the sync after the send stored the copy");
        let events = received(&tab);
        assert!(
            events
                .iter()
                .any(|event| event.contains(r#""type":"send_result""#)
                    && event.contains(r#""error":null"#)),
            "{events:?}"
        );
    }

    #[test]
    fn a_refused_send_gives_the_draft_back_with_the_reason() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = synced_with_sent_and_drafts(&test);
        test.outbox.lock().expect("outbox lock").refuse_mail = true;
        let tab = services.events.subscribe(user);
        let id = draft(services, user, account, false, "ann@example.com", "Hi");

        queue_send(services, user, id);
        let _ = drain(services, account);

        let conn = services.pool.get().expect("connection");
        let pending = drafts::pending(&conn, id)
            .expect("read")
            .expect("still there");
        assert_eq!(pending.state, "editing");
        assert!(folder_messages(&test, "Sent").is_empty());
        let view = serde_json::to_value(drafts::get(&conn, user, id).expect("read")).expect("json");
        assert_eq!(view["error"], "SMTP server did not respond");
        let events = received(&tab);
        assert!(
            events
                .iter()
                .any(|event| event.contains("SMTP server did not respond")),
            "{events:?}"
        );
    }

    #[test]
    fn a_send_taken_back_in_its_undo_window_never_goes_out() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = synced_with_sent_and_drafts(&test);
        let id = draft(services, user, account, false, "ann@example.com", "Hi");
        {
            let conn = services.pool.get().expect("connection");
            drafts::queue_send(&conn, user, id).expect("queued");
            enqueue_at(
                &conn,
                account,
                &Job::Send { draft: id },
                sync::unix_now().saturating_add(10),
            )
            .expect("send queued");
            let due = next_due(&conn, account, sync::unix_now())
                .expect("read")
                .expect("waiting");
            assert!(due > Duration::from_secs(8), "{due:?}");
        }

        drain(services, account).expect("nothing due yet");
        assert_eq!(pending(services).len(), 1, "the send still waits");
        let conn = services.pool.get().expect("connection");
        drafts::undo_send(&conn, user, id).expect("undone");
        assert!(cancel(&conn, account, &Job::Send { draft: id }).expect("cancelled"));
        drop(conn);
        drain(services, account).expect("nothing to do");

        assert_eq!(test.outbox.lock().expect("outbox lock").sent.first(), None);
    }

    #[test]
    fn a_draft_copy_replaces_the_last_and_goes_when_discarded() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = synced_with_sent_and_drafts(&test);
        let id = draft(
            services,
            user,
            account,
            false,
            "ann@example.com, half",
            "First",
        );

        queue(services, account, &[Job::SaveDraft { draft: id }]);
        drain(services, account).expect("copied");
        let first = folder_messages(&test, "Drafts");
        assert_eq!(first.len(), 1);
        assert!(first[0].flags.contains(Flags::DRAFT));
        assert!(
            first[0].header.contains("To: ann@example.com"),
            "{}",
            first[0].header
        );

        let conn = services.pool.get().expect("connection");
        let typed: drafts::DraftInput =
            serde_json::from_value(json!({ "to": "ann@example.com", "body": "Second" }))
                .expect("input");
        drafts::update(&conn, user, id, &typed, sync::unix_now()).expect("saved");
        drop(conn);
        queue(services, account, &[Job::SaveDraft { draft: id }]);
        drain(services, account).expect("copied again");
        let second = folder_messages(&test, "Drafts");
        assert_eq!(second.len(), 1, "the first copy is gone");
        assert!(second[0].parts[0].1.ends_with(b"--\r\n"));
        assert_ne!(first[0].header, second[0].header);

        let conn = services.pool.get().expect("connection");
        let (_, saved_id) = drafts::delete(&conn, user, id).expect("discarded");
        enqueue(
            &conn,
            account,
            &Job::DeleteDraftCopy {
                message_id: saved_id.expect("copied"),
            },
        )
        .expect("queued");
        drop(conn);
        drain(services, account).expect("deleted");
        assert!(folder_messages(&test, "Drafts").is_empty());
    }

    /// The text read from `message`'s attachments: section, text.
    fn attachment_texts(services: &Services, message: MessageId) -> Vec<(String, Option<String>)> {
        services
            .pool
            .get()
            .expect("connection")
            .prepare("SELECT section, text FROM attachments WHERE message_id = ?1 ORDER BY section")
            .expect("query")
            .query_map([message], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("texts")
    }

    #[test]
    fn the_text_of_attachments_is_read_after_a_sync_and_found_by_search() {
        use base64::Engine as _;

        let test = test_services();
        let services = &test.services;
        let mut message = FakeMessage::with_image_and_pdf(1, "logo@x");
        // A real PDF for part 3, and a calendar invitation sent as "a file".
        let pdf = base64::engine::general_purpose::STANDARD
            .encode(include_bytes!("../tests/fixtures/survey.pdf"));
        message.parts[2].1 = pdf.into_bytes();
        let invite = message.parts[2].0.clone();
        message.parts.push((
            crate::remote::Part {
                section: Section::Part(vec![4]),
                mime_type: "application/octet-stream".to_owned(),
                encoding: "7bit".to_owned(),
                filename: Some("invite.ics".to_owned()),
                ..invite
            },
            b"BEGIN:VEVENT\r\nSUMMARY:Harbour offsite\r\nEND:VEVENT\r\n".to_vec(),
        ));
        test.server.lock().expect("server lock").folders[0].messages = vec![message];
        let (user, account) = account_with_password(services, "right");
        let tab = services.events.subscribe(user);

        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("synced, then read");
        crate::search::index_now(services);
        assert!(
            reading_shown(&tab).is_empty(),
            "one batch is too short to show"
        );

        let message = first_message(services);
        let texts = attachment_texts(services, message);
        let inbox: FolderId = services
            .pool
            .get()
            .expect("connection")
            .query_row("SELECT id FROM folders WHERE role = 'inbox'", [], |row| {
                row.get(0)
            })
            .expect("the inbox");
        let found = services
            .search
            .search(
                &crate::search::SearchText::parse("harbour elevation "),
                &[inbox],
                0,
                sync::unix_now(),
            )
            .expect("searched");
        assert_eq!(texts[0], ("2".to_owned(), None), "an image has no text");
        assert!(
            texts[1]
                .1
                .as_deref()
                .is_some_and(|text| text.contains("elevation survey")),
            "{texts:?}"
        );
        assert_eq!(
            texts[2],
            ("4".to_owned(), Some("Harbour offsite".to_owned()))
        );
        assert_eq!(found.newest, [i64::from(message)]);
        assert!(pending(services).is_empty(), "nothing left to read");

        let conn = services.pool.get().expect("connection");
        conn.execute(
            "UPDATE attachments SET text = NULL, text_read_at = NULL",
            [],
        )
        .expect("reset");
        let waiting = extract::to_read(&conn, account, &services.readable, 10).expect("read");
        conn.execute("UPDATE folders SET role = 'junk' WHERE role = 'inbox'", [])
            .expect("moved");
        let in_junk = extract::to_read(&conn, account, &services.readable, 10).expect("read");
        assert_eq!(
            waiting.len(),
            2,
            "the PDF and the invitation, not the image"
        );
        assert!(in_junk.is_empty(), "mail only in Junk waits");
    }

    /// The `left` of each reading-attachments event `tab` received.
    fn reading_shown(tab: &std::sync::mpsc::Receiver<std::sync::Arc<str>>) -> Vec<u64> {
        tab.try_iter()
            .filter_map(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
            .filter(|event| event["type"] == "reading_attachments")
            .filter_map(|event| event["left"].as_u64())
            .collect()
    }

    #[test]
    fn reading_that_takes_several_batches_shows_until_it_stops() {
        let test = test_services();
        let services = &test.services;
        let mut message = FakeMessage::with_image_and_pdf(1, "logo@x");
        let pdf = message.parts[2].0.clone();
        // With the PDF, two more to read than a batch holds.
        let last = u32::try_from(extract::BATCH).expect("small") + 4;
        for number in 4..=last {
            message.parts.push((
                crate::remote::Part {
                    section: Section::Part(vec![number]),
                    mime_type: "text/plain".to_owned(),
                    encoding: "7bit".to_owned(),
                    filename: Some(format!("notes-{number}.txt")),
                    ..pdf.clone()
                },
                format!("Notes number {number}\r\n").into_bytes(),
            ));
        }
        test.server.lock().expect("server lock").folders[0].messages = vec![message];
        let (user, account) = account_with_password(services, "right");
        let tab = services.events.subscribe(user);

        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("synced, then read");

        let left = u64::try_from(extract::BATCH).expect("small") + 2;
        assert_eq!(reading_shown(&tab), [left, 2, 0]);
        assert!(pending(services).is_empty(), "nothing left to read");
    }

    #[test]
    fn a_spent_allowance_waits_a_day_from_its_first_download() {
        let test = test_services();
        let services = &test.services;
        let (_, account, message) = synced_with_attachments(&test);
        let now = sync::unix_now();
        let conn = services.pool.get().expect("connection");
        // The PDF read after the sync took the whole day's allowance an hour ago, and a
        // text file has come since.
        conn.execute(
            "UPDATE attachments SET size = ?1, text_read_at = ?2 WHERE section = '3'",
            params![
                i64::try_from(extract::DAILY_BYTES).expect("fits"),
                now - 3600
            ],
        )
        .expect("spent");
        conn.execute(
            "INSERT INTO attachments (message_id, section, filename, mime_type, size) \
             VALUES (?1, '4', 'notes.txt', 'text/plain', 10)",
            [message],
        )
        .expect("added");
        drop(conn);

        queue(services, account, &[Job::ReadAttachments]);
        drain(services, account).expect("ran");

        let notes = attachment_texts(services, message)[2].clone();
        let conn = services.pool.get().expect("connection");
        let waiting: Vec<(String, i64)> = conn
            .prepare("SELECT payload, run_at FROM jobs")
            .expect("query")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("jobs");
        assert_eq!(
            waiting,
            [(
                r#"{"kind":"read_attachments"}"#.to_owned(),
                now - 3600 + extract::DAY
            )]
        );
        assert_eq!(notes, ("4".to_owned(), None), "not read yet");
    }

    /// An account synced from a server with an inbox, a Trash and the folders "Bills" (two
    /// messages, one in the inbox too) and "Bills/2025" (one), with a rule that files mail
    /// in "Bills".
    fn synced_with_bills(test: &TestServices) -> (UserId, AccountId) {
        {
            let mut server = test.server.lock().expect("server lock");
            server
                .folders
                .push(FakeFolder::new("Trash", Some(Role::Trash)));
            server.folders.push(FakeFolder {
                messages: vec![
                    FakeMessage::text(3, "hello@x", "Hello", "Welcome"),
                    FakeMessage::text(8, "bill@x", "Bill", "Pay"),
                ],
                ..FakeFolder::new("Bills", None)
            });
            server.folders.push(FakeFolder {
                messages: vec![FakeMessage::text(1, "old@x", "Old bill", "Paid")],
                ..FakeFolder::new("Bills/2025", None)
            });
        }
        let services = &test.services;
        let (user, account) = account_with_password(services, "right");
        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("first sync");
        let form = json!({
            "conditions": [{ "field": "subject", "how": "contains", "text": "bill" }]
        });
        add_rule(
            &services.pool.get().expect("connection"),
            account,
            "Bills",
            &form,
        );
        (user, account)
    }

    fn folder_named(services: &Services, name: &str) -> Option<FolderId> {
        let conn = services.pool.get().expect("connection");
        conn.query_row("SELECT id FROM folders WHERE name = ?1", [name], |row| {
            row.get(0)
        })
        .optional()
        .expect("looked up")
    }

    fn create_job(parent: Option<FolderId>, name: &str) -> Job {
        Job::CreateFolder {
            parent,
            name: name.to_owned(),
            request: name.to_lowercase(),
        }
    }

    fn rename_job(folder: FolderId, spot: Spot<FolderId>, name: &str) -> Job {
        Job::RenameFolder(Rename {
            folder,
            spot,
            name: name.to_owned(),
            request: "r1".to_owned(),
            target: None,
        })
    }

    fn delete_job(folder: FolderId) -> Job {
        Job::DeleteFolder(Deletion {
            folder,
            request: "d1".to_owned(),
            emptying: None,
        })
    }

    /// The rule's folder as the browser gets it: its id, and its name.
    fn rule_target(services: &Services, account: AccountId) -> (Value, Value) {
        let conn = services.pool.get().expect("connection");
        let rules = json!(rules::list(&conn, account).expect("listed"));
        (rules[0]["folder_id"].clone(), rules[0]["folder"].clone())
    }

    /// The last `folder_result` event a tab received.
    fn folder_result(tab: &Receiver<Arc<str>>) -> Value {
        received(tab)
            .iter()
            .filter_map(|event| serde_json::from_str::<Value>(event).ok())
            .rfind(|event| event["type"] == "folder_result")
            .expect("a folder result")
    }

    #[test]
    fn a_created_folder_is_listed_and_reported() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = synced_with_bills(&test);
        let parent = folder_named(services, "Bills");
        let tab = services.events.subscribe(user);
        // The connection drops right after, though it was a new one: the next look finds it.
        test.server.lock().expect("server lock").lost_answers = 1;

        queue(services, account, &[create_job(parent, "Reçus")]);
        drain(services, account).expect("created");
        let created = folder_result(&tab);
        queue(services, account, &[create_job(parent, "Reçus")]);
        drain(services, account).expect("refused");
        let again = folder_result(&tab);

        let folder = folder_named(services, "Bills/Re&AOc-us").expect("stored");
        assert_eq!(
            created,
            json!({
                "type": "folder_result", "account_id": account, "request": "reçus",
                "folder_id": folder, "error": null
            })
        );
        assert_eq!(again["folder_id"], Value::Null);
        assert_eq!(
            again["error"],
            "There is already a folder called Reçus there."
        );
    }

    #[test]
    fn a_renamed_folder_keeps_its_messages_and_its_rules() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = synced_with_bills(&test);
        let bills = folder_named(services, "Bills").expect("stored");
        let inner = folder_named(services, "Bills/2025").expect("stored");
        let fetches_before = test.server.lock().expect("server lock").section_fetches;
        let tab = services.events.subscribe(user);
        // Deleted in another app, which rsmail has not noticed yet.
        services
            .pool
            .get()
            .expect("connection")
            .execute(
                "INSERT INTO folders (account_id, name, display_name, depth, position) \
                 VALUES (?1, 'Paid', 'Paid', 0, 9)",
                [account],
            )
            .expect("stale folder");
        let color = |folder: FolderId| -> String {
            let conn = services.pool.get().expect("connection");
            conn.query_row("SELECT color FROM folders WHERE id = ?1", [folder], |row| {
                row.get(0)
            })
            .expect("folder")
        };
        {
            let conn = services.pool.get().expect("connection");
            mailbox::set_folder_color(&conn, bills, FolderColor::Green).expect("colored");
        }

        // The connection drops right after, though it was a new one: the next look finds it.
        test.server.lock().expect("server lock").lost_answers = 1;
        queue(services, account, &[rename_job(bills, Spot::Stay, "Paid")]);
        drain(services, account).expect("renamed");

        assert_eq!(folder_result(&tab)["error"], Value::Null);
        assert_eq!(folder_named(services, "Bills"), None);
        assert_eq!(folder_named(services, "Paid"), Some(bills));
        assert_eq!(folder_named(services, "Paid/2025"), Some(inner));
        assert_eq!((links(services, bills), links(services, inner)), (2, 1));
        assert_eq!(
            (color(bills), color(inner)),
            ("green".into(), "none".into())
        );
        assert_eq!(
            test.server.lock().expect("server lock").section_fetches,
            fetches_before,
            "not downloaded again"
        );
        assert_eq!(
            rule_target(services, account),
            (json!(bills), json!("Paid"))
        );
    }

    #[test]
    fn a_rename_cut_short_by_a_restart_is_finished_before_the_next_sync() {
        let test = test_services();
        let services = &test.services;
        let (_, account) = synced_with_bills(&test);
        let bills = folder_named(services, "Bills").expect("stored");
        let jobs = [rename_job(bills, Spot::Stay, "Paid"), Job::Sync];
        queue(services, account, &jobs);
        // Stopped once the server had renamed it: what is stored of the job says what to.
        let conn = services.pool.get().expect("connection");
        conn.execute(
            "UPDATE jobs SET payload = json_set(payload, '$.target', json(?1)) \
             WHERE payload ->> 'kind' = 'rename_folder'",
            [r#"{"path": "Paid", "under_inbox": null}"#],
        )
        .expect("saved");
        let taken = take_job(&conn, account, 0).expect("read").expect("a job");
        drop(conn);
        test.server
            .lock()
            .expect("server lock")
            .rename_folder("Bills", "Paid")
            .expect("renamed");

        drain(services, account).expect("finished");

        assert!(taken.job.is_ok_and(|job| job.must_finish()));
        assert_eq!(folder_named(services, "Paid"), Some(bills));
        assert_eq!(links(services, bills), 2);
        assert_eq!(
            rule_target(services, account),
            (json!(bills), json!("Paid"))
        );
        assert_eq!(pending(services).first(), None);
    }

    #[test]
    fn a_folder_that_is_gone_does_not_take_over_another_of_the_new_name() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = synced_with_bills(&test);
        queue(services, account, &[create_job(None, "Work")]);
        drain(services, account).expect("created");
        let bills = folder_named(services, "Bills").expect("stored");
        let work = folder_named(services, "Work").expect("stored");
        // Deleted in another app, which rsmail has not noticed yet.
        test.server
            .lock()
            .expect("server lock")
            .folders
            .retain(|folder| !folder.name.starts_with("Bills"));
        let tab = services.events.subscribe(user);

        queue(
            services,
            account,
            &[rename_job(bills, Spot::Stay, "Work"), delete_job(bills)],
        );
        drain(services, account).expect("refused");

        let answers: Vec<Value> = received(&tab)
            .iter()
            .filter_map(|event| serde_json::from_str::<Value>(event).ok())
            .filter(|event| event["type"] == "folder_result")
            .map(|event| event["error"].clone())
            .collect();
        // Deleting it is done, though: it is gone.
        assert_eq!(
            answers,
            [
                json!("The folder is no longer on the mail server."),
                Value::Null
            ]
        );
        assert_eq!(folder_named(services, "Work"), Some(work));
        assert_eq!(
            rule_target(services, account),
            (Value::Null, json!("Bills"))
        );
    }

    #[test]
    fn a_new_folder_never_gets_the_id_of_a_deleted_one() {
        let test = test_services();
        let services = &test.services;
        let (_, account) = synced_with_bills(&test);
        queue(services, account, &[create_job(None, "Newest")]);
        drain(services, account).expect("created");
        let newest = folder_named(services, "Newest").expect("stored");

        queue(
            services,
            account,
            &[delete_job(newest), create_job(None, "Trips")],
        );
        drain(services, account).expect("deleted and created");

        let trips = folder_named(services, "Trips").expect("stored");
        assert!(i64::from(trips) > i64::from(newest));
    }

    #[test]
    fn a_deleted_folders_messages_are_in_trash_without_downloading_them_again() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = synced_with_bills(&test);
        let bills = folder_named(services, "Bills").expect("stored");
        let inner = folder_named(services, "Bills/2025").expect("stored");
        let trash = folder_named(services, "Trash").expect("stored");
        let fetches_before = test.server.lock().expect("server lock").section_fetches;
        let tab = services.events.subscribe(user);

        queue(services, account, &[delete_job(bills)]);
        drain(services, account).expect("refused");
        let with_subfolder = folder_result(&tab);
        queue(services, account, &[inner, bills].map(delete_job));
        drain(services, account).expect("deleted");

        assert_eq!(with_subfolder["error"], "Delete its subfolder 2025 first.");
        assert_eq!(folder_result(&tab)["error"], Value::Null);
        assert_eq!(folder_named(services, "Bills"), None);
        assert_eq!(links(services, trash), 3);
        let server = test.server.lock().expect("server lock");
        assert_eq!(server.folders.len(), 2);
        assert_eq!(server.folders[1].messages.len(), 3);
        assert_eq!(
            server.section_fetches, fetches_before,
            "not downloaded again"
        );
        assert_eq!(
            rule_target(services, account),
            (Value::Null, json!("Bills")),
            "the rule pauses"
        );
    }

    #[test]
    fn deleting_a_gmail_label_leaves_its_mail_where_it_is() {
        let test = test_services();
        let services = &test.services;
        let (_, account) = synced_with_bills(&test);
        let inner = folder_named(services, "Bills/2025").expect("stored");
        test.server.lock().expect("server lock").folder_kind = FolderKind::Label;

        queue(services, account, &[delete_job(inner)]);
        drain(services, account).expect("deleted");

        assert_eq!(folder_named(services, "Bills/2025"), None);
        let server = test.server.lock().expect("server lock");
        assert_eq!(server.folders.len(), 3);
        assert_eq!(server.writes, 0, "nothing was moved");
    }

    #[test]
    fn a_refused_folder_change_changes_nothing_here() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = synced_with_bills(&test);
        let inner = folder_named(services, "Bills/2025").expect("stored");
        let trash = folder_named(services, "Trash").expect("stored");
        let fetches_before = {
            let mut server = test.server.lock().expect("server lock");
            server.folder_failure =
                Some(|| MailError::FolderRefused("Permission denied".to_owned()));
            server.section_fetches
        };
        let tab = services.events.subscribe(user);

        queue(services, account, &[rename_job(inner, Spot::Top, "2025")]);
        drain(services, account).expect("refused");
        let renamed = folder_result(&tab);
        queue(services, account, &[delete_job(inner)]);
        drain(services, account).expect("refused");

        assert_eq!(
            renamed["error"],
            "The mail server refused: Permission denied"
        );
        assert_eq!(folder_result(&tab)["folder_id"], json!(inner));
        // Its mail went to Trash and back.
        assert_eq!(folder_named(services, "Bills/2025"), Some(inner));
        assert_eq!((links(services, inner), links(services, trash)), (1, 0));
        let server = test.server.lock().expect("server lock");
        assert_eq!(server.folders[3].messages[0].uid, 2, "a new one there");
        assert_eq!(
            server.section_fetches, fetches_before,
            "not downloaded again"
        );
    }

    /// The errors of the `folder_result` events a tab received.
    fn folder_errors(tab: &Receiver<Arc<str>>) -> Vec<Value> {
        received(tab)
            .iter()
            .filter_map(|event| serde_json::from_str::<Value>(event).ok())
            .filter(|event| event["type"] == "folder_result")
            .map(|event| event["error"].clone())
            .collect()
    }

    /// Has the server make one more change to a folder and then say nothing any more.
    fn lose_server(test: &TestServices) {
        let mut server = test.server.lock().expect("server lock");
        server.lost_answers = 1;
        server.silence = Some(Arc::clone(&test.silent));
    }

    #[test]
    fn a_change_that_lost_the_server_is_finished_before_the_next_sync() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = synced_with_bills(&test);
        let bills = folder_named(services, "Bills").expect("stored");
        let inner = folder_named(services, "Bills/2025").expect("stored");
        let trash = folder_named(services, "Trash").expect("stored");
        let tab = services.events.subscribe(user);
        lose_server(&test);

        // The server renames the folder. The deletion has to wait for what became of that.
        let jobs = [rename_job(bills, Spot::Stay, "Paid"), delete_job(inner)];
        queue(services, account, &jobs);
        drain(services, account).expect("lost");
        let lost = folder_errors(&tab);
        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("still not there");
        let quiet = folder_errors(&tab);
        let kept = (folder_named(services, "Bills"), pending(services).len());
        test.silent.store(false, Ordering::SeqCst);
        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("finished");

        assert_eq!(lost.len(), 2);
        for error in &lost {
            let error = error.as_str().expect("an error");
            assert!(
                error.ends_with("rsmail will finish this once the mail server answers again."),
                "{error}"
            );
        }
        assert_eq!(quiet.first(), None, "told once");
        assert_eq!(kept, (Some(bills), 2));
        assert_eq!(folder_errors(&tab), [Value::Null, Value::Null]);
        assert_eq!(folder_named(services, "Paid"), Some(bills));
        assert_eq!(folder_named(services, "Paid/2025"), None);
        assert_eq!((links(services, bills), links(services, trash)), (2, 1));
        assert_eq!(
            rule_target(services, account),
            (json!(bills), json!("Paid"))
        );
        assert_eq!(pending(services).first(), None);
    }

    #[test]
    fn a_change_the_server_breaks_off_on_is_given_up() {
        let test = test_services();
        let services = &test.services;
        let (user, account) = synced_with_bills(&test);
        let inner = folder_named(services, "Bills/2025").expect("stored");
        let trash = folder_named(services, "Trash").expect("stored");
        test.server.lock().expect("server lock").folder_failure =
            Some(|| MailError::Imap(imap::Error::ConnectionLost));
        let tab = services.events.subscribe(user);

        queue(services, account, &[delete_job(inner)]);
        drain(services, account).expect("given up");

        let errors = folder_errors(&tab);
        let error = errors[0].as_str().expect("an error");
        assert!(
            error.starts_with("Some of its messages may now be in Trash"),
            "{error}"
        );
        assert_eq!(pending(services).first(), None, "syncs go on");
        assert_eq!((links(services, inner), links(services, trash)), (0, 1));
    }

    #[test]
    fn a_big_folders_messages_are_kept_until_trash_is_synced_to_the_end() {
        let test = test_services();
        let services = &test.services;
        let (_, account) = synced_with_bills(&test);
        // More than one sync pass takes.
        test.server.lock().expect("server lock").folders[3].messages = (2..2502)
            .map(|uid| FakeMessage::text(uid, &format!("many{uid}@x"), "Many", "x"))
            .collect();
        queue(services, account, &[Job::Sync]);
        drain(services, account).expect("synced");
        let inner = folder_named(services, "Bills/2025").expect("stored");
        let trash = folder_named(services, "Trash").expect("stored");
        let fetches_before = test.server.lock().expect("server lock").section_fetches;

        queue(services, account, &[delete_job(inner)]);
        drain(services, account).expect("deleted");

        assert_eq!(links(services, trash), 2500);
        assert_eq!(
            test.server.lock().expect("server lock").section_fetches,
            fetches_before,
            "not downloaded again"
        );
    }

    #[test]
    fn a_folder_deletion_cut_short_by_a_restart_runs_again() {
        let test = test_services();
        let services = &test.services;
        let (_, account) = synced_with_bills(&test);
        let inner = folder_named(services, "Bills/2025").expect("stored");
        let trash = folder_named(services, "Trash").expect("stored");
        test.server.lock().expect("server lock").crash_writes = true;

        queue(services, account, &[delete_job(inner)]);
        let crashed = panic::catch_unwind(AssertUnwindSafe(|| drain(services, account)));
        test.server.clear_poison();
        test.server.lock().expect("server lock").crash_writes = false;
        drain(services, account).expect("deleted");

        assert!(crashed.is_err());
        assert_eq!(folder_named(services, "Bills/2025"), None);
        assert_eq!(links(services, trash), 1);
        assert_eq!(pending(services).first(), None, "and done once");
    }
}
