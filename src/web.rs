//! HTTP routes: the page and its static files, and the JSON API.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Cursor;
use std::sync::Arc;

use rouille::input::json_input;
use rouille::{Request, Response, ResponseBody, router, websocket};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::accounts::{self, AccountError, AccountInput, AccountView};
use crate::auth;
use crate::config::Config;
use crate::db::{AccountId, FolderId, MessageId, UserId};
use crate::display;
use crate::error::AppError;
use crate::events::{self, Event};
use crate::jobs::{self, Job, Workers};
use crate::mailbox::{self, MessageView, PageCursor};
use crate::notify::Notice;
use crate::services::Services;
use crate::settings::{self, Reading, RemoteImages, SettingsInput};

const INDEX_TEMPLATE: &str = include_str!("../static/index.html");
const ORIGIN_PLACEHOLDER: &str = "{{PUBLIC_ORIGIN}}";

/// Wraps a message's cleaned HTML for the reader's iframe. Mail is designed for a white
/// page, so it gets one in both themes. The reader's own style rules follow this, then
/// [`MAIL_PAGE_BODY`].
const MAIL_PAGE_START: &str = "<!DOCTYPE html><html><head><meta charset=\"utf-8\">\
<meta name=\"referrer\" content=\"no-referrer\"><base target=\"_blank\">\
<style>html{background:#fff;color:#1d1d1f;font:15px/1.5 system-ui,sans-serif}\
body{margin:16px;overflow-wrap:anywhere}img{max-width:100%;height:auto}\
blockquote{margin:0 0 0 8px;padding-left:12px;border-left:3px solid #ddd}";
const MAIL_PAGE_BODY: &str = "</style></head><body>";
const MAIL_PAGE_END: &str = "</body></html>";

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
    let index =
        INDEX_TEMPLATE.replace(ORIGIN_PLACEHOLDER, &escape_attribute(&config.public_origin));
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

/// The policy of a message body page: no scripts, no requests (so no tracking pixels)
/// unless the user asked for images, and only framed by rsmail. `sandbox` also gives the
/// page an origin of its own, so even a missed script could not reach rsmail's API.
fn mail_page_policy(images: bool) -> &'static str {
    if images {
        "default-src 'none'; style-src 'unsafe-inline'; img-src https: http: data:; \
         frame-ancestors 'self'; sandbox allow-popups allow-popups-to-escape-sandbox"
    } else {
        "default-src 'none'; style-src 'unsafe-inline'; img-src data:; \
         frame-ancestors 'self'; sandbox allow-popups allow-popups-to-escape-sandbox"
    }
}

/// Everything a request handler can reach. Built once and captured by the server closure.
pub struct AppState {
    config: Config,
    services: Arc<Services>,
    workers: Arc<Workers>,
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
    /// * `workers` - Registry of per-account worker and watcher threads
    pub fn new(config: Config, services: Arc<Services>, workers: Arc<Workers>) -> Self {
        Self {
            assets: assets(&config),
            csp: content_security_policy(&config),
            config,
            services,
            workers,
        }
    }
}

/// Validates the account form, saves it with `save`, and queues a connection check and a
/// sync, all in one transaction. The worker is woken only after the commit, so it sees the
/// new row.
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
    jobs::enqueue(&tx, account.id(), Job::Sync)?;
    tx.commit()?;
    state.workers.account_saved(account.id());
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

/// Queues a sync of the account (the refresh button).
fn request_sync(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    id: AccountId,
) -> Result<Response, AppError> {
    if !accounts::owns(conn, user, id)? {
        return Err(AppError::NotFound);
    }
    jobs::enqueue(conn, id, Job::Sync)?;
    state.workers.wake(id);
    Ok(Response::empty_204().with_status_code(202))
}

fn list_messages(
    conn: &Connection,
    user: UserId,
    folder: FolderId,
    request: &Request,
) -> Result<Response, AppError> {
    let before = request
        .get_param("before")
        .map(|cursor| cursor.parse::<PageCursor>())
        .transpose()
        .map_err(|error| AppError::BadRequest(error.to_owned()))?;
    let page = mailbox::list_messages(conn, user, folder, before)?.ok_or(AppError::NotFound)?;
    Ok(Response::json(&page))
}

/// Whether a message's remote images load without the user asking.
fn images_allowed(
    conn: &Connection,
    user: UserId,
    reading: Reading,
    from_addr: &str,
) -> rusqlite::Result<bool> {
    Ok(reading.remote_images == RemoteImages::Always || settings::trusts(conn, user, from_addr)?)
}

/// A message for the reader, with what the user's settings decide about it.
#[derive(Serialize)]
struct ReaderMessage<'a> {
    // `flatten` puts the message's own fields at the top level of the JSON object.
    #[serde(flatten)]
    message: &'a MessageView,
    /// Remote images load without being asked for.
    images_allowed: bool,
}

fn get_message(conn: &Connection, user: UserId, id: MessageId) -> Result<Response, AppError> {
    let message = mailbox::get_message(conn, user, id)?.ok_or(AppError::NotFound)?;
    let reading = settings::reading(conn, user)?;
    Ok(Response::json(&ReaderMessage {
        images_allowed: images_allowed(conn, user, reading, message.sender_address())?,
        message: &message,
    }))
}

/// Serves a message's HTML body as a page of its own, for the reader's sandboxed iframe,
/// prepared for the user's text size and quote settings. `?images=1` loads remote images
/// even when the settings would not.
fn message_html(
    conn: &Connection,
    user: UserId,
    id: MessageId,
    request: &Request,
) -> Result<Response, AppError> {
    let body = mailbox::html_body(conn, user, id)?.ok_or(AppError::NotFound)?;
    let reading = settings::reading(conn, user)?;
    let images = request.get_param("images").as_deref() == Some("1")
        || images_allowed(conn, user, reading, &body.from_addr)?;
    let options = display::Options {
        min_font_px: reading.min_font_px,
        quote_levels: reading.quote_levels,
    };
    let page = format!(
        "{MAIL_PAGE_START}{}{MAIL_PAGE_BODY}{}{MAIL_PAGE_END}",
        display::page_style(options),
        display::prepare(&body.html, options)
    );
    Ok(Response::html(page)
        .with_unique_header("Content-Security-Policy", mail_page_policy(images))
        .with_unique_header("X-Content-Type-Options", "nosniff")
        .with_unique_header("Referrer-Policy", "no-referrer")
        .with_unique_header("Cache-Control", "private, no-cache"))
}

#[derive(Deserialize)]
struct SeenInput {
    seen: bool,
}

/// Marks a message read or unread: at once in the local copy (and in the user's other
/// tabs), then on the server through the account's worker.
fn set_seen(
    state: &AppState,
    conn: &mut Connection,
    user: UserId,
    id: MessageId,
    request: &Request,
) -> Result<Response, AppError> {
    let input: SeenInput = json_input(request)?;
    let tx = conn.transaction()?;
    let change = mailbox::set_seen(&tx, user, id, input.seen)?.ok_or(AppError::NotFound)?;
    // Nothing changed locally: the server already agrees, or a waiting job will make it.
    if change.folders.is_empty() {
        return Ok(Response::empty_204());
    }
    jobs::enqueue_seen(&tx, change.account, id, input.seen)?;
    tx.commit()?;
    state.workers.wake(change.account);
    for folder in change.folders {
        state.services.events.publish(
            user,
            &Event::MailboxChanged {
                account_id: change.account,
                folder_id: folder,
            },
        );
    }
    Ok(Response::empty_204())
}

#[derive(Deserialize)]
struct TrustInput {
    sender: String,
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
        (POST) (/api/accounts/{id: AccountId}/sync) => {
            request_sync(state, &conn, user, id)
        },
        (GET) (/api/accounts/{id: AccountId}/folders) => {
            let folders = mailbox::list_folders(&conn, user, id)?.ok_or(AppError::NotFound)?;
            Ok(Response::json(&folders))
        },
        (GET) (/api/folders/{id: FolderId}/messages) => {
            list_messages(&conn, user, id, request)
        },
        (GET) (/api/messages/{id: MessageId}) => {
            get_message(&conn, user, id)
        },
        (PUT) (/api/messages/{id: MessageId}/seen) => {
            set_seen(state, &mut conn, user, id, request)
        },
        (GET) (/api/messages/{id: MessageId}/body) => {
            message_html(&conn, user, id, request)
        },
        (GET) (/api/settings) => {
            Ok(Response::json(&settings::get(&conn, user)?))
        },
        (PUT) (/api/settings) => {
            let input: SettingsInput = json_input(request)?;
            Ok(Response::json(&settings::save(&conn, cipher, user, &input)?))
        },
        (POST) (/api/settings/trusted-senders) => {
            let input: TrustInput = json_input(request)?;
            settings::trust_sender(&conn, user, &input.sender)?;
            Ok(Response::empty_204())
        },
        (POST) (/api/settings/ntfy-test) => {
            // The push goes out on the notifier thread; the result arrives as a live event.
            state.services.notifier.send(Notice::Test { user });
            Ok(Response::empty_204().with_status_code(202))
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
    use crate::remote::Role;
    use crate::remote::fake::{FakeFolder, FakeMessage, FakeStore};
    use crate::sync;

    const PROXY: &str = "10.0.0.2:40000";
    const ORIGIN: &str = "https://mail.example.com";

    fn state() -> AppState {
        let services = services();
        let workers = Workers::without_watchers(Arc::clone(&services));
        AppState::new(test_config(), services, workers)
    }

    fn send(state: &AppState, method: &str, url: &str, body: Option<Value>) -> Response {
        send_as(state, "joe", method, url, body)
    }

    fn send_as(
        state: &AppState,
        user: &str,
        method: &str,
        url: &str,
        body: Option<Value>,
    ) -> Response {
        let mut headers = vec![
            ("Remote-User".to_owned(), user.to_owned()),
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
    fn page_embeds_the_public_origin_and_supports_etags() {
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

        assert!(!html.contains(ORIGIN_PLACEHOLDER));
        assert!(html.contains(r#"<meta name="rsmail-origin" content="https://mail.example.com">"#));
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

    fn text_body(response: Response) -> String {
        let (mut reader, _) = response.data.into_reader_and_size();
        let mut text = String::new();
        reader.read_to_string(&mut text).expect("body readable");
        text
    }

    /// Stores joe's account and syncs it from a fake server, without starting a worker.
    fn synced_account(state: &AppState) -> AccountId {
        let pool = &state.services.pool;
        let account: AccountId = {
            let conn = pool.get().expect("connection");
            conn.execute("INSERT INTO users (username) VALUES ('joe')", [])
                .expect("user");
            conn.query_row(
                "INSERT INTO accounts (user_id, label, email, login, password_enc, imap_host, \
                 imap_port, smtp_host, smtp_port) \
                 VALUES (1, 'joe', 'joe@example.com', 'joe', X'', 'imap', 993, 'smtp', 465) \
                 RETURNING id",
                [],
                |row| row.get(0),
            )
            .expect("account")
        };
        let html = r#"<p onclick="steal()">Hi <img src="https://tracker.example/p.gif"></p>
                      <script>alert(1)</script>"#;
        let mut store = FakeStore::new(vec![FakeFolder {
            messages: vec![FakeMessage::html(1, "h@x", "Newsletter", html)],
            ..FakeFolder::new("INBOX", Some(Role::Inbox))
        }]);
        sync::sync_account(pool, &mut store, account, |_| {}).expect("synced");
        account
    }

    #[test]
    fn mail_can_be_browsed_over_the_api() {
        let state = state();
        let account = i64::from(synced_account(&state));

        let folders = json_body(send(
            &state,
            "GET",
            &format!("/api/accounts/{account}/folders"),
            None,
        ));
        let folder = &folders[0];
        let page = json_body(send(
            &state,
            "GET",
            &format!("/api/folders/{}/messages", folder["id"]),
            None,
        ));
        let row = &page["messages"][0];
        let message = json_body(send(
            &state,
            "GET",
            &format!("/api/messages/{}", row["id"]),
            None,
        ));
        let accounts = json_body(send(&state, "GET", "/api/accounts", None));

        assert_eq!(
            (folder["name"].as_str(), folder["unread"].as_u64()),
            (Some("Inbox"), Some(1))
        );
        assert_eq!(accounts[0]["unread"], 1);
        assert_eq!(row["subject"], "Newsletter");
        assert_eq!(row["seen"], false);
        assert_eq!(page["next"], Value::Null);
        assert_eq!(message["has_html"], true);
        assert_eq!(message["text_body"].as_str().map(str::trim), Some("Hi"));
    }

    #[test]
    fn html_bodies_are_clean_and_block_remote_content_by_default() {
        let state = state();
        synced_account(&state);
        let id: i64 = state
            .services
            .pool
            .get()
            .expect("connection")
            .query_row("SELECT id FROM messages", [], |row| row.get(0))
            .expect("message stored");

        let blocked = send(&state, "GET", &format!("/api/messages/{id}/body"), None);
        let allowed = send(
            &state,
            "GET",
            &format!("/api/messages/{id}/body?images=1"),
            None,
        );

        let policy = header(&blocked, "Content-Security-Policy")
            .unwrap_or_default()
            .to_owned();
        assert!(policy.contains("img-src data:;"), "{policy}");
        assert!(policy.contains("sandbox"), "{policy}");
        let allowed_policy = header(&allowed, "Content-Security-Policy").unwrap_or_default();
        assert!(
            allowed_policy.contains("img-src https:"),
            "{allowed_policy}"
        );
        let page = text_body(blocked);
        assert!(page.contains("tracker.example"), "{page}");
        assert!(
            !page.contains("script") && !page.contains("onclick"),
            "{page}"
        );
    }

    fn only_message(state: &AppState) -> i64 {
        state
            .services
            .pool
            .get()
            .expect("connection")
            .query_row("SELECT id FROM messages", [], |row| row.get(0))
            .expect("message stored")
    }

    #[test]
    fn reading_settings_shape_the_body_and_trusted_senders_get_images() {
        let state = state();
        synced_account(&state);
        let id = only_message(&state);
        let body_url = format!("/api/messages/{id}/body");

        let saved = send(
            &state,
            "PUT",
            "/api/settings",
            Some(json!({"min_font_px": 16, "quote_levels": 0})),
        );
        let page = text_body(send(&state, "GET", &body_url, None));
        let before = json_body(send(&state, "GET", &format!("/api/messages/{id}"), None));
        let trusted = send(
            &state,
            "POST",
            "/api/settings/trusted-senders",
            Some(json!({"sender": "@Example.com"})),
        );
        let after = json_body(send(&state, "GET", &format!("/api/messages/{id}"), None));
        let trusted_body = send(&state, "GET", &body_url, None);
        let refused = send(
            &state,
            "POST",
            "/api/settings/trusted-senders",
            Some(json!({"sender": "nobody"})),
        );

        assert_eq!(saved.status_code, 200);
        assert!(page.contains("html{font-size:16px}"), "{page}");
        assert_eq!(before["images_allowed"], false);
        assert_eq!(before["seen"], false);
        assert_eq!(trusted.status_code, 204);
        assert_eq!(after["images_allowed"], true);
        let policy = header(&trusted_body, "Content-Security-Policy").unwrap_or_default();
        assert!(policy.contains("img-src https:"), "{policy}");
        assert_eq!(refused.status_code, 400);
    }

    #[test]
    fn marking_read_updates_counts_and_tells_other_tabs() {
        let state = state();
        let account = synced_account(&state);
        let id = only_message(&state);
        let tab = state.services.events.subscribe(UserId::from(1));
        let folders_url = format!("/api/accounts/{}/folders", i64::from(account));

        let marked = send(
            &state,
            "PUT",
            &format!("/api/messages/{id}/seen"),
            Some(json!({"seen": true})),
        );
        let folders = json_body(send(&state, "GET", &folders_url, None));
        let shown = json_body(send(&state, "GET", &format!("/api/messages/{id}"), None));
        let missing = send(
            &state,
            "PUT",
            "/api/messages/999/seen",
            Some(json!({"seen": true})),
        );

        assert_eq!(marked.status_code, 204);
        assert_eq!(folders[0]["unread"], 0);
        assert_eq!(shown["seen"], true);
        assert_eq!(missing.status_code, 404);
        let event = tab.try_recv().expect("other tabs told");
        assert!(event.contains("mailbox_changed"), "{event}");
    }

    #[test]
    fn other_users_mail_is_not_found() {
        let state = state();
        let account = i64::from(synced_account(&state));
        let folder: i64 = state
            .services
            .pool
            .get()
            .expect("connection")
            .query_row("SELECT id FROM folders", [], |row| row.get(0))
            .expect("folder stored");

        let urls = [
            format!("/api/accounts/{account}/folders"),
            format!("/api/folders/{folder}/messages"),
            "/api/messages/1".to_owned(),
            "/api/messages/1/body".to_owned(),
        ];
        for url in urls {
            assert_eq!(
                send_as(&state, "anna", "GET", &url, None).status_code,
                404,
                "{url}"
            );
        }
        let refresh = send_as(
            &state,
            "anna",
            "POST",
            &format!("/api/accounts/{account}/sync"),
            None,
        );
        assert_eq!(refresh.status_code, 404);
        let bad_cursor = send(
            &state,
            "GET",
            &format!("/api/folders/{folder}/messages?before=x"),
            None,
        );
        assert_eq!(bad_cursor.status_code, 400);
    }

    #[test]
    fn escape_attribute_neutralizes_html() {
        assert_eq!(
            escape_attribute(r#"a&b"<c>'"#),
            "a&amp;b&quot;&lt;c&gt;&#39;"
        );
    }

    #[test]
    fn settings_are_saved_per_user_and_a_test_push_is_queued() {
        let state = state();

        let saved = send(
            &state,
            "PUT",
            "/api/settings",
            Some(json!({
                "ntfy_url": "https://ntfy.example.com", "ntfy_topic": "joe-mail",
                "ntfy_token": "tk_x", "ntfy_detail": "full"
            })),
        );
        let refused = send(
            &state,
            "PUT",
            "/api/settings",
            Some(json!({"ntfy_url": "https://ntfy.example.com", "ntfy_topic": "no spaces"})),
        );
        let test_push = send(&state, "POST", "/api/settings/ntfy-test", Some(json!({})));
        let read = json_body(send(&state, "GET", "/api/settings", None));

        assert_eq!(saved.status_code, 200);
        assert_eq!(refused.status_code, 400);
        assert_eq!(test_push.status_code, 202);
        assert_eq!(read["ntfy_topic"], "joe-mail");
        assert_eq!(read["ntfy_has_token"], true);
        assert!(read.get("ntfy_token").is_none());
    }
}
