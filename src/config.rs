//! Server settings, read once at startup from the environment (and `.env`).
//!
//! Only server-wide settings live here. Mail accounts are stored in the database and are
//! added from the web UI.

use std::env;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ipnet::IpNet;
use secrecy::SecretBox;
use thiserror::Error;

use crate::crypto::KEY_LEN;

const SECRET_KEY: &str = "RSMAIL_SECRET_KEY";
const DB_PATH: &str = "RSMAIL_DB_PATH";
const BIND: &str = "RSMAIL_BIND";
const TRUSTED_PROXIES: &str = "RSMAIL_TRUSTED_PROXIES";
const PUBLIC_URL: &str = "RSMAIL_PUBLIC_URL";
const LOGOUT_URL: &str = "RSMAIL_LOGOUT_URL";
const DEV_USER: &str = "RSMAIL_DEV_USER";

const DEFAULT_DB_PATH: &str = "/data/rsmail.db";
const DEFAULT_BIND: &str = "0.0.0.0:8080";

/// A missing or malformed setting.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    /// A required variable is unset or empty.
    #[error("{0} is not set")]
    Missing(&'static str),
    /// A variable is set but cannot be used.
    #[error("{name} is invalid: {reason}")]
    Invalid {
        /// Name of the environment variable.
        name: &'static str,
        /// What is wrong with its value.
        reason: String,
    },
}

/// Server settings.
#[derive(Debug)]
pub struct Config {
    /// Key that encrypts stored mail passwords.
    pub secret_key: SecretBox<[u8; KEY_LEN]>,
    /// SQLite database file.
    pub db_path: PathBuf,
    /// Address the HTTP server listens on.
    pub bind: SocketAddr,
    /// Networks allowed to connect and to assert `Remote-User`, i.e. the reverse proxy.
    pub trusted_proxies: Vec<IpNet>,
    /// `scheme://host[:port]` the browser uses. Requests that change state must carry it
    /// as their `Origin`.
    pub public_origin: String,
    /// Where "Log out" sends the browser (Authelia's logout page).
    pub logout_url: String,
    /// Debug builds only: user name assumed when a request has no `Remote-User` header.
    pub dev_user: Option<String>,
}

fn invalid<R>(name: &'static str, reason: R) -> ConfigError
where
    R: ToString,
{
    ConfigError::Invalid {
        name,
        reason: reason.to_string(),
    }
}

fn parse_secret_key(raw: &str) -> Result<SecretBox<[u8; KEY_LEN]>, ConfigError> {
    let bytes = STANDARD
        .decode(raw.trim())
        .map_err(|error| invalid(SECRET_KEY, error))?;
    let key: [u8; KEY_LEN] = bytes.as_slice().try_into().map_err(|_| {
        invalid(
            SECRET_KEY,
            format!("must decode to {KEY_LEN} bytes, got {}", bytes.len()),
        )
    })?;
    Ok(SecretBox::new(Box::new(key)))
}

/// Parses a comma-separated list of CIDRs or bare addresses (a bare address is a /32 or
/// /128 network).
fn parse_proxies(raw: &str) -> Result<Vec<IpNet>, ConfigError> {
    let proxies = raw
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            entry
                .parse::<IpNet>()
                .or_else(|_| entry.parse::<IpAddr>().map(IpNet::from))
                .map_err(|_| invalid(TRUSTED_PROXIES, format!("{entry:?} is not an IP or CIDR")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if proxies.is_empty() {
        return Err(invalid(TRUSTED_PROXIES, "list at least one address"));
    }
    Ok(proxies)
}

/// Reduces a URL to the origin a browser sends: lowercase `scheme://host[:port]`.
fn parse_origin(raw: &str) -> Result<String, ConfigError> {
    let (scheme, rest) = raw
        .trim()
        .split_once("://")
        .ok_or_else(|| invalid(PUBLIC_URL, "must start with http:// or https://"))?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(invalid(PUBLIC_URL, "must start with http:// or https://"));
    }
    let authority = rest
        .split_once('/')
        .map_or(rest, |(authority, _)| authority);
    if authority.is_empty() {
        return Err(invalid(PUBLIC_URL, "has no host"));
    }
    Ok(format!("{scheme}://{}", authority.to_ascii_lowercase()))
}

impl Config {
    /// Builds the configuration from a variable lookup. Tests use this to supply variables
    /// without touching the process environment.
    fn from_lookup<F>(lookup: F) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        // Empty values count as unset, so `NAME=` in .env falls back to the default.
        let get = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
        let required = |name: &'static str| get(name).ok_or(ConfigError::Missing(name));

        let bind = get(BIND).unwrap_or_else(|| DEFAULT_BIND.to_owned());
        Ok(Self {
            secret_key: parse_secret_key(&required(SECRET_KEY)?)?,
            db_path: PathBuf::from(get(DB_PATH).unwrap_or_else(|| DEFAULT_DB_PATH.to_owned())),
            bind: bind.trim().parse().map_err(|error| invalid(BIND, error))?,
            trusted_proxies: parse_proxies(&required(TRUSTED_PROXIES)?)?,
            public_origin: parse_origin(&required(PUBLIC_URL)?)?,
            logout_url: required(LOGOUT_URL)?.trim().to_owned(),
            // `cfg!` is a compile-time constant: release builds never read this variable.
            dev_user: if cfg!(debug_assertions) {
                get(DEV_USER).map(|user| user.trim().to_owned())
            } else {
                None
            },
        })
    }

    /// Reads the configuration from the process environment.
    ///
    /// # Returns
    ///
    /// The parsed settings, with defaults for `RSMAIL_DB_PATH` (`/data/rsmail.db`) and
    /// `RSMAIL_BIND` (`0.0.0.0:8080`).
    ///
    /// # Errors
    ///
    /// Returns `ConfigError::Missing` for an unset required variable and
    /// `ConfigError::Invalid` for a value that cannot be parsed.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| env::var(name).ok())
    }
}

/// Settings for tests: proxies in 10.0.0.0/8, origin `https://mail.example.com`.
#[cfg(test)]
pub fn test_config() -> Config {
    Config {
        secret_key: SecretBox::new(Box::new([0; KEY_LEN])),
        db_path: PathBuf::from(":memory:"),
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        trusted_proxies: vec!["10.0.0.0/8".parse().expect("valid CIDR")],
        public_origin: "https://mail.example.com".to_owned(),
        logout_url: "https://auth.example.com/logout?rd=a&b".to_owned(),
        dev_user: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use secrecy::ExposeSecret;

    use super::*;

    const KEY_B64: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

    fn config_with(overrides: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let mut vars: HashMap<String, String> = [
            (SECRET_KEY, KEY_B64),
            (TRUSTED_PROXIES, "172.18.0.0/16"),
            (PUBLIC_URL, "https://mail.example.com"),
            (LOGOUT_URL, "https://auth.example.com/logout"),
        ]
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
        for (name, value) in overrides {
            vars.insert((*name).to_owned(), (*value).to_owned());
        }
        Config::from_lookup(|name| vars.get(name).cloned())
    }

    #[test]
    fn minimal_environment_uses_defaults() {
        let config = config_with(&[]).expect("valid config");

        assert_eq!(config.secret_key.expose_secret()[31], 31);
        assert_eq!(config.db_path, PathBuf::from(DEFAULT_DB_PATH));
        assert_eq!(config.bind.to_string(), DEFAULT_BIND);
        assert_eq!(config.public_origin, "https://mail.example.com");
        assert_eq!(config.dev_user, None);
    }

    #[test]
    fn missing_required_variable_is_reported_by_name() {
        let error = config_with(&[(SECRET_KEY, "  ")]).expect_err("empty key");

        assert_eq!(error, ConfigError::Missing(SECRET_KEY));
    }

    #[test]
    fn secret_key_must_be_32_bytes() {
        let error = config_with(&[(SECRET_KEY, "c2hvcnQ=")]).expect_err("short key");

        assert!(matches!(
            error,
            ConfigError::Invalid {
                name: SECRET_KEY,
                ..
            }
        ));
    }

    #[test]
    fn proxies_accept_cidrs_and_bare_addresses() {
        let config = config_with(&[(TRUSTED_PROXIES, "10.0.0.0/8, 127.0.0.1,::1")]).expect("valid");

        let proxies: Vec<String> = config
            .trusted_proxies
            .iter()
            .map(IpNet::to_string)
            .collect();
        assert_eq!(proxies, ["10.0.0.0/8", "127.0.0.1/32", "::1/128"]);
        assert!(config_with(&[(TRUSTED_PROXIES, "proxy")]).is_err());
        assert!(config_with(&[(TRUSTED_PROXIES, " , ")]).is_err());
    }

    #[test]
    fn public_url_is_reduced_to_its_origin() {
        assert_eq!(
            parse_origin("HTTPS://Mail.Example.com:8443/inbox/"),
            Ok("https://mail.example.com:8443".to_owned())
        );
        assert!(parse_origin("mail.example.com").is_err());
        assert!(parse_origin("ftp://mail.example.com").is_err());
        assert!(parse_origin("https:///path").is_err());
    }

    #[test]
    fn dev_user_is_read_in_debug_builds() {
        let config = config_with(&[(DEV_USER, " joe ")]).expect("valid");

        let expected = cfg!(debug_assertions).then(|| "joe".to_owned());
        assert_eq!(config.dev_user, expected);
    }
}
