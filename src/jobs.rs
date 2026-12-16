//! The durable job queue and the per-account worker threads that run it.
//!
//! Request handlers never touch the network. They insert a job row and wake the account's
//! worker. The worker runs the account's jobs one at a time, oldest first, and deletes each
//! row when it has run. Jobs survive a restart because they are rows in SQLite.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::accounts::{self, AccountError};
use crate::db::AccountId;
use crate::events::Event;
use crate::services::Services;

/// Work for an account's worker. Stored as JSON, tagged by `kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Job {
    /// Log in to IMAP and SMTP and record the result on the account.
    CheckConnection,
}

/// Queues `job` for `account`. Call [`Workers::wake`] once the transaction has committed.
///
/// # Errors
///
/// Returns an error if the job cannot be serialized or inserted.
pub fn enqueue(conn: &Connection, account: AccountId, job: Job) -> anyhow::Result<()> {
    let payload = serde_json::to_string(&job)?;
    conn.prepare_cached("INSERT INTO jobs (account_id, payload) VALUES (?1, ?2)")?
        .execute(params![account, payload])?;
    Ok(())
}

fn next_job(conn: &Connection, account: AccountId) -> rusqlite::Result<Option<(i64, String)>> {
    conn.prepare_cached("SELECT id, payload FROM jobs WHERE account_id = ?1 ORDER BY id LIMIT 1")?
        .query_row([account], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()
}

fn finish_job(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.prepare_cached("DELETE FROM jobs WHERE id = ?1")?
        .execute([id])?;
    Ok(())
}

/// Logs in with the account's stored credentials, saves the result and tells the owner's
/// open tabs. No pooled connection is held during the network round trips.
fn check_connection(services: &Services, account: AccountId) -> anyhow::Result<()> {
    // A temporary in a `let` is dropped at the end of the statement, so the pooled
    // connection goes back to the pool here. In a `match` scrutinee it would live until
    // the end of the match, i.e. through the login below.
    let credentials = accounts::credentials(&*services.pool.get()?, &services.cipher, account);
    let outcome = match credentials {
        Ok(credentials) => services
            .probe
            .check(&credentials)
            .map_err(|error| error.to_string()),
        Err(AccountError::NotFound) => return Ok(()),
        Err(AccountError::Crypto(error)) => Err(error.to_string()),
        Err(error) => return Err(error.into()),
    };
    let conn = services.pool.get()?;
    if let Some((user, status)) = accounts::record_check(&conn, account, outcome.err().as_deref())?
    {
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

fn run_job(services: &Services, account: AccountId, job: Job) -> anyhow::Result<()> {
    match job {
        Job::CheckConnection => check_connection(services, account),
    }
}

/// Runs the account's queued jobs until none are left. A job that fails with an error stays
/// queued and is retried at the next wake-up.
fn drain(services: &Services, account: AccountId) -> anyhow::Result<()> {
    loop {
        // Not `while let`: its scrutinee's temporaries (the pooled connection) would stay
        // alive for the whole loop body, including the job's network calls.
        let next = next_job(&*services.pool.get()?, account)?;
        let Some((id, payload)) = next else {
            return Ok(());
        };
        match serde_json::from_str(&payload) {
            Ok(job) => run_job(services, account, job)?,
            Err(error) => tracing::error!(?account, "dropping unreadable job {payload}: {error}"),
        }
        finish_job(&*services.pool.get()?, id)?;
    }
}

fn run_worker(services: &Services, account: AccountId, wake: &Receiver<()>) {
    // `recv` blocks until a wake-up arrives, and fails once the registry drops the sender
    // (the account was deleted), which ends the thread.
    while wake.recv().is_ok() {
        // Several wake-ups that arrived together need only one pass over the queue.
        while wake.try_recv().is_ok() {}
        if let Err(error) = drain(services, account) {
            tracing::error!(?account, "job failed: {error:#}");
        }
    }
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

/// Starts, wakes and stops the per-account worker threads.
pub struct Workers {
    services: Arc<Services>,
    // A Mutex rather than an RwLock: waking may insert a new worker, so most accesses write.
    wakers: Mutex<HashMap<AccountId, Sender<()>>>,
}

impl Workers {
    /// Creates an empty registry. Workers start on demand.
    pub fn new(services: Arc<Services>) -> Self {
        Self {
            services,
            wakers: Mutex::default(),
        }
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

    /// Stops `account`'s worker after its current job. Its queued jobs were deleted
    /// together with the account.
    pub fn stop(&self, account: AccountId) {
        self.wakers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&account);
    }

    /// Wakes the workers of all accounts with queued jobs, e.g. jobs left over from before
    /// a restart.
    ///
    /// # Errors
    ///
    /// Returns an error if the queue cannot be read.
    pub fn resume(&self) -> anyhow::Result<()> {
        let accounts: Vec<AccountId> = self
            .services
            .pool
            .get()?
            .prepare("SELECT DISTINCT account_id FROM jobs")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        for account in accounts {
            self.wake(account);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use secrecy::SecretBox;
    use serde_json::json;

    use super::*;
    use crate::accounts::{AccountInput, AccountStatus, Credentials};
    use crate::crypto::SecretCipher;
    use crate::db::{UserId, test_pool};
    use crate::events::EventBus;
    use crate::mail::{ConnectionProbe, ProbeError};

    /// Accepts the password "right" and refuses anything else, without any network.
    pub(crate) struct FakeProbe;

    impl ConnectionProbe for FakeProbe {
        fn check(&self, credentials: &Credentials) -> Result<(), ProbeError> {
            use secrecy::ExposeSecret;
            if credentials.password.expose_secret() == "right" {
                Ok(())
            } else {
                Err(ProbeError::SmtpNoResponse)
            }
        }
    }

    pub(crate) fn services() -> Arc<Services> {
        Arc::new(Services {
            pool: test_pool(),
            cipher: SecretCipher::new(&SecretBox::new(Box::new([9; 32]))),
            events: EventBus::default(),
            probe: Box::new(FakeProbe),
        })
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
        enqueue(&conn, account.id(), Job::CheckConnection).expect("queued");
        (user, account.id())
    }

    fn status_of(services: &Services, user: UserId) -> Option<AccountStatus> {
        let conn = services.pool.get().expect("connection");
        accounts::list(&conn, user)
            .expect("listed")
            .first()
            .map(|account| account.status().clone())
    }

    #[test]
    fn passing_check_marks_account_connected_and_notifies_owner() {
        let services = services();
        let (user, account) = account_with_password(&services, "right");
        let tab = services.events.subscribe(user);

        drain(&services, account).expect("queue drains");

        assert_eq!(status_of(&services, user), Some(AccountStatus::Connected));
        let message = tab.try_recv().expect("event published");
        assert!(message.contains(r#""state":"connected""#), "{message}");
        let conn = services.pool.get().expect("connection");
        assert_eq!(next_job(&conn, account).expect("query"), None);
    }

    #[test]
    fn failing_check_records_the_reason() {
        let services = services();
        let (user, account) = account_with_password(&services, "wrong");

        drain(&services, account).expect("queue drains");

        assert_eq!(
            status_of(&services, user),
            Some(AccountStatus::Failed {
                message: "SMTP server did not respond".to_owned()
            })
        );
    }

    #[test]
    fn unreadable_jobs_are_dropped() {
        let services = services();
        let (_, account) = account_with_password(&services, "right");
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

        let conn = services.pool.get().expect("connection");
        assert_eq!(next_job(&conn, account).expect("query"), None);
    }

    #[test]
    fn woken_worker_runs_the_queue_in_the_background() {
        let services = services();
        let (user, account) = account_with_password(&services, "right");
        let tab = services.events.subscribe(user);
        let workers = Workers::new(Arc::clone(&services));

        workers.resume().expect("resumes");

        let message = tab
            .recv_timeout(Duration::from_secs(5))
            .expect("worker published an event");
        assert!(message.contains("account_status"), "{message}");
        workers.stop(account);
    }
}
