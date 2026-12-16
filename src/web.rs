//! HTTP routes: the page and its static files, and the JSON API.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Cursor;
use std::sync::Arc;

use rouille::input::json_input;
use rouille::{Request, Response, ResponseBody, router, websocket};
use rusqlite::Connection;

use crate::accounts::{self, AccountError, AccountInput, AccountView};
use crate::auth;
use crate::config::Config;
use crate::db::{AccountId, UserId};
use crate::error::AppError;
use crate::events;
use crate::jobs::{self, Job, Workers};
use crate::services::Services;

const INDEX_TEMPLATE: &str = include_str!("../static/index.html");
const LOGOUT_PLACEHOLDER: &str = "{{LOGOUT_URL}}";

/// A file served from memory. The page and its assets are compiled into the binary.
struct Asset {
    path: &'static str,
    content_type: &'static str,
    // `Arc<[u8]>` is a shared, immutable byte buffer: each response clones the pointer,
    // not the bytes.
    body: Arc<[u8]>,
    etag: String,
}

impl Asset {
    fn new(path: &'static str, content_type: &'static str, body: Arc<[u8]>) -> Self {
        let mut hasher = DefaultHasher::new();
        body.hash(&mut hasher);
        let etag = format!("\"{:016x}\"", hasher.finish());
        Self {
            path,
            content_type,
            body,
            etag,
        }
    }

    /// Serves the file. Browsers revalidate on every load (`no-cache`) and get an empty
    /// 304 while the ETag still matches.
    fn respond(&self, request: &Request, csp: &str) -> Response {
        Response {
            status_code: 200,
            headers: vec![
                ("Content-Type".into(), self.content_type.into()),
                ("Cache-Control".into(), "no-cache".into()),
                ("Content-Security-Policy".into(), csp.to_owned().into()),
                ("X-Content-Type-Options".into(), "nosniff".into()),
                ("Referrer-Policy".into(), "no-referrer".into()),
            ],
            data: ResponseBody::from_reader_and_size(
                Cursor::new(Arc::clone(&self.body)),
                self.body.len(),
            ),
            upgrade: None,
        }
        .with_etag(request, self.etag.clone())
    }
}

fn escape_attribute(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn assets(config: &Config) -> Vec<Asset> {
    let index = INDEX_TEMPLATE.replace(LOGOUT_PLACEHOLDER, &escape_attribute(&config.logout_url));
    vec![
        Asset::new("/", "text/html; charset=utf-8", index.into_bytes().into()),
        Asset::new(
            "/static/app.css",
            "text/css; charset=utf-8",
            include_bytes!("../static/app.css").as_slice().into(),
        ),
        Asset::new(
            "/static/app.js",
            "text/javascript; charset=utf-8",
            include_bytes!("../static/app.js").as_slice().into(),
        ),
        Asset::new(
            "/static/pico.min.css",
            "text/css; charset=utf-8",
            include_bytes!("../static/pico.min.css").as_slice().into(),
        ),
    ]
}

/// Scripts only from rsmail itself, fonts from Google Fonts, no framing.
fn content_security_policy(config: &Config) -> String {
    // Current browsers let 'self' cover same-origin WebSockets; the explicit ws(s):// origin
    // covers older ones. "https://..." becomes "wss://...", "http://..." becomes "ws://...".
    let live_origin = config.public_origin.replacen("http", "ws", 1);
    format!(
        "default-src 'self'; script-src 'self'; \
         style-src 'self' https://fonts.googleapis.com; font-src https://fonts.gstatic.com; \
         img-src 'self' data:; connect-src 'self' {live_origin}; \
         frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
    )
}

/// Everything a request handler can reach. Built once and captured by the server closure.
pub struct AppState {
    config: Config,
    services: Arc<Services>,
    workers: Workers,
    assets: Vec<Asset>,
    csp: String,
}

impl AppState {
    /// Bundles the shared state and renders the page for this configuration.
    ///
    /// # Arguments
    ///
    /// * `config` - Server settings
    /// * `services` - Database, cipher, event bus and connection probe
    /// * `workers` - Registry of per-account worker threads
    pub fn new(config: Config, services: Arc<Services>, workers: Workers) -> Self {
        Self {
            assets: assets(&config),
            csp: content_security_policy(&config),
            config,
            services,
            workers,
        }
    }
}

/// Validates the account form, saves it with `save`, and queues a connection check, all in
/// one transaction. The worker is woken only after the commit, so it sees the new row.
fn save_account<F>(
    state: &AppState,
    conn: &mut Connection,
    request: &Request,
    save: F,
) -> Result<AccountView, AppError>
where
    F: FnOnce(&Connection, &AccountInput) -> Result<AccountView, AccountError>,
{
    let input: AccountInput = json_input(request)?;
    let tx = conn.transaction()?;
    let account = save(&tx, &input)?;
    jobs::enqueue(&tx, account.id(), Job::CheckConnection)?;
    tx.commit()?;
    state.workers.wake(account.id());
    Ok(account)
}

fn delete_account(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    id: AccountId,
) -> Result<Response, AppError> {
    accounts::delete(conn, user, id)?;
    state.workers.stop(id);
    Ok(Response::empty_204())
}

/// Switches the connection to a WebSocket that carries the user's live updates.
fn live(state: &AppState, user: UserId, request: &Request) -> Result<Response, AppError> {
    let (response, upgraded) = websocket::start::<&'static str>(request, None)
        .map_err(|error| AppError::BadRequest(error.to_string()))?;
    events::spawn_live_session(upgraded, state.services.events.subscribe(user));
    Ok(response)
}

fn api(state: &AppState, request: &Request) -> Result<Response, AppError> {
    let mut conn = state.services.pool.get()?;
    let user = auth::user(request, &state.config, &conn)?;
    let cipher = &state.services.cipher;
    router!(request,
        (GET) (/api/accounts) => {
            Ok(Response::json(&accounts::list(&conn, user)?))
        },
        (POST) (/api/accounts) => {
            save_account(state, &mut conn, request, |tx, input| {
                accounts::create(tx, cipher, user, input)
            })
            .map(|account| Response::json(&account).with_status_code(201))
        },
        (PUT) (/api/accounts/{id: AccountId}) => {
            save_account(state, &mut conn, request, |tx, input| {
                accounts::update(tx, cipher, user, id, input)
            })
            .map(|account| Response::json(&account))
        },
        (DELETE) (/api/accounts/{id: AccountId}) => {
            delete_account(state, &conn, user, id)
        },
        (GET) (/api/live) => {
            live(state, user, request)
        },
        _ => Err(AppError::NotFound)
    )
}

fn route(state: &AppState, request: &Request) -> Result<Response, AppError> {
    auth::check_proxy(request, &state.config)?;
    let url = request.url();
    // For HEAD, tiny_http sends the headers and drops the body.
    if matches!(request.method(), "GET" | "HEAD")
        && let Some(asset) = state.assets.iter().find(|asset| asset.path == url)
    {
        return Ok(asset.respond(request, &state.csp));
    }
    api(state, request)
}

/// Answers one HTTP request. This is the function the server calls on each request thread.
///
/// # Arguments
///
/// * `state` - Shared application state
/// * `request` - The request to answer
///
/// # Returns
///
/// The response; failures become JSON error responses via `From<AppError>`.
pub fn handle(state: &AppState, request: &Request) -> Response {
    route(state, request).unwrap_or_else(Response::from)
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use serde_json::{Value, json};

    use super::*;
    use crate::config::test_config;
    use crate::jobs::tests::services;

    const PROXY: &str = "10.0.0.2:40000";
    const ORIGIN: &str = "https://mail.example.com";

    fn state() -> AppState {
        let services = services();
        let workers = Workers::new(Arc::clone(&services));
        AppState::new(test_config(), services, workers)
    }

    fn send(state: &AppState, method: &str, url: &str, body: Option<Value>) -> Response {
        let mut headers = vec![
            ("Remote-User".to_owned(), "joe".to_owned()),
            ("Origin".to_owned(), ORIGIN.to_owned()),
        ];
        if body.is_some() {
            headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        }
        let body = body
            .map(|body| body.to_string().into_bytes())
            .unwrap_or_default();
        let request = Request::fake_http_from(
            PROXY.parse().expect("valid peer"),
            method,
            url,
            headers,
            body,
        );
        handle(state, &request)
    }

    fn json_body(response: Response) -> Value {
        let (mut reader, _) = response.data.into_reader_and_size();
        let mut text = String::new();
        reader.read_to_string(&mut text).expect("body readable");
        serde_json::from_str(&text).expect("body is JSON")
    }

    fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
        response
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_ref())
    }

    fn account_form(email: &str) -> Value {
        json!({
            "email": email, "password": "right",
            "imap_host": "imap.example.com", "imap_port": 993,
            "smtp_host": "smtp.example.com", "smtp_port": 587
        })
    }

    #[test]
    fn page_embeds_the_escaped_logout_url_and_supports_etags() {
        let state = state();

        let page = send(&state, "GET", "/", None);
        let etag = header(&page, "ETag").expect("has etag").to_owned();
        let (mut reader, _) = page.data.into_reader_and_size();
        let mut html = String::new();
        reader.read_to_string(&mut html).expect("body readable");
        let revalidated = handle(
            &state,
            &Request::fake_http_from(
                PROXY.parse().expect("valid peer"),
                "GET",
                "/",
                vec![("If-None-Match".to_owned(), etag)],
                Vec::new(),
            ),
        );

        assert!(html.contains(r#"href="https://auth.example.com/logout?rd=a&amp;b""#));
        assert!(!html.contains(LOGOUT_PLACEHOLDER));
        assert_eq!(revalidated.status_code, 304);
    }

    #[test]
    fn policy_allows_the_live_websocket_origin() {
        let csp = content_security_policy(&test_config());

        assert!(csp.contains("connect-src 'self' wss://mail.example.com;"));
    }

    #[test]
    fn requests_not_from_the_proxy_are_refused() {
        let state = state();
        let request = Request::fake_http_from(
            "192.168.0.5:1234".parse().expect("valid peer"),
            "GET",
            "/",
            Vec::new(),
            Vec::new(),
        );

        assert_eq!(handle(&state, &request).status_code, 403);
    }

    #[test]
    fn head_requests_get_asset_headers() {
        let state = state();

        let response = send(&state, "HEAD", "/static/app.css", None);

        assert_eq!(response.status_code, 200);
        assert_eq!(
            header(&response, "Content-Type"),
            Some("text/css; charset=utf-8")
        );
        assert!(header(&response, "ETag").is_some());
    }

    #[test]
    fn account_lifecycle_over_the_api() {
        let state = state();

        let created = send(
            &state,
            "POST",
            "/api/accounts",
            Some(account_form("joe@example.com")),
        );
        assert_eq!(created.status_code, 201);
        let created = json_body(created);
        let id = created["id"].as_i64().expect("numeric id");
        assert_eq!(created["status"]["state"], "checking");
        assert!(created.get("password").is_none());

        let mut renamed = account_form("joe@example.com");
        renamed["label"] = json!("Work");
        renamed["password"] = Value::Null;
        let updated = send(&state, "PUT", &format!("/api/accounts/{id}"), Some(renamed));
        assert_eq!(updated.status_code, 200);
        assert_eq!(json_body(updated)["label"], "Work");

        let listed = json_body(send(&state, "GET", "/api/accounts", None));
        assert_eq!(listed.as_array().map(Vec::len), Some(1));

        let deleted = send(&state, "DELETE", &format!("/api/accounts/{id}"), None);
        assert_eq!(deleted.status_code, 204);
        let listed = json_body(send(&state, "GET", "/api/accounts", None));
        assert_eq!(listed, json!([]));
    }

    #[test]
    fn invalid_forms_and_unknown_routes_get_client_errors() {
        let state = state();

        let invalid = send(&state, "POST", "/api/accounts", Some(account_form("nope")));
        let missing = send(&state, "DELETE", "/api/accounts/999", None);
        let unknown = send(&state, "GET", "/api/nothing", None);

        assert_eq!(invalid.status_code, 400);
        assert_eq!(
            json_body(invalid)["error"],
            "Enter the account's email address."
        );
        assert_eq!(missing.status_code, 404);
        assert_eq!(unknown.status_code, 404);
    }

    #[test]
    fn escape_attribute_neutralizes_html() {
        assert_eq!(
            escape_attribute(r#"a&b"<c>'"#),
            "a&amp;b&quot;&lt;c&gt;&#39;"
        );
    }
}
