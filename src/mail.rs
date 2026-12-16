//! Talking to mail servers. For now this is only the connection check run when an
//! account is added or edited.

use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use lettre::SmtpTransport;
use lettre::transport::smtp::authentication::Credentials as SmtpCredentials;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use secrecy::ExposeSecret;
use thiserror::Error;

use crate::accounts::Credentials;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// The SMTP port that uses TLS from the first byte. Every other port uses STARTTLS.
const SMTPS_PORT: u16 = 465;

/// A TLS connection to an IMAP server.
type TlsStream = StreamOwned<ClientConnection, TcpStream>;

/// Why a connection check failed. The message is shown to the user.
#[derive(Debug, Error)]
pub enum ProbeError {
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
    /// The IMAP server refused the login or the protocol failed.
    #[error("IMAP: {0}")]
    Imap(#[from] imap::Error),
    /// The SMTP server refused the login or could not be reached.
    #[error("SMTP: {0}")]
    Smtp(#[from] lettre::transport::smtp::Error),
    /// The SMTP server accepted the login but did not answer NOOP.
    #[error("SMTP server did not respond")]
    SmtpNoResponse,
}

/// Checks that rsmail can log in to an account's servers. Workers depend on this trait, not
/// on [`LiveProbe`], so tests can substitute a fake.
pub trait ConnectionProbe: Send + Sync {
    /// Logs in to IMAP, then SMTP.
    ///
    /// # Errors
    ///
    /// Returns the first failure.
    fn check(&self, credentials: &Credentials) -> Result<(), ProbeError>;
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

fn connect_tls(tls: &Arc<ClientConfig>, host: &str, port: u16) -> Result<TlsStream, ProbeError> {
    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|_| ProbeError::ServerName(host.to_owned()))?;
    let tcp = connect_tcp(host, port).map_err(|source| ProbeError::Unreachable {
        host: host.to_owned(),
        port,
        source,
    })?;
    let session = ClientConnection::new(Arc::clone(tls), server_name)?;
    Ok(StreamOwned::new(session, tcp))
}

/// Checks accounts against the real servers.
pub struct LiveProbe {
    tls: Arc<ClientConfig>,
}

impl LiveProbe {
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
        Ok(Self { tls: Arc::new(tls) })
    }

    fn check_imap(&self, credentials: &Credentials) -> Result<(), ProbeError> {
        let stream = connect_tls(&self.tls, &credentials.imap_host, credentials.imap_port)?;
        let mut client = imap::Client::new(stream);
        // The TLS handshake runs here, on the first read.
        client.read_greeting()?;
        // On failure `login` also hands back the client (for a retry); it is not needed.
        let mut session = client
            .login(&credentials.login, credentials.password.expose_secret())
            .map_err(|(error, _client)| error)?;
        session.logout()?;
        Ok(())
    }

    fn check_smtp(credentials: &Credentials) -> Result<(), ProbeError> {
        let builder = match smtp_security(credentials.smtp_port) {
            SmtpSecurity::ImplicitTls => SmtpTransport::relay(&credentials.smtp_host)?,
            SmtpSecurity::StartTls => SmtpTransport::starttls_relay(&credentials.smtp_host)?,
        };
        let transport = builder
            .port(credentials.smtp_port)
            .credentials(SmtpCredentials::new(
                credentials.login.clone(),
                credentials.password.expose_secret().to_owned(),
            ))
            .timeout(Some(IO_TIMEOUT))
            .build();
        // Connects, logs in and sends NOOP.
        if transport.test_connection()? {
            Ok(())
        } else {
            Err(ProbeError::SmtpNoResponse)
        }
    }
}

impl ConnectionProbe for LiveProbe {
    fn check(&self, credentials: &Credentials) -> Result<(), ProbeError> {
        self.check_imap(credentials)?;
        Self::check_smtp(credentials)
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
            login: "joe".to_owned(),
            password: SecretString::from("secret"),
            imap_host: "localhost".to_owned(),
            imap_port,
            smtp_host: "localhost".to_owned(),
            smtp_port: 1,
        }
    }

    fn probe() -> LiveProbe {
        LiveProbe::new().expect("TLS settings build")
    }

    #[test]
    fn smtp_port_465_means_implicit_tls() {
        assert_eq!(smtp_security(465), SmtpSecurity::ImplicitTls);
        assert_eq!(smtp_security(587), SmtpSecurity::StartTls);
        assert_eq!(smtp_security(25), SmtpSecurity::StartTls);
    }

    #[test]
    fn closed_port_is_reported_as_unreachable() {
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("free port")
            .port();

        let error = probe()
            .check(&credentials(port))
            .expect_err("nothing listens");

        assert!(matches!(error, ProbeError::Unreachable { .. }), "{error}");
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

        let error = probe().check(&credentials(port)).expect_err("not TLS");

        assert!(matches!(error, ProbeError::Imap(_)), "{error}");
        server.join().expect("server thread finishes");
    }
}
