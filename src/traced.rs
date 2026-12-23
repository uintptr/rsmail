//! What each IMAP connection is doing, so a failure in the log says where it happened.
//!
//! "The server did not answer" is hard to look into without knowing what it was asked, how
//! long rsmail waited, and how many other connections the account had open (servers limit
//! that, and some leave the extra ones without an answer). [`Traced`] wraps a connection
//! and keeps track of it.
//!
//! Only the names of commands are kept and logged. Their arguments are not: they hold the
//! password, folder names and addresses.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use imap::extensions::idle::SetReadTimeout;
use thiserror::Error;

use crate::db::AccountId;

/// An answer that takes this long to begin is logged even though it came.
const SLOW: Duration = Duration::from_secs(10);
/// The step before the server's greeting has arrived.
const GREETING: &str = "a new connection";
/// The last command; the server closing the connection after it is no news.
const LOGOUT: &str = "LOGOUT";
/// A command that is not in [`COMMANDS`].
const OTHER: &str = "a command";
/// The commands named in the log. A fixed list, so nothing else that is sent can end up
/// there.
const COMMANDS: &[&str] = &[
    "APPEND",
    "CAPABILITY",
    "ENABLE",
    "EXAMINE",
    "EXPUNGE",
    "GETQUOTAROOT",
    "IDLE",
    "LIST",
    "LOGIN",
    LOGOUT,
    "SELECT",
    "STATUS",
    "UID COPY",
    "UID EXPUNGE",
    "UID FETCH",
    "UID MOVE",
    "UID SEARCH",
    "UID STORE",
];

/// The name of the command `written` starts with. `None` if it starts no command: the rest
/// of a long one, or a message being stored.
fn command(written: &[u8]) -> Option<&'static str> {
    if written == b"DONE\r\n" {
        return Some("DONE");
    }
    // The `imap` crate tags its commands a1, a2, ...
    let rest = written.strip_prefix(b"a")?;
    let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let (number, rest) = rest.split_at_checked(digits)?;
    let rest = rest.strip_prefix(b" ")?;
    if number.is_empty() {
        return None;
    }
    let named = COMMANDS.iter().copied().find(|name| {
        rest.strip_prefix(name.as_bytes())
            .is_some_and(|after| matches!(after.first(), None | Some(b' ' | b'\r')))
    });
    Some(named.unwrap_or(OTHER))
}

/// `time` in whole milliseconds, which is as much as the log needs.
fn rounded(time: Duration) -> Duration {
    Duration::from_millis(u64::try_from(time.as_millis()).unwrap_or(u64::MAX))
}

/// Whether a read or write ran into its timeout. Unix reports that as `WouldBlock`,
/// Windows as `TimedOut`.
pub fn timed_out(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// The IMAP server went silent: which step was waiting for it. Shown to the user, and in
/// the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub struct Silence {
    step: &'static str,
    /// Whether a part of the answer had arrived.
    begun: bool,
}

impl Silence {
    /// Recognizes a timeout, whether it was reported by a [`Traced`] connection or not.
    ///
    /// # Returns
    ///
    /// `None` if `error` is something else.
    pub fn from_io(error: &io::Error) -> Option<Self> {
        let known = error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<Self>())
            .copied();
        let unnamed = Self {
            step: OTHER,
            begun: false,
        };
        known.or_else(|| timed_out(error).then_some(unnamed))
    }
}

impl fmt::Display for Silence {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.begun {
            write!(
                formatter,
                "the IMAP server stopped in the middle of its answer to {}",
                self.step
            )
        } else {
            write!(
                formatter,
                "the IMAP server did not answer {} in time",
                self.step
            )
        }
    }
}

/// What a connection was opened for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Waiting for new mail (IDLE).
    Watch,
    /// Syncs, and the changes the user makes.
    Work,
    /// Checking that the account's settings work.
    Check,
}

impl fmt::Display for Purpose {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Watch => "watch",
            Self::Work => "work",
            Self::Check => "check",
        })
    }
}

/// How many IMAP connections rsmail has open, by account.
#[derive(Debug, Default)]
pub struct Connections {
    /// Numbers the connections, to tell their lines in the log apart.
    last: AtomicU64,
    open: Mutex<HashMap<AccountId, usize>>,
}

impl Connections {
    fn update<F>(&self, account: AccountId, change: F) -> usize
    where
        F: FnOnce(usize) -> usize,
    {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        let count = open.entry(account).or_default();
        *count = change(*count);
        *count
    }

    /// Counts a new connection until the returned value is dropped.
    pub fn add(self: &Arc<Self>, account: AccountId, purpose: Purpose) -> Connection {
        self.update(account, |count| count.saturating_add(1));
        Connection {
            connections: Arc::clone(self),
            account,
            purpose,
            number: self.last.fetch_add(1, Ordering::Relaxed).saturating_add(1),
            opened: Instant::now(),
        }
    }
}

/// One counted connection.
#[derive(Debug)]
pub struct Connection {
    connections: Arc<Connections>,
    account: AccountId,
    purpose: Purpose,
    number: u64,
    opened: Instant,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.connections
            .update(self.account, |count| count.saturating_sub(1));
    }
}

/// A connection to an IMAP server that knows which command is waiting for an answer, and
/// logs it when that does not come, comes late, or the connection breaks.
pub struct Traced<S> {
    stream: S,
    connection: Connection,
    /// The command (or the step before the first one) the server has to answer.
    step: &'static str,
    /// When that was sent.
    asked: Instant,
    /// The bytes that came since.
    received: usize,
    /// Set while IDLE waits for changes: silence is what it expects.
    resting: bool,
}

impl<S> Traced<S> {
    /// Wraps a connection the server has not greeted yet.
    pub fn new(stream: S, connection: Connection) -> Self {
        Self {
            stream,
            connection,
            step: GREETING,
            asked: Instant::now(),
            received: 0,
            resting: false,
        }
    }

    fn begin(&mut self, step: &'static str) {
        self.step = step;
        self.asked = Instant::now();
        self.received = 0;
    }

    /// Logs `message` with the state of the connection.
    fn log(&self, warn: bool, message: &str) {
        let Connection {
            account,
            purpose,
            number,
            opened,
            connections,
        } = &self.connection;
        let open = connections.update(*account, |count| count);
        let age = rounded(opened.elapsed());
        let waited = rounded(self.asked.elapsed());
        let (step, received) = (self.step, self.received);
        // The level is part of a log statement's fixed data, so each level needs its own.
        if warn {
            tracing::warn!(?account, %purpose, connection = number, open, ?age, step, ?waited, received, "{message}");
        } else {
            tracing::info!(?account, %purpose, connection = number, open, ?age, step, ?waited, received, "{message}");
        }
    }

    fn arrived(&mut self, count: usize) {
        if self.received == 0 && !self.resting && self.asked.elapsed() >= SLOW {
            self.log(false, "the IMAP server was slow to answer");
        }
        self.received = self.received.saturating_add(count);
    }

    /// Logs a failed read or write. A timeout becomes a [`Silence`], which names the step;
    /// its kind stays the same, because the `imap` crate looks at that.
    fn failed(&self, error: io::Error) -> io::Error {
        if timed_out(&error) {
            if self.resting {
                return error;
            }
            self.log(true, "no answer from the IMAP server");
            let silence = Silence {
                step: self.step,
                begun: self.received > 0,
            };
            return io::Error::new(error.kind(), silence);
        }
        if error.kind() != io::ErrorKind::Interrupted && self.step != LOGOUT {
            self.log(false, &format!("the IMAP connection broke: {error}"));
        }
        error
    }

    /// Runs a step that comes before the greeting, such as the TLS handshake.
    ///
    /// # Errors
    ///
    /// Returns the step's failure; a timeout names the step.
    pub fn prepare<F>(&mut self, step: &'static str, work: F) -> io::Result<()>
    where
        F: FnOnce(&mut S) -> io::Result<()>,
    {
        self.begin(step);
        work(&mut self.stream).map_err(|error| self.failed(error))?;
        self.begin(GREETING);
        Ok(())
    }
}

impl<S> Read for Traced<S>
where
    S: Read,
{
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self
            .stream
            .read(buffer)
            .map_err(|error| self.failed(error))?;
        if count > 0 {
            self.arrived(count);
        } else if !buffer.is_empty() && self.step != LOGOUT {
            self.log(false, "the IMAP server closed the connection");
        }
        Ok(count)
    }
}

impl<S> Write for Traced<S>
where
    S: Write,
{
    /// Notes which command goes out. The crate buffers a command and writes it whole, or
    /// at least its start, so the name is never split over two calls.
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if let Some(name) = command(data) {
            tracing::trace!(
                account = ?self.connection.account,
                connection = self.connection.number,
                step = self.step,
                until_next = ?rounded(self.asked.elapsed()),
                received = self.received,
                next = name,
                "IMAP command"
            );
            self.begin(name);
        }
        self.stream.write(data).map_err(|error| self.failed(error))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush().map_err(|error| self.failed(error))
    }
}

impl<S> SetReadTimeout for Traced<S>
where
    S: SetReadTimeout,
{
    /// The crate sets a timeout for as long as IDLE waits, and none afterwards.
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> imap::Result<()> {
        self.resting = timeout.is_some();
        self.stream.set_read_timeout(timeout)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::VecDeque;
    use std::sync::OnceLock;

    use super::*;

    /// A server that sends the given pieces, whatever it is asked. `None` is a read that
    /// times out; after the last piece the connection is closed.
    pub(crate) struct Pieces(pub(crate) VecDeque<Option<&'static str>>);

    impl Read for Pieces {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            match self.0.pop_front() {
                Some(Some(piece)) => piece.as_bytes().read(buffer),
                Some(None) => Err(io::ErrorKind::WouldBlock.into()),
                None => Ok(0),
            }
        }
    }

    impl Write for Pieces {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl SetReadTimeout for Pieces {
        fn set_read_timeout(&mut self, _: Option<Duration>) -> imap::Result<()> {
            Ok(())
        }
    }

    /// Collects what is logged.
    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<u8>>>);

    impl Write for Lines {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("log lock").write(data)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Runs `work` and returns everything it logged, down to the most detailed level.
    pub(crate) fn logged<F>(work: F) -> String
    where
        F: FnOnce(),
    {
        // While only one subscriber exists, tracing decides whether a line is wanted by
        // asking the thread that reaches it first, and remembers the answer: a test running
        // beside this one, without a subscriber, would switch the line off here too. A
        // second subscriber that is never dropped makes it ask them all.
        static SECOND: OnceLock<tracing::Dispatch> = OnceLock::new();
        SECOND.get_or_init(|| {
            tracing::Dispatch::new(
                tracing_subscriber::fmt()
                    .with_max_level(tracing::Level::TRACE)
                    .with_writer(io::sink)
                    .finish(),
            )
        });
        let lines = Lines::default();
        let writer = lines.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, work);
        let lines = lines.0.lock().expect("log lock");
        String::from_utf8(lines.clone()).expect("UTF-8")
    }

    fn account(id: &str) -> AccountId {
        id.parse().expect("an id")
    }

    fn connect(
        connections: &Arc<Connections>,
        pieces: impl IntoIterator<Item = Option<&'static str>>,
    ) -> Traced<Pieces> {
        Traced::new(
            Pieces(pieces.into_iter().collect()),
            connections.add(account("1"), Purpose::Work),
        )
    }

    #[test]
    fn commands_are_known_by_name_only() {
        assert_eq!(command(b"a1 LOGIN \"joe\" \"secret\"\r\n"), Some("LOGIN"));
        assert_eq!(command(b"a12 UID FETCH 1:5 (FLAGS)\r\n"), Some("UID FETCH"));
        assert_eq!(command(b"a5 IDLE\r\n"), Some("IDLE"));
        assert_eq!(command(b"DONE\r\n"), Some("DONE"));
        assert_eq!(command(b"a7 LISTEN x\r\n"), Some(OTHER));
        // The rest of a long command, or a message being stored.
        assert_eq!(command(b"a letter to joe"), None);
        assert_eq!(command(b"7,9,12 (FLAGS)\r\n"), None);
        assert_eq!(command(b""), None);
    }

    #[test]
    fn a_login_without_an_answer_is_logged_without_its_password() {
        let connections = Arc::new(Connections::default());
        let _other = connections.add(account("1"), Purpose::Watch);
        let _elsewhere = connections.add(account("2"), Purpose::Watch);

        let log = logged(|| {
            let stream = connect(&connections, [Some("* OK ready\r\n"), None]);
            let mut client = imap::Client::new(stream);
            client.read_greeting().expect("greeted");
            let (error, _client) = client.login("joe", "hunter2").err().expect("silent");
            assert_eq!(
                error.to_string(),
                "the IMAP server did not answer LOGIN in time"
            );
        });

        let warning = log
            .lines()
            .find(|line| line.contains("WARN"))
            .expect("a warning");
        for part in [
            "no answer from the IMAP server",
            "account=AccountId(1)",
            "purpose=work",
            "connection=3",
            "open=2",
            "step=\"LOGIN\"",
            "received=0",
        ] {
            assert!(warning.contains(part), "{part} in {warning}");
        }
        assert!(!log.contains("joe") && !log.contains("hunter2"), "{log}");
    }

    #[test]
    fn an_answer_that_stops_halfway_is_told_apart() {
        let connections = Arc::new(Connections::default());
        let mut stream = connect(&connections, [Some("* 1 FETCH"), None]);
        let mut buffer = [0; 64];

        stream.write_all(b"a4 UID FETCH 1\r\n").expect("sent");
        assert_eq!(stream.read(&mut buffer).expect("a part"), 9);
        let error = stream.read(&mut buffer).expect_err("then nothing");

        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(
            Silence::from_io(&error).expect("a timeout").to_string(),
            "the IMAP server stopped in the middle of its answer to UID FETCH"
        );
    }

    #[test]
    fn silence_during_idle_is_not_logged() {
        let connections = Arc::new(Connections::default());
        let log = logged(|| {
            let mut stream = connect(&connections, [None]);
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .expect("set");
            stream.read(&mut [0; 8]).expect_err("times out");
        });

        assert_eq!(log, "");
    }

    #[test]
    fn a_closed_connection_is_logged_unless_rsmail_logged_out() {
        let connections = Arc::new(Connections::default());
        let closed_after = |command: &'static [u8]| {
            logged(|| {
                let mut stream = connect(&connections, []);
                stream.write_all(command).expect("sent");
                assert_eq!(stream.read(&mut [0; 8]).expect("closed"), 0);
            })
        };

        assert!(closed_after(b"a4 STATUS x\r\n").contains("closed the connection"));
        assert!(!closed_after(b"a4 LOGOUT\r\n").contains("closed the connection"));
    }

    #[test]
    fn a_failed_handshake_names_itself_and_a_good_one_leads_to_the_greeting() {
        let connections = Arc::new(Connections::default());
        let mut stream = connect(&connections, [None]);

        let handshake = stream
            .prepare("the TLS handshake", |_| {
                Err(io::ErrorKind::WouldBlock.into())
            })
            .expect_err("times out");
        stream
            .prepare("the TLS handshake", |_| Ok(()))
            .expect("shaken");
        let greeting = stream.read(&mut [0; 8]).expect_err("times out");

        assert_eq!(
            handshake.to_string(),
            "the IMAP server did not answer the TLS handshake in time"
        );
        assert_eq!(
            greeting.to_string(),
            "the IMAP server did not answer a new connection in time"
        );
    }

    #[test]
    fn closed_connections_are_no_longer_counted() {
        let connections = Arc::new(Connections::default());
        let open = || connections.update(account("1"), |count| count);

        let first = connections.add(account("1"), Purpose::Watch);
        let second = connections.add(account("1"), Purpose::Check);
        assert_eq!(open(), 2);
        drop(first);
        assert_eq!(open(), 1);
        drop(second);
        assert_eq!(open(), 0);
    }

    #[test]
    fn other_failures_are_not_silence() {
        assert_eq!(
            Silence::from_io(&io::ErrorKind::ConnectionReset.into()),
            None
        );
    }
}
