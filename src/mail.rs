//! Connecting to mail servers: TLS, IMAP login, and the SMTP login check.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use imap::extensions::idle::SetReadTimeout;
use lettre::address::Envelope;
use lettre::transport::smtp::authentication::Credentials as SmtpCredentials;
use lettre::{SmtpTransport, Transport};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use secrecy::ExposeSecret;
use thiserror::Error;

use crate::accounts::Credentials;
use crate::idle::IdleOrder;
use crate::remote::{ImapStore, MailStore};
use crate::traced::{Connections, Purpose, Silence, Traced};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(60);
/// The SMTP port that uses TLS from the first byte. Every other port uses STARTTLS.
const SMTPS_PORT: u16 = 465;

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
    /// Sets up the encryption, which would otherwise happen on the first read.
    fn handshake(&mut self) -> io::Result<()> {
        self.0.conn.complete_io(&mut self.0.sock).map(drop)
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
    /// The SMTP server refused the login or could not be reached.
    #[error("SMTP: {0}")]
    Smtp(#[from] lettre::transport::smtp::Error),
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
        matches!(self, Self::Smtp(_) | Self::SmtpNoResponse)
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

/// Connects to the first reachable address of `host`, with timeouts on connect, read and
/// write so a dead server cannot hang a worker.
fn connect_tcp(host: &str, port: u16) -> io::Result<TcpStream> {
    let mut last_error = None;
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
            Ok(stream) => {
                stream.set_read_timeout(Some(IO_TIMEOUT))?;
                stream.set_write_timeout(Some(IO_TIMEOUT))?;
                return Ok(stream);
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error
        .unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the name has no addresses")))
}

fn connect_tls(tls: &Arc<ClientConfig>, host: &str, port: u16) -> Result<TlsStream, MailError> {
    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|_| MailError::ServerName(host.to_owned()))?;
    let tcp = connect_tcp(host, port).map_err(|source| MailError::Unreachable {
        host: host.to_owned(),
        port,
        source,
    })?;
    let session = ClientConnection::new(Arc::clone(tls), server_name)?;
    Ok(TlsStream(StreamOwned::new(session, tcp)))
}

/// Connects to the real servers.
pub struct LiveConnector {
    tls: Arc<ClientConfig>,
    connections: Arc<Connections>,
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
        })
    }

    fn login(
        &self,
        credentials: &Credentials,
        purpose: Purpose,
    ) -> Result<imap::Session<ImapStream>, MailError> {
        let stream = connect_tls(&self.tls, &credentials.imap_host, credentials.imap_port)?;
        let connection = self.connections.add(credentials.account, purpose);
        let mut stream = Traced::new(stream, connection);
        stream
            .prepare("the TLS handshake", TlsStream::handshake)
            .map_err(imap::Error::Io)?;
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

    fn smtp_transport(credentials: &Credentials) -> Result<SmtpTransport, MailError> {
        let builder = match smtp_security(credentials.smtp_port) {
            SmtpSecurity::ImplicitTls => SmtpTransport::relay(&credentials.smtp_host)?,
            SmtpSecurity::StartTls => SmtpTransport::starttls_relay(&credentials.smtp_host)?,
        };
        Ok(builder
            .port(credentials.smtp_port)
            .credentials(SmtpCredentials::new(
                credentials.login.clone(),
                credentials.password.expose_secret().to_owned(),
            ))
            .timeout(Some(IO_TIMEOUT))
            .build())
    }

    fn check_smtp(credentials: &Credentials) -> Result<(), MailError> {
        let transport = Self::smtp_transport(credentials)?;
        // Connects, logs in and sends NOOP.
        if transport.test_connection()? {
            Ok(())
        } else {
            Err(MailError::SmtpNoResponse)
        }
    }
}

impl MailConnector for LiveConnector {
    fn check(&self, credentials: &Credentials) -> Result<(), MailError> {
        self.login(credentials, Purpose::Check)?.logout()?;
        Self::check_smtp(credentials)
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
        Self::smtp_transport(credentials)?.send_raw(envelope, message)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::TcpListener;
    use std::thread;

    use secrecy::SecretString;

    use super::*;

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
        LiveConnector::new().expect("TLS settings build")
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
