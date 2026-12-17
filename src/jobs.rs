//! The durable job queue and the per-account worker threads that run it.
//!
//! Request handlers never touch the network. They insert a job row and wake the account's
//! worker. The worker takes the account's jobs one at a time, oldest first, deleting each
//! row as it takes it. Jobs survive a restart because they are rows in SQLite.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::accounts::{self, AccountError, Credentials};
use crate::db::{AccountId, FolderId, MessageId, UserId};
use crate::events::Event;
use crate::mail::MailError;
use crate::mailbox;
use crate::notify::Notice;
use crate::remote::{Change, MailStore};
use crate::services::Services;
use crate::sync::{self, SyncError, SyncEvent};

/// How long a worker keeps its IMAP session after the last sync. A watcher's ping or a
/// refresh within this time reuses it instead of logging in again.
const SESSION_IDLE: Duration = Duration::from_secs(5 * 60);
/// The folder watched for new mail. IMAP reserves the name (in any case) for the inbox.
const INBOX: &str = "INBOX";

/// Work for an account's worker. Stored as JSON, tagged by `kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Job {
    /// Log in to IMAP and SMTP and record the result on the account.
    CheckConnection,
    /// Run a sync pass over the account's folders.
    Sync,
    /// Copy a message's read state, already changed locally, to the server.
    SetSeen {
        /// The message.
        message: MessageId,
        /// Read (`true`) or unread.
        seen: bool,
    },
}

/// Queues `job` for `account`, unless the same job is already waiting. Call
/// [`Workers::wake`] once the transaction has committed.
///
/// # Errors
///
/// Returns an error if the job cannot be serialized or inserted.
pub fn enqueue(conn: &Connection, account: AccountId, job: Job) -> anyhow::Result<()> {
    let payload = serde_json::to_string(&job)?;
    conn.prepare_cached(
        "INSERT INTO jobs (account_id, payload) SELECT ?1, ?2 \
         WHERE NOT EXISTS (SELECT 1 FROM jobs WHERE account_id = ?1 AND payload = ?2)",
    )?
    .execute(params![account, payload])?;
    Ok(())
}

/// Queues copying a message's read state to the server. A waiting job for the opposite
/// state is dropped first: only the latest choice matters, and the deduplication of
/// [`enqueue`] would otherwise keep an older job that undoes it.
///
/// # Errors
///
/// Returns an error if the jobs cannot be serialized or written.
pub fn enqueue_seen(
    conn: &Connection,
    account: AccountId,
    message: MessageId,
    seen: bool,
) -> anyhow::Result<()> {
    let opposite = serde_json::to_string(&Job::SetSeen {
        message,
        seen: !seen,
    })?;
    conn.prepare_cached("DELETE FROM jobs WHERE account_id = ?1 AND payload = ?2")?
        .execute(params![account, opposite])?;
    enqueue(conn, account, Job::SetSeen { message, seen })
}

/// Takes the account's oldest job off the queue. The job is deleted as it is taken, so a
/// job queued while it runs (a refresh during a sync) is a new row and runs afterwards.
fn take_job(conn: &Connection, account: AccountId) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached(
        "DELETE FROM jobs WHERE id = \
         (SELECT id FROM jobs WHERE account_id = ?1 ORDER BY id LIMIT 1) RETURNING payload",
    )?
    .query_row([account], |row| row.get(0))
    .optional()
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
            record_status(services, account, Some(&error.to_string()))?;
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// Logs in with the account's stored credentials, saves the result and tells the owner's
/// open tabs. No pooled connection is held during the network round trips.
fn check_connection(services: &Services, account: AccountId) -> anyhow::Result<()> {
    let Some(credentials) = load_credentials(services, account)? else {
        return Ok(());
    };
    let outcome = services.connector.check(&credentials);
    let error = outcome.err().map(|error| error.to_string());
    record_status(services, account, error.as_deref())
}

/// One account's worker: runs its jobs one after another, keeping the IMAP session open
/// between syncs so a burst of syncs logs in once.
struct Worker<'a> {
    services: &'a Services,
    account: AccountId,
    /// The session of the last sync, closed once it has been unused for [`SESSION_IDLE`].
    session: Option<Box<dyn MailStore>>,
}

impl<'a> Worker<'a> {
    fn new(services: &'a Services, account: AccountId) -> Self {
        Self {
            services,
            account,
            session: None,
        }
    }

    fn close_session(&mut self) {
        if let Some(mut session) = self.session.take()
            && let Err(error) = session.logout()
        {
            tracing::debug!(account = ?self.account, "logout failed: {error}");
        }
    }

    fn open_session(&self, credentials: &Credentials) -> anyhow::Result<Box<dyn MailStore>> {
        match self.services.connector.open_store(credentials) {
            Ok(store) => Ok(store),
            Err(error) => {
                // A refused login also shows on the account, like a failed connection check.
                record_status(self.services, self.account, Some(&error.to_string()))?;
                Err(error.into())
            }
        }
    }

    /// Looks up new messages and tells the owner's tabs and phone about them.
    fn announce(
        &self,
        owner: UserId,
        folder: FolderId,
        messages: &[MessageId],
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
        self.services.notifier.send(Notice::NewMail {
            user: owner,
            account: label,
            arrivals,
        });
        Ok(())
    }

    /// Runs one sync pass on `store`, telling the owner's tabs as folders change.
    fn pass(&self, store: &mut dyn MailStore, owner: UserId) -> Result<bool, SyncError> {
        sync::sync_account(
            &self.services.pool,
            store,
            self.account,
            |event| match event {
                SyncEvent::FolderChanged(folder) => self.services.events.publish(
                    owner,
                    &Event::MailboxChanged {
                        account_id: self.account,
                        folder_id: folder,
                    },
                ),
                SyncEvent::NewMail(folder, messages) => {
                    if let Err(error) = self.announce(owner, folder, &messages) {
                        tracing::warn!(account = ?self.account, "cannot announce new mail: {error:#}");
                    }
                }
            },
        )
    }

    /// Runs one sync pass, on the kept session if there is one.
    ///
    /// # Returns
    ///
    /// Whether new messages are left for another pass.
    fn sync_pass(&mut self, owner: UserId, credentials: &Credentials) -> anyhow::Result<bool> {
        let reused = self.session.is_some();
        let mut store = match self.session.take() {
            Some(store) => store,
            None => self.open_session(credentials)?,
        };
        let mut outcome = self.pass(store.as_mut(), owner);
        if reused && matches!(outcome, Err(SyncError::Mail(_))) {
            // The server may have dropped the kept session meanwhile: one more try on a
            // new one.
            store = self.open_session(credentials)?;
            outcome = self.pass(store.as_mut(), owner);
        }
        // On failure the session is dropped (`?` returns before it is kept): it may be
        // broken.
        let backlog = outcome?;
        self.session = Some(store);
        Ok(backlog)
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
        match outcome {
            Ok(true) => enqueue(&*self.services.pool.get()?, account, Job::Sync),
            Ok(false) => Ok(()),
            Err(error) => {
                tracing::warn!(?account, "sync failed: {error:#}");
                Ok(())
            }
        }
    }

    /// Copies a message's read state to the server, on the kept session if there is one.
    /// If that fails, the folders are flagged for a full flag check and a sync is queued,
    /// so the local copy goes back to what the server says.
    fn set_seen(&mut self, message: MessageId, seen: bool) -> anyhow::Result<()> {
        let places = mailbox::places(&*self.services.pool.get()?, message)?;
        if places.is_empty() {
            // Deleted meanwhile.
            return Ok(());
        }
        let Some(credentials) = load_credentials(self.services, self.account)? else {
            return Ok(());
        };
        // Captures only `places` and `seen`, not `self`, so `self` stays free to borrow
        // mutably below.
        let write = |store: &mut dyn MailStore| -> Result<(), MailError> {
            for place in &places {
                store.set_seen(&place.name, &[place.uid], seen)?;
            }
            Ok(())
        };
        let reused = self.session.is_some();
        let mut store = match self.session.take() {
            Some(store) => store,
            None => self.open_session(&credentials)?,
        };
        let mut outcome = write(store.as_mut());
        if reused && outcome.is_err() {
            // The kept session may have been dropped by the server; STORE can be repeated.
            store = self.open_session(&credentials)?;
            outcome = write(store.as_mut());
        }
        match outcome {
            Ok(()) => {
                self.session = Some(store);
                Ok(())
            }
            Err(error) => {
                let folders: Vec<FolderId> = places.iter().map(|place| place.folder).collect();
                let conn = self.services.pool.get()?;
                mailbox::recheck_flags(&conn, &folders)?;
                enqueue(&conn, self.account, Job::Sync)?;
                Err(error.into())
            }
        }
    }

    fn run_job(&mut self, job: Job) -> anyhow::Result<()> {
        match job {
            Job::CheckConnection => {
                // Checks follow a save: the kept session may use the old password.
                self.close_session();
                check_connection(self.services, self.account)
            }
            Job::Sync => self.sync(),
            Job::SetSeen { message, seen } => self.set_seen(message, seen),
        }
    }

    /// Runs the account's queued jobs until none are left. A job that fails is logged and
    /// dropped; connection checks and syncs are queued again by the next save, refresh,
    /// change on the server or restart.
    fn drain(&mut self) -> anyhow::Result<()> {
        let account = self.account;
        loop {
            // Not `while let`: its scrutinee's temporaries (the pooled connection) would
            // stay alive for the whole loop body, including the job's network calls.
            let next = take_job(&*self.services.pool.get()?, account)?;
            let Some(payload) = next else {
                return Ok(());
            };
            match serde_json::from_str(&payload) {
                Ok(job) => {
                    if let Err(error) = self.run_job(job) {
                        tracing::error!(?account, ?job, "job failed: {error:#}");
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
    loop {
        // While a session is kept, wait only so long for work; then log out. A failed
        // `recv` means the registry dropped the sender (the account was deleted).
        let woken = if worker.session.is_some() {
            match wake.recv_timeout(SESSION_IDLE) {
                Ok(()) => true,
                Err(RecvTimeoutError::Timeout) => {
                    worker.close_session();
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => false,
            }
        } else {
            wake.recv().is_ok()
        };
        if !woken {
            break;
        }
        // Several wake-ups that arrived together need only one pass over the queue.
        while wake.try_recv().is_ok() {}
        if let Err(error) = worker.drain() {
            tracing::error!(?account, "cannot read the job queue: {error:#}");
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
    idle: Duration::from_secs(5 * 60),
    poll: Duration::from_secs(2 * 60),
    retry_min: Duration::from_secs(5),
    retry_max: Duration::from_secs(5 * 60),
};

/// Whether the watcher was told to stop. Any message, or a dropped sender, means stop.
fn stop_requested(stop: &Receiver<()>) -> bool {
    !matches!(stop.try_recv(), Err(TryRecvError::Empty))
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
    retry: &mut Duration,
    mut request_sync: F,
) -> anyhow::Result<()>
where
    F: FnMut() -> anyhow::Result<bool>,
{
    let Some(credentials) = load_credentials(services, account)? else {
        return Ok(());
    };
    let mut store = match services.connector.open_store(&credentials) {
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
    *retry = timing.retry_min;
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
    enqueue(&*services.pool.get()?, account, Job::Sync)?;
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
    let mut retry = timing.retry_min;
    loop {
        let outcome = watch(services, account, &timing, stop, &mut retry, || {
            queue_sync(services, workers, account)
        });
        match outcome {
            Ok(()) => return,
            Err(error) => {
                tracing::warn!(
                    ?account,
                    "watching for new mail failed, retrying in {retry:?}: {error:#}"
                );
            }
        }
        if !matches!(stop.recv_timeout(retry), Err(RecvTimeoutError::Timeout)) {
            return;
        }
        retry = (retry * 2).min(timing.retry_max);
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
    // A Mutex rather than an RwLock: waking may insert a new worker, so most accesses write.
    wakers: Mutex<HashMap<AccountId, Sender<()>>>,
    watchers: Mutex<HashMap<AccountId, Watcher>>,
}

impl Workers {
    fn build(services: Arc<Services>, watching: bool) -> Arc<Self> {
        // `new_cyclic` hands the closure a weak reference to the `Arc` being built, so the
        // registry can refer to itself.
        Arc::new_cyclic(|this| Self {
            services,
            this: Weak::clone(this),
            watching,
            wakers: Mutex::default(),
            watchers: Mutex::default(),
        })
    }

    /// Creates an empty registry. Workers start on demand; watchers start with
    /// [`Workers::resume`] and [`Workers::account_saved`].
    pub fn new(services: Arc<Services>) -> Arc<Self> {
        Self::build(services, true)
    }

    /// A registry that never starts watchers, for tests of the job queue.
    #[cfg(test)]
    pub fn without_watchers(services: Arc<Services>) -> Arc<Self> {
        Self::build(services, false)
    }

    /// Makes `account`'s worker look at its queue, starting the worker if needed (also if
    /// a previous worker thread died).
    pub fn wake(&self, account: AccountId) {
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
            enqueue(&tx, account, Job::CheckConnection)?;
            enqueue(&tx, account, Job::Sync)?;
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    use secrecy::{ExposeSecret, SecretBox};
    use serde_json::json;

    use super::*;
    use crate::accounts::{AccountInput, AccountStatus};
    use crate::crypto::SecretCipher;
    use crate::db::{UserId, test_pool};
    use crate::events::EventBus;
    use crate::mail::MailConnector;
    use crate::notify::Notifier;
    use crate::remote::fake::{FakeFolder, FakeMessage, FakeStore, SharedStore};
    use crate::remote::{Flags, Role};

    /// Accepts the password "right" and refuses anything else, without any network. Each
    /// session works on a copy of `server`, which starts with one message in the inbox.
    pub(crate) struct FakeConnector {
        server: Arc<Mutex<FakeStore>>,
        opened: Arc<AtomicUsize>,
    }

    impl MailConnector for FakeConnector {
        fn check(&self, credentials: &Credentials) -> Result<(), MailError> {
            if credentials.password.expose_secret() == "right" {
                Ok(())
            } else {
                Err(MailError::SmtpNoResponse)
            }
        }

        fn open_store(&self, credentials: &Credentials) -> Result<Box<dyn MailStore>, MailError> {
            if credentials.password.expose_secret() != "right" {
                return Err(MailError::LoginRefused("Invalid credentials".to_owned()));
            }
            self.opened.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(SharedStore(Arc::clone(&self.server))))
        }
    }

    /// Test services, with a handle on the fake server, a count of sessions opened, and
    /// the notices for the notifier thread.
    pub(crate) struct TestServices {
        pub services: Arc<Services>,
        pub server: Arc<Mutex<FakeStore>>,
        pub opened: Arc<AtomicUsize>,
        pub notices: Receiver<Notice>,
    }

    pub(crate) fn test_services() -> TestServices {
        let server = Arc::new(Mutex::new(FakeStore::new(vec![FakeFolder {
            messages: vec![FakeMessage::text(1, "hello@x", "Hello", "Welcome")],
            ..FakeFolder::new("INBOX", Some(Role::Inbox))
        }])));
        let opened = Arc::new(AtomicUsize::new(0));
        let (notifier, notices) = Notifier::new();
        let services = Arc::new(Services {
            pool: test_pool(),
            cipher: SecretCipher::new(&SecretBox::new(Box::new([9; 32]))),
            events: EventBus::default(),
            connector: Box::new(FakeConnector {
                server: Arc::clone(&server),
                opened: Arc::clone(&opened),
            }),
            notifier,
        });
        TestServices {
            services,
            server,
            opened,
            notices,
        }
    }

    pub(crate) fn services() -> Arc<Services> {
        test_services().services
    }

    /// Runs the queue on a new worker, which logs in afresh.
    fn drain(services: &Services, account: AccountId) -> anyhow::Result<()> {
        Worker::new(services, account).drain()
    }

    fn account_with_password(services: &Services, password: &str) -> (UserId, AccountId) {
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
            enqueue(&conn, account, *job).expect("queued");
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
        assert!(pending(&services).is_empty());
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

        assert!(pending(&services).is_empty());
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
        let notices: Vec<Notice> = test.notices.try_iter().collect();
        let [
            Notice::NewMail {
                arrivals,
                account: label,
                ..
            },
        ] = notices.as_slice()
        else {
            panic!("one new-mail notice expected: {notices:?}");
        };
        assert_eq!(label, "joe@example.com");
        assert_eq!(arrivals.len(), 1);
        assert_eq!(arrivals[0].subject, "Lunch?");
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
        let change = mailbox::set_seen(&conn, user, message, seen)
            .expect("marked")
            .expect("found");
        enqueue_seen(&conn, change.account, message, seen).expect("queued");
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
        assert_eq!(server.seen_writes, 1);
        assert!(server.folders[0].messages[0].flags.contains(Flags::SEEN));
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
        let mut retry = Duration::from_secs(60);
        let mut requests = 0;

        watch(&test.services, account, &FAST, &stopped, &mut retry, || {
            requests += 1;
            // After connect, Changed, TimedOut and one poll: the watcher is not wanted.
            Ok(requests < 4)
        })
        .expect("ends without error");

        assert_eq!(requests, 4);
        assert_eq!(retry, FAST.retry_min);
    }

    #[test]
    fn a_refused_login_ends_the_watcher_without_retrying() {
        let test = test_services();
        let (_, account) = account_with_password(&test.services, "wrong");
        let (_stop, stopped) = mpsc::channel::<()>();
        let mut retry = FAST.retry_min;
        let mut requests = 0;

        let outcome = watch(&test.services, account, &FAST, &stopped, &mut retry, || {
            requests += 1;
            Ok(true)
        });

        assert!(outcome.is_ok());
        assert_eq!(requests, 0);
    }
}
