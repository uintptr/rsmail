//! Connecting to mail servers: TLS, IMAP login, and the SMTP login check.

use std::error::Error;
use std::fs;
use std::io::{self, Read, Write};
use std::iter;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use imap::extensions::idle::SetReadTimeout;
use lettre::address::Envelope;
use lettre::transport::smtp::authentication::{Credentials as SmtpCredentials, DEFAULT_MECHANISMS};
use lettre::transport::smtp::client::{SmtpConnection, TlsParameters};
use lettre::transport::smtp::extension::ClientId;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use secrecy::ExposeSecret;
use thiserror::Error;

use crate::accounts::Credentials;
use crate::idle::IdleOrder;
use crate::remote::{ImapStore, MailStore};
use crate::traced::{Connections, Purpose, Silence, Traced, timed_out};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a server that accepted a connection may take to begin talking. Much shorter
/// than [`IO_TIMEOUT`]: nothing has been asked of it yet, so a healthy one answers within a
/// second, and one that says nothing now never does. A new connection usually works.
const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
/// The SMTP port that uses TLS from the first byte. Every other port uses STARTTLS.
const SMTPS_PORT: u16 = 465;

/// The bytes sent on a connection that the other side has not acknowledged, from the text of
/// Linux's `/proc/net/tcp` (or `tcp6`). The ports are enough to tell rsmail's connections
/// apart.
fn unacknowledged(table: &str, local_port: u16, remote_port: u16) -> Option<u64> {
    let has_port = |address: Option<&str>, port: u16| {
        address
            .and_then(|address| address.rsplit_once(':'))
            .is_some_and(|(_, found)| u16::from_str_radix(found, 16) == Ok(port))
    };
    // sl  local_address rem_address  st tx_queue:rx_queue ...
    table.lines().find_map(|line| {
        let mut columns = line.split_whitespace().skip(1);
        let ours = has_port(columns.next(), local_port) && has_port(columns.next(), remote_port);
        let (sent, _) = columns.nth(1).filter(|_| ours)?.split_once(':')?;
        u64::from_str_radix(sent, 16).ok()
    })
}

/// Logs whether what was sent on a connection without an answer has arrived: that tells a
/// network that loses packets from a server that ignores the connection. Logs nothing on a
/// system without `/proc`.
fn log_delivery(stream: &TcpStream) {
    let (Ok(local), Ok(remote)) = (stream.local_addr(), stream.peer_addr()) else {
        return;
    };
    let waiting = ["/proc/self/net/tcp", "/proc/self/net/tcp6"]
        .into_iter()
        .filter_map(|path| fs::read_to_string(path).ok())
        .find_map(|table| unacknowledged(&table, local.port(), remote.port()));
    match waiting {
        Some(0) => tracing::warn!(%remote, "the server received what was sent, and says nothing"),
        Some(bytes) => tracing::warn!(
            %remote,
            bytes,
            "what was sent does not reach the server: packets are getting lost"
        ),
        None => {}
    }
}

/// A TLS connection to an IMAP server.
///
/// A wrapper rather than a type alias so it can implement the `imap` crate's
/// `SetReadTimeout` trait, which IDLE needs: Rust only allows implementing a trait for a type
/// when either one is defined in this crate (the "orphan rule").
pub struct TlsStream(StreamOwned<ClientConnection, TcpStream>);

/// An IMAP connection as rsmail uses it: encrypted, tracked for the log, and with IDLE's
/// answers put in order.
pub type ImapStream = IdleOrder<Traced<TlsStream>>;

impl TlsStream {
    /// Sets up the encryption, which would otherwise happen on the first read. From then on
    /// the server has the normal I/O timeout to answer.
    fn handshake(&mut self) -> io::Result<()> {
        let done = self.0.conn.complete_io(&mut self.0.sock);
        if done.as_ref().is_err_and(timed_out) {
            log_delivery(&self.0.sock);
        }
        done?;
        self.0.sock.set_read_timeout(Some(IO_TIMEOUT))
    }
}

impl Read for TlsStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.read(buffer)
    }
}

impl Write for TlsStream {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl SetReadTimeout for TlsStream {
    /// IDLE sets its own timeout while waiting and passes `None` afterwards, which would
    /// mean "block forever"; that restores the normal I/O timeout instead.
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> imap::Result<()> {
        self.0
            .sock
            .set_read_timeout(Some(timeout.unwrap_or(IO_TIMEOUT)))
            .map_err(imap::Error::Io)
    }
}

/// A failure talking to a mail server. The message is shown to the user.
#[derive(Debug, Error)]
pub enum MailError {
    /// DNS lookup or TCP connect failed.
    #[error("cannot reach IMAP server {host}:{port}: {source}")]
    Unreachable {
        /// IMAP server name.
        host: String,
        /// IMAP port.
        port: u16,
        /// The underlying I/O error.
        source: io::Error,
    },
    /// The host is not usable as a TLS server name.
    #[error("{0:?} is not a valid server name")]
    ServerName(String),
    /// The TLS session could not be set up.
    #[error("IMAP TLS: {0}")]
    Tls(#[from] rustls::Error),
    /// The IMAP server refused the user name or password. Retrying will not help, and
    /// too many attempts can get an account locked.
    #[error("IMAP login refused: {0}")]
    LoginRefused(String),
    /// The IMAP server went silent: a read or write ran into the I/O timeout. The system
    /// reports that as "Resource temporarily unavailable", which explains nothing.
    #[error(transparent)]
    NoAnswer(Silence),
    /// The IMAP server ended the connection, in its own words.
    #[error("the IMAP server ended the connection: {0}")]
    Goodbye(String),
    /// An IMAP command failed. Not marked as the error's source: the message holds it
    /// already, and the log would say it twice.
    #[error("IMAP: {0}")]
    Imap(imap::Error),
    /// The server refused to open a folder, e.g. because it was deleted meanwhile.
    #[error("cannot open folder {folder}: {reason}")]
    FolderUnavailable {
        /// The folder's name on the server.
        folder: String,
        /// The server's answer.
        reason: String,
    },
    /// The server refused to create, rename or delete a folder.
    #[error("The mail server refused: {0}")]
    FolderRefused(String),
    /// A folder could not be deleted, and the messages moved out of it for that could not
    /// all be put back. Holds what stopped the deletion.
    #[error("{0}. Some of its messages may now be in Trash.")]
    LeftInTrash(Box<MailError>),
    /// The SMTP server refused the login or could not be reached.
    #[error("SMTP: {0}")]
    Smtp(#[from] lettre::transport::smtp::Error),
    /// The settings of the connection to the SMTP server could not be changed.
    #[error("SMTP: {0}")]
    SmtpSocket(io::Error),
    /// The SMTP server went silent, like [`MailError::NoAnswer`] for IMAP.
    #[error("the SMTP server did not answer {0} in time")]
    SmtpNoAnswer(&'static str),
    /// The SMTP server accepted the login but did not answer NOOP.
    #[error("SMTP server did not respond")]
    SmtpNoResponse,
}

impl From<imap::Error> for MailError {
    fn from(error: imap::Error) -> Self {
        let silence = match &error {
            imap::Error::Io(io) => Silence::from_io(io),
            _ => None,
        };
        silence.map_or_else(|| Self::Imap(error), Self::NoAnswer)
    }
}

impl MailError {
    /// Whether the SMTP server failed, rather than the IMAP server.
    pub fn is_smtp(&self) -> bool {
        matches!(
            self,
            Self::Smtp(_) | Self::SmtpSocket(_) | Self::SmtpNoAnswer(_) | Self::SmtpNoResponse
        )
    }

    /// Whether the connection was lost on the way: the server may or may not have done what
    /// it was asked.
    pub fn is_lost(&self) -> bool {
        matches!(
            self,
            Self::NoAnswer(_)
                | Self::Goodbye(_)
                | Self::Imap(
                    imap::Error::Io(_) | imap::Error::ConnectionLost | imap::Error::Bye(_)
                )
        )
    }

    /// Whether the IMAP server could not even be logged in to, so it was asked nothing.
    pub fn is_no_session(&self) -> bool {
        matches!(
            self,
            Self::Unreachable { .. } | Self::ServerName(_) | Self::Tls(_) | Self::LoginRefused(_)
        )
    }

    /// Whether the server said nothing at all, rather than something unwelcome.
    fn is_silence(&self) -> bool {
        matches!(self, Self::NoAnswer(_) | Self::SmtpNoAnswer(_))
    }

    /// Whether an SMTP failure may be gone on the next try. A refused login is not: it
    /// needs the user, and trying it again and again can get an account locked.
    pub fn smtp_may_recover(&self) -> bool {
        match self {
            Self::Smtp(error) => !error.is_permanent() && !error.is_client(),
            _ => self.is_smtp(),
        }
    }

    /// An SMTP failure while the server was to answer `step`.
    fn smtp(step: &'static str, error: lettre::transport::smtp::Error) -> Self {
        let silent = iter::successors(error.source(), |&cause| cause.source())
            .filter_map(|cause| cause.downcast_ref::<io::Error>())
            .any(timed_out);
        if silent {
            Self::SmtpNoAnswer(step)
        } else {
            Self::Smtp(error)
        }
    }
}

/// Opens connections to an account's servers. Workers depend on this trait, not on
/// [`LiveConnector`], so tests can substitute an in-memory server.
pub trait MailConnector: Send + Sync {
    /// Logs in to IMAP, then SMTP, and disconnects.
    ///
    /// # Errors
    ///
    /// Returns the first failure.
    fn check(&self, credentials: &Credentials) -> Result<(), MailError>;

    /// Logs in to IMAP and returns the session.
    ///
    /// # Arguments
    ///
    /// * `credentials` - The account's login and IMAP server
    /// * `purpose` - What the session is for; the log tells an account's connections apart
    ///   by it
    ///
    /// # Errors
    ///
    /// Returns the connection or login failure.
    fn open_store(
        &self,
        credentials: &Credentials,
        purpose: Purpose,
    ) -> Result<Box<dyn MailStore>, MailError>;

    /// Sends a message over SMTP.
    ///
    /// # Arguments
    ///
    /// * `credentials` - The account's login and SMTP server
    /// * `envelope` - Sender and every recipient, Bcc included
    /// * `message` - The message as it goes out (without a Bcc header)
    ///
    /// # Errors
    ///
    /// Returns the SMTP failure: the server could not be reached, refused the login, or
    /// refused the message or a recipient.
    fn send(
        &self,
        credentials: &Credentials,
        envelope: &Envelope,
        message: &[u8],
    ) -> Result<(), MailError>;
}

/// How an SMTP connection is secured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SmtpSecurity {
    /// TLS from the first byte (port 465).
    ImplicitTls,
    /// Plain connection upgraded with STARTTLS (usually 587); refused if not offered.
    StartTls,
}

fn smtp_security(port: u16) -> SmtpSecurity {
    if port == SMTPS_PORT {
        SmtpSecurity::ImplicitTls
    } else {
        SmtpSecurity::StartTls
    }
}

/// Runs `connect`, and once more if the server accepted the connection and then said
/// nothing. Only for the steps before the login, which can be repeated safely.
fn connect_twice<T, F>(connect: F) -> Result<T, MailError>
where
    F: Fn() -> Result<T, MailError>,
{
    match connect() {
        Err(error) if error.is_silence() => {
            tracing::info!("trying again on a new connection: {error}");
            connect()
        }
        outcome => outcome,
    }
}

/// Connects to the first reachable address of `host`, with timeouts on connect, read (at
/// first `setup_timeout`) and write so a dead server cannot hang a worker.
fn connect_tcp(host: &str, port: u16, setup_timeout: Duration) -> io::Result<TcpStream> {
    let mut last_error = None;
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
            Ok(stream) => {
                stream.set_read_timeout(Some(setup_timeout))?;
                stream.set_write_timeout(Some(IO_TIMEOUT))?;
                return Ok(stream);
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error
        .unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the name has no addresses")))
}

/// Connects to the real servers.
pub struct LiveConnector {
    tls: Arc<ClientConfig>,
    connections: Arc<Connections>,
    /// [`SETUP_TIMEOUT`], or less in tests.
    setup_timeout: Duration,
}

impl LiveConnector {
    /// Builds the TLS settings used for IMAP: the aws-lc-rs crypto provider (the same one
    /// lettre uses) and the bundled Mozilla root certificates.
    ///
    /// # Errors
    ///
    /// Returns a rustls error if the provider supports no safe protocol version.
    pub fn new() -> Result<Self, rustls::Error> {
        let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
        Ok(Self {
            tls: Arc::new(tls),
            connections: Arc::default(),
            setup_timeout: SETUP_TIMEOUT,
        })
    }

    fn connect_tls(&self, host: &str, port: u16) -> Result<TlsStream, MailError> {
        let server_name = ServerName::try_from(host.to_owned())
            .map_err(|_| MailError::ServerName(host.to_owned()))?;
        let tcp = connect_tcp(host, port, self.setup_timeout).map_err(|source| {
            MailError::Unreachable {
                host: host.to_owned(),
                port,
                source,
            }
        })?;
        let session = ClientConnection::new(Arc::clone(&self.tls), server_name)?;
        Ok(TlsStream(StreamOwned::new(session, tcp)))
    }

    /// Opens an encrypted connection to the IMAP server.
    fn connect_imap(
        &self,
        credentials: &Credentials,
        purpose: Purpose,
    ) -> Result<Traced<TlsStream>, MailError> {
        let stream = self.connect_tls(&credentials.imap_host, credentials.imap_port)?;
        let connection = self.connections.add(credentials.account, purpose);
        let mut stream = Traced::new(stream, connection);
        stream
            .prepare("the TLS handshake", TlsStream::handshake)
            .map_err(imap::Error::Io)?;
        Ok(stream)
    }

    fn login(
        &self,
        credentials: &Credentials,
        purpose: Purpose,
    ) -> Result<imap::Session<ImapStream>, MailError> {
        let stream = connect_twice(|| self.connect_imap(credentials, purpose))?;
        let mut client = imap::Client::new(IdleOrder::new(stream));
        client.read_greeting()?;
        // On failure `login` also hands back the client (for a retry); it is not needed.
        client
            .login(&credentials.login, credentials.password.expose_secret())
            .map_err(|(error, _client)| match error {
                imap::Error::No(no) => MailError::LoginRefused(no.to_string()),
                other => other.into(),
            })
    }

    /// Opens an encrypted connection to the SMTP server, up to its answer to EHLO.
    fn connect_smtp(&self, credentials: &Credentials) -> Result<SmtpConnection, MailError> {
        let failed = |error| MailError::smtp("a new connection", error);
        let tls = TlsParameters::new(credentials.smtp_host.clone())?;
        let implicit = smtp_security(credentials.smtp_port) == SmtpSecurity::ImplicitTls;
        let hello = ClientId::default();
        let mut connection = SmtpConnection::connect(
            (credentials.smtp_host.as_str(), credentials.smtp_port),
            Some(self.setup_timeout),
            &hello,
            implicit.then_some(&tls),
            None,
        )
        .map_err(failed)?;
        if !implicit {
            // Fails if the server does not offer it: the password never goes out in clear.
            connection.starttls(&tls, &hello).map_err(failed)?;
        }
        Ok(connection)
    }

    fn login_smtp(&self, credentials: &Credentials) -> Result<SmtpConnection, MailError> {
        let mut connection = connect_twice(|| self.connect_smtp(credentials))?;
        connection
            .set_timeout(Some(IO_TIMEOUT))
            .map_err(MailError::SmtpSocket)?;
        let login = SmtpCredentials::new(
            credentials.login.clone(),
            credentials.password.expose_secret().to_owned(),
        );
        connection
            .auth(DEFAULT_MECHANISMS, &login)
            .map_err(|error| MailError::smtp("the login", error))?;
        Ok(connection)
    }

    fn check_smtp(&self, credentials: &Credentials) -> Result<(), MailError> {
        let mut connection = self.login_smtp(credentials)?;
        // Sends NOOP.
        if !connection.test_connected() {
            return Err(MailError::SmtpNoResponse);
        }
        connection.abort();
        Ok(())
    }
}

impl MailConnector for LiveConnector {
    fn check(&self, credentials: &Credentials) -> Result<(), MailError> {
        self.login(credentials, Purpose::Check)?.logout()?;
        self.check_smtp(credentials)
    }

    fn open_store(
        &self,
        credentials: &Credentials,
        purpose: Purpose,
    ) -> Result<Box<dyn MailStore>, MailError> {
        let session = self.login(credentials, purpose)?;
        Ok(Box::new(ImapStore::start(session)?))
    }

    fn send(
        &self,
        credentials: &Credentials,
        envelope: &Envelope,
        message: &[u8],
    ) -> Result<(), MailError> {
        let mut connection = self.login_smtp(credentials)?;
        connection
            .send(envelope, message)
            .map_err(|error| MailError::smtp("the message", error))?;
        // Says goodbye. The message is accepted, so a failure here is of no interest.
        connection.abort();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use secrecy::SecretString;

    use super::*;
    use crate::traced::tests::logged;

    fn credentials(imap_port: u16) -> Credentials {
        Credentials {
            account: "1".parse().expect("an id"),
            login: "joe".to_owned(),
            password: SecretString::from("secret"),
            imap_host: "localhost".to_owned(),
            imap_port,
            smtp_host: "localhost".to_owned(),
            smtp_port: 1,
        }
    }

    fn connector() -> LiveConnector {
        LiveConnector {
            setup_timeout: Duration::from_millis(50),
            ..LiveConnector::new().expect("TLS settings build")
        }
    }

    /// Runs `client` against a server that says `greeting` to every connection and nothing
    /// after it. Returns what `client` gave and how many connections it opened.
    fn with_server<T, F>(greeting: &str, client: F) -> (T, usize)
    where
        F: FnOnce(u16) -> T,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener binds");
        listener.set_nonblocking(true).expect("set");
        let port = listener.local_addr().expect("bound address").port();
        let done = AtomicBool::new(false);
        thread::scope(|scope| {
            let server = scope.spawn(|| {
                // Kept until the end: dropping a connection would close it.
                let mut open = Vec::new();
                loop {
                    // Read first, so a connection made just before the end is counted.
                    let last = done.load(Ordering::SeqCst);
                    while let Ok((mut stream, _)) = listener.accept() {
                        let _ = stream.write_all(greeting.as_bytes());
                        open.push(stream);
                    }
                    if last {
                        return open.len();
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            });
            let outcome = client(port);
            done.store(true, Ordering::SeqCst);
            (outcome, server.join().expect("server thread finishes"))
        })
    }

    fn smtp_credentials(smtp_port: u16) -> Credentials {
        Credentials {
            smtp_port,
            ..credentials(1)
        }
    }

    #[test]
    fn smtp_port_465_means_implicit_tls() {
        assert_eq!(smtp_security(465), SmtpSecurity::ImplicitTls);
        assert_eq!(smtp_security(587), SmtpSecurity::StartTls);
        assert_eq!(smtp_security(25), SmtpSecurity::StartTls);
    }

    #[test]
    fn a_silent_server_is_described_in_words() {
        for kind in [io::ErrorKind::WouldBlock, io::ErrorKind::TimedOut] {
            let error = MailError::from(imap::Error::Io(kind.into()));

            assert!(matches!(error, MailError::NoAnswer(_)), "{error}");
            assert_eq!(
                error.to_string(),
                "the IMAP server did not answer a command in time"
            );
        }
        let reset = imap::Error::Io(io::ErrorKind::ConnectionReset.into());
        assert!(matches!(MailError::from(reset), MailError::Imap(_)));
    }

    #[test]
    fn a_server_silent_from_the_start_gets_one_more_connection() {
        let ((imap, smtp), log) = {
            let mut outcome = None;
            let log = logged(|| {
                let imap = with_server("", |port| {
                    connector()
                        .open_store(&credentials(port), Purpose::Watch)
                        .err()
                });
                let smtp = with_server("", |port| {
                    connector().check_smtp(&smtp_credentials(port)).err()
                });
                outcome = Some((imap, smtp));
            });
            (outcome.expect("ran"), log)
        };

        let (imap_error, imap_connections) = imap;
        assert_eq!(
            imap_error.expect("silence").to_string(),
            "the IMAP server did not answer the TLS handshake in time"
        );
        assert_eq!(imap_connections, 2);
        let (smtp_error, smtp_connections) = smtp;
        let smtp_error = smtp_error.expect("silence");
        assert_eq!(
            smtp_error.to_string(),
            "the SMTP server did not answer a new connection in time"
        );
        assert!(smtp_error.is_smtp() && smtp_error.smtp_may_recover());
        assert_eq!(smtp_connections, 2);
        assert_eq!(log.matches("trying again on a new connection").count(), 2);
        #[cfg(target_os = "linux")]
        assert_eq!(
            log.matches("the server received what was sent, and says nothing")
                .count(),
            2,
            "{log}"
        );
    }

    #[test]
    fn only_silence_is_tried_again_and_only_once() {
        let tries = Cell::new(0);
        let attempt = |outcomes: [Result<&'static str, MailError>; 2]| {
            tries.set(0);
            let outcomes = Cell::new(outcomes.into_iter());
            connect_twice(|| {
                tries.set(tries.get() + 1);
                let mut left = outcomes.replace([Ok(""), Ok("")].into_iter());
                let next = left.next().expect("at most two tries");
                outcomes.set(left);
                next
            })
        };
        let silence = || Err(MailError::SmtpNoAnswer("a new connection"));

        assert_eq!(attempt([silence(), Ok("second")]).expect("works"), "second");
        assert_eq!(tries.get(), 2);
        assert!(attempt([silence(), silence()]).is_err());
        assert_eq!(tries.get(), 2);
        let refused = Err(MailError::LoginRefused("no".to_owned()));
        assert!(attempt([refused, Ok("second")]).is_err());
        assert_eq!(tries.get(), 1);
    }

    #[test]
    fn a_refusal_by_the_smtp_server_is_not_taken_for_a_passing_failure() {
        let refusal = |greeting| {
            let (error, connections) = with_server(greeting, |port| {
                connector().check_smtp(&smtp_credentials(port)).err()
            });
            assert_eq!(connections, 1, "a refusal is an answer: no second try");
            error.expect("refused")
        };

        let busy = refusal("421 4.7.0 Too busy\r\n");
        assert!(busy.smtp_may_recover(), "{busy}");
        let banned = refusal("554 5.7.1 Go away\r\n");
        assert!(!banned.smtp_may_recover(), "{banned}");
        assert!(banned.to_string().contains("Go away"), "{banned}");
        let unreachable = MailError::NoAnswer(
            Silence::from_io(&io::ErrorKind::WouldBlock.into()).expect("a timeout"),
        );
        assert!(
            !unreachable.smtp_may_recover(),
            "IMAP is looked after elsewhere"
        );
    }

    #[test]
    fn unacknowledged_bytes_are_read_from_the_connection_table() {
        // Local port 0x9C40 = 40000, remote port 0x03E1 = 993.
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when\n   \
             0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000\n   \
             1: 020200C0:9C41 010200C0:03E1 01 00000000:00000000 00:00000000 00000000\n   \
             2: 020200C0:9C40 010200C0:03E1 01 00000603:00000000 01:00000014 00000003\n";

        assert_eq!(unacknowledged(table, 40000, 993), Some(1539));
        assert_eq!(unacknowledged(table, 40001, 993), Some(0));
        assert_eq!(unacknowledged(table, 40000, 465), None);
        assert_eq!(unacknowledged("", 40000, 993), None);
    }

    #[test]
    fn closed_port_is_reported_as_unreachable() {
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("free port")
            .port();

        let error = connector()
            .check(&credentials(port))
            .expect_err("nothing listens");

        assert!(matches!(error, MailError::Unreachable { .. }), "{error}");
    }

    #[test]
    fn plaintext_server_fails_the_tls_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener binds");
        let port = listener.local_addr().expect("bound address").port();
        let server = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.write_all(b"* OK plaintext IMAP\r\n");
            }
        });

        let error = connector()
            .open_store(&credentials(port), Purpose::Work)
            .err()
            .expect("not TLS");

        assert!(matches!(error, MailError::Imap(_)), "{error}");
        server.join().expect("server thread finishes");
    }
}
