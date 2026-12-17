//! Authelia forward auth: checking who made a request and whether to trust it.
//!
//! The reverse proxy asks Authelia to authenticate every request and passes the user name
//! in `Remote-User`. rsmail trusts that header only from `RSMAIL_TRUSTED_PROXIES`.

use rouille::Request;
use rusqlite::{Connection, OptionalExtension};

use crate::config::Config;
use crate::db::UserId;
use crate::error::AppError;

/// Rejects a request that changes state, or opens a WebSocket, unless its `Origin` is
/// rsmail's own. Browsers always send `Origin` on these, so a missing header means the
/// request did not come from rsmail's page.
fn check_origin(request: &Request, config: &Config) -> Result<(), AppError> {
    let reads_only = matches!(request.method(), "GET" | "HEAD");
    if reads_only && request.header("Upgrade").is_none() {
        return Ok(());
    }
    match request.header("Origin") {
        Some(origin) if origin.eq_ignore_ascii_case(&config.public_origin) => Ok(()),
        origin => {
            // Usually the page was opened under another address than RSMAIL_PUBLIC_URL.
            tracing::warn!(
                ?origin,
                expected = config.public_origin,
                method = request.method(),
                url = request.url(),
                "refused: the request's Origin is not RSMAIL_PUBLIC_URL"
            );
            Err(AppError::Forbidden)
        }
    }
}

/// The user name asserted by the proxy, or the debug-build `RSMAIL_DEV_USER`.
fn username<'a>(request: &'a Request, config: &'a Config) -> Result<&'a str, AppError> {
    let asserted = request
        .header("Remote-User")
        .map(str::trim)
        .filter(|name| !name.is_empty());
    if let Some(name) = asserted.or(config.dev_user.as_deref()) {
        return Ok(name);
    }
    // Authelia only answers the proxy's check; the proxy itself must copy Authelia's
    // Remote-User onto the request it forwards. A proxy that skips that step sends every
    // signed-in request here.
    tracing::warn!(
        method = request.method(),
        url = request.url(),
        "refused: no Remote-User header; the proxy must pass on Authelia's Remote-User"
    );
    Err(AppError::Unauthorized)
}

/// Returns the id of `username`, creating the user on first sight. The common case is a
/// read only; the insert (an upsert, in case two first requests race) happens once.
fn resolve_user(conn: &Connection, username: &str) -> rusqlite::Result<UserId> {
    let existing = conn
        .prepare_cached("SELECT id FROM users WHERE username = ?1")?
        .query_row([username], |row| row.get(0))
        .optional()?;
    if let Some(id) = existing {
        return Ok(id);
    }
    conn.prepare_cached(
        "INSERT INTO users (username) VALUES (?1)
         ON CONFLICT (username) DO UPDATE SET username = excluded.username
         RETURNING id",
    )?
    .query_row([username], |row| row.get(0))
}

/// Rejects connections that do not come from the reverse proxy. Anyone who could reach
/// rsmail directly could forge `Remote-User`.
///
/// # Errors
///
/// Returns `AppError::Forbidden` if the peer address is outside `RSMAIL_TRUSTED_PROXIES`.
pub fn check_proxy(request: &Request, config: &Config) -> Result<(), AppError> {
    // `to_canonical` turns an IPv4-mapped IPv6 peer (::ffff:10.0.0.2) back into IPv4.
    let peer = request.remote_addr().ip().to_canonical();
    if config.trusted_proxies.iter().any(|net| net.contains(&peer)) {
        Ok(())
    } else {
        tracing::warn!(%peer, "refused: the peer is not in RSMAIL_TRUSTED_PROXIES");
        Err(AppError::Forbidden)
    }
}

/// Identifies the user behind an API request.
///
/// # Arguments
///
/// * `request` - The incoming request, already past [`check_proxy`]
/// * `config` - Supplies the expected origin and the optional dev user
/// * `conn` - Used to look up or create the user row
///
/// # Returns
///
/// The user's id.
///
/// # Errors
///
/// Returns `AppError::Forbidden` if the Origin check fails, `AppError::Unauthorized` if no
/// user name is present, and `AppError::Internal` on a database error.
pub fn user(request: &Request, config: &Config, conn: &Connection) -> Result<UserId, AppError> {
    check_origin(request, config)?;
    let name = username(request, config)?;
    Ok(resolve_user(conn, name)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_config;
    use crate::db::test_connection;

    const ORIGIN: &str = "https://mail.example.com";

    fn config(dev_user: Option<&str>) -> Config {
        Config {
            dev_user: dev_user.map(str::to_owned),
            ..test_config()
        }
    }

    fn request(from: &str, method: &str, headers: &[(&str, &str)]) -> Request {
        let headers = headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        Request::fake_http_from(
            from.parse().expect("valid peer"),
            method,
            "/api/accounts",
            headers,
            Vec::new(),
        )
    }

    #[test]
    fn only_trusted_proxies_may_connect() {
        let config = config(None);

        assert!(check_proxy(&request("10.1.2.3:5000", "GET", &[]), &config).is_ok());
        assert!(check_proxy(&request("[::ffff:10.1.2.3]:5000", "GET", &[]), &config).is_ok());
        assert!(matches!(
            check_proxy(&request("192.168.1.9:5000", "GET", &[]), &config),
            Err(AppError::Forbidden)
        ));
    }

    #[test]
    fn remote_user_header_identifies_the_user() {
        let conn = test_connection();
        let config = config(None);
        let joe = request("10.0.0.1:1", "GET", &[("Remote-User", "joe")]);
        let anna = request("10.0.0.1:1", "GET", &[("Remote-User", "anna")]);

        let first = user(&joe, &config, &conn).expect("joe resolves");
        let again = user(&joe, &config, &conn).expect("joe resolves again");
        let other = user(&anna, &config, &conn).expect("anna resolves");

        assert_eq!(first, again);
        assert_ne!(first, other);
    }

    #[test]
    fn missing_identity_is_unauthorized_unless_dev_user_is_set() {
        let conn = test_connection();
        let anonymous = request("10.0.0.1:1", "GET", &[]);

        assert!(matches!(
            user(&anonymous, &config(None), &conn),
            Err(AppError::Unauthorized)
        ));
        assert!(user(&anonymous, &config(Some("dev")), &conn).is_ok());
    }

    #[test]
    fn state_changes_and_websockets_need_our_origin() {
        let conn = test_connection();
        let config = config(None);
        let cases = [
            ("POST", vec![], false),
            ("POST", vec![("Origin", "https://evil.example")], false),
            ("POST", vec![("Origin", ORIGIN)], true),
            ("DELETE", vec![("Origin", "HTTPS://MAIL.EXAMPLE.COM")], true),
            ("GET", vec![], true),
            ("GET", vec![("Upgrade", "websocket")], false),
            (
                "GET",
                vec![("Upgrade", "websocket"), ("Origin", ORIGIN)],
                true,
            ),
        ];

        for (method, mut headers, allowed) in cases {
            headers.push(("Remote-User", "joe"));
            let result = user(&request("10.0.0.1:1", method, &headers), &config, &conn);
            assert_eq!(result.is_ok(), allowed, "{method} {headers:?}");
        }
    }
}
