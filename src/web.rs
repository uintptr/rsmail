//! HTTP routes: the page and its static files, and the JSON API.

use std::fmt::Write as _;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Cursor, Read};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use rouille::input::json_input;
use rouille::{Request, Response, ResponseBody, router, websocket};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::accounts::{self, AccountError, AccountInput, AccountView};
use crate::auth;
use crate::cache;
use crate::compose;
use crate::config::Config;
use crate::db::{AccountId, DraftId, FileId, FolderId, MessageId, RuleId, UserId};
use crate::display;
use crate::drafts::{self, DraftInput, NewDraft};
use crate::error::AppError;
use crate::events::{self, Event};
use crate::extract;
use crate::folders::{self, Refusal, Spot};
use crate::jobs::{self, Deletion, Job, Rename, Workers};
use crate::mailbox::{
    self, FolderColor, FolderInfo, Found, MessageFlag, MessageRow, MessageView, PageCursor,
};
use crate::notifications::{self, NotificationsInput};
use crate::notify::Notice;
use crate::rules::{self, Condition, Direction, RuleError, RuleInput, RuleView};
use crate::search::{self, SearchText};
use crate::services::Services;
use crate::settings::{self, Density, Reading, RemoteImages, SettingsInput};
use crate::sync;
use crate::unsubscribe::{self, ListHeader, Method};

const INDEX_TEMPLATE: &str = include_str!("../static/index.html");
/// Largest file that can be attached to a draft.
pub const MAX_UPLOAD_BYTES: u64 = 25 * 1024 * 1024;
/// Longest search text read, in bytes; the rest is ignored.
const MAX_SEARCH_BYTES: usize = 256;
/// Deepest page of search results served. Each page costs memory for every result
/// before it, and nobody scrolls through ten thousand results.
const MAX_SEARCH_OFFSET: usize = 10_000;
/// Longest attachment name kept, in characters.
const MAX_FILENAME_CHARS: usize = 200;
/// Name of an uploaded file the browser sent without one.
const UNNAMED_UPLOAD: &str = "attachment";
const ORIGIN_PLACEHOLDER: &str = "{{PUBLIC_ORIGIN}}";
/// Where the page shows rsmail's version, in its status bar.
const VERSION_PLACEHOLDER: &str = "{{VERSION}}";
/// rsmail's version: Cargo.toml's, which also names the release and its image.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Where the page links to rsmail's source and release notes, in its status bar.
const REPOSITORY_PLACEHOLDER: &str = "{{REPOSITORY}}";
/// rsmail's source repository: Cargo.toml's `repository`.
const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
// Checked when compiling: without it the page's link would point at the page itself.
const _: () = assert!(!REPOSITORY.is_empty(), "Cargo.toml needs a repository");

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
    /// 304 while the `ETag` still matches.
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
    let index = INDEX_TEMPLATE
        .replace(ORIGIN_PLACEHOLDER, &escape_attribute(&config.public_origin))
        .replace(VERSION_PLACEHOLDER, VERSION)
        .replace(REPOSITORY_PLACEHOLDER, &escape_attribute(REPOSITORY));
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
/// unless the user asked for images, and only framed by rsmail.
///
/// `sandbox` never allows scripts, and normally gives the page an origin of its own, so
/// even a missed script could not reach rsmail's API. A page laid out for a phone (`fit`)
/// keeps rsmail's origin: the reader reads its height, to scroll it with its header.
fn mail_page_policy(images: bool, fit: bool) -> String {
    let sources = if images {
        "https: http: data:"
    } else {
        "data:"
    };
    let origin = if fit { " allow-same-origin" } else { "" };
    format!(
        "default-src 'none'; style-src 'unsafe-inline'; img-src {sources}; \
         frame-ancestors 'self'; \
         sandbox allow-popups allow-popups-to-escape-sandbox{origin}"
    )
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
    jobs::enqueue_check(&tx, account.id())?;
    jobs::enqueue(&tx, account.id(), &Job::Sync)?;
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

/// Fails with a 404 unless `user` has the account `id`.
fn require_account(conn: &Connection, user: UserId, id: AccountId) -> Result<(), AppError> {
    if accounts::owns(conn, user, id)? {
        Ok(())
    } else {
        Err(AppError::NotFound)
    }
}

/// Queues a sync of the account (the refresh button).
fn request_sync(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    id: AccountId,
) -> Result<Response, AppError> {
    require_account(conn, user, id)?;
    jobs::enqueue(conn, id, &Job::Sync)?;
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

/// Reads an optional query-string parameter.
fn query_param<T>(request: &Request, name: &str) -> Result<Option<T>, AppError>
where
    T: FromStr,
{
    request
        .get_param(name)
        .map(|value| {
            value
                .parse()
                .map_err(|_| AppError::BadRequest(format!("invalid {name}")))
        })
        .transpose()
}

/// A search result's texts, split around the matched words: parts alternate between
/// plain and matched, starting with plain (see [`search::highlight`]).
#[derive(Serialize)]
struct Marks {
    subject: Vec<String>,
    sender: Vec<String>,
    /// The words around the first match in the body, or the start of the body.
    snippet: Vec<String>,
}

/// A search result as the list shows it.
#[derive(Serialize)]
struct FoundView<'a> {
    #[serde(flatten)]
    row: &'a MessageRow,
    /// The folder the row is shown from, which its actions (delete, move) act in.
    folder_id: FolderId,
    marks: Marks,
}

impl<'a> FoundView<'a> {
    fn new(found: &'a Found, search: &SearchText, snippet: Vec<String>) -> Self {
        let row = &found.row;
        Self {
            row,
            folder_id: found.folder,
            marks: Marks {
                subject: search::highlight(row.subject(), search),
                sender: search::highlight(row.sender(), search),
                snippet,
            },
        }
    }
}

/// The words around a found message's first match: in its body, else in the text of an
/// attachment (after the file's name), else the start of its text.
fn found_excerpt(
    conn: &Connection,
    found: &Found,
    search: &SearchText,
) -> rusqlite::Result<Vec<String>> {
    if let Some(parts) = found
        .body
        .as_deref()
        .and_then(|body| search::excerpt(body, search))
    {
        return Ok(parts);
    }
    for (filename, text) in extract::texts(conn, found.row.id())? {
        if let Some(mut parts) = search::excerpt(&text, search) {
            // The parts start with plain text, which the file's name leads.
            if let Some(first) = parts.first_mut() {
                *first = format!("{}: {first}", filename.as_deref().unwrap_or("Attachment"));
            }
            return Ok(parts);
        }
    }
    Ok(search::highlight(found.row.snippet(), search))
}

/// A page of search results.
#[derive(Serialize)]
struct SearchView<'a> {
    /// How many messages match.
    total: usize,
    /// The best matches, on the first page of a long list. They are among `messages`
    /// too, on this page or a later one.
    top: Vec<FoundView<'a>>,
    /// Matches, newest first.
    messages: Vec<FoundView<'a>>,
    /// The offset of the next page; `None` on the last page.
    next: Option<usize>,
    /// Nothing matched as typed: these match words one typo away.
    typos: bool,
}

/// Searches an account's mail (`GET /api/search`). Parameters: `account`, `q` (the
/// search box), and optionally `folder` (search only it), `open` (the folder the user has
/// open, which results in it are shown from) and `offset` (paging).
fn search_messages(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    request: &Request,
) -> Result<Response, AppError> {
    let account: AccountId = query_param(request, "account")?
        .ok_or_else(|| AppError::BadRequest("account is required".to_owned()))?;
    let folder: Option<FolderId> = query_param(request, "folder")?;
    let open: Option<FolderId> = query_param(request, "open")?;
    let offset = query_param::<usize>(request, "offset")?.unwrap_or(0);
    if offset > MAX_SEARCH_OFFSET {
        return Err(AppError::BadRequest("too far into the results".to_owned()));
    }
    let text = request.get_param("q").unwrap_or_default();
    let search = SearchText::parse(&text[..text.floor_char_boundary(MAX_SEARCH_BYTES)]);
    let folders =
        mailbox::search_folders(conn, user, account, folder)?.ok_or(AppError::NotFound)?;
    let hits = state
        .services
        .search
        .search(&search, &folders, offset, sync::unix_now())
        .map_err(anyhow::Error::from)?;
    // Mark what the results were found by.
    let search = if hits.typos {
        search.with_typos()
    } else {
        search
    };
    let top = mailbox::found_rows(conn, &hits.top, &folders, open)?;
    let newest = mailbox::found_rows(conn, &hits.newest, &folders, open)?;
    let next = offset.saturating_add(search::PAGE_SIZE);
    let view = |found| -> rusqlite::Result<FoundView<'_>> {
        Ok(FoundView::new(
            found,
            &search,
            found_excerpt(conn, found, &search)?,
        ))
    };
    Ok(Response::json(&SearchView {
        total: hits.total,
        top: top.iter().map(view).collect::<Result<_, _>>()?,
        messages: newest.iter().map(view).collect::<Result<_, _>>()?,
        next: (next < hits.total).then_some(next),
        typos: hits.typos,
    }))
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

/// How the reader can unsubscribe from a message's list. Serialized with a `method` field
/// naming the variant.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "method", rename_all = "snake_case")]
enum UnsubscribeView {
    /// rsmail asks this host with a one-click request.
    OneClick {
        /// The host the request goes to.
        host: String,
    },
    /// rsmail sends a mail to this address.
    Mail {
        /// Where the mail goes.
        address: String,
    },
    /// The user unsubscribes on this page, which the browser opens.
    Link {
        /// The page.
        url: String,
        /// Its host, to name it.
        host: String,
    },
}

impl UnsubscribeView {
    /// The view of the best way a message's List-Unsubscribe fields offer; `None` when
    /// they offer none.
    fn new(list: &ListHeader) -> Option<Self> {
        let host = |url: &str| {
            url.parse::<ureq::http::Uri>()
                .ok()
                .and_then(|uri| uri.host().map(str::to_owned))
                .unwrap_or_default()
        };
        Some(match unsubscribe::method(&list.value, list.one_click)? {
            Method::OneClick(url) => Self::OneClick { host: host(&url) },
            Method::Mail(mail) => Self::Mail { address: mail.to },
            Method::Link(url) => Self::Link {
                host: host(&url),
                url,
            },
        })
    }
}

/// What the reader needs to know about a message's images.
#[derive(Serialize)]
struct ImagesView {
    /// Remote images load without being asked for.
    images_allowed: bool,
    /// Images its HTML shows are being downloaded; a `parts_ready` event follows.
    images_pending: bool,
    /// Its HTML shows images from the web.
    remote_images: bool,
}

/// A message for the reader, with what the user's settings decide about it.
#[derive(Serialize)]
struct ReaderMessage<'a> {
    // `flatten` puts the message's own fields at the top level of the JSON object.
    #[serde(flatten)]
    message: &'a MessageView,
    #[serde(flatten)]
    images: ImagesView,
    /// How to unsubscribe from its list; `None` when it is not a list's message, or that is
    /// not known yet.
    unsubscribe: Option<UnsubscribeView>,
    /// Its List-Unsubscribe fields are being read from the server: a `headers_ready` (or
    /// `message_changed`) event follows.
    unsubscribe_pending: bool,
}

/// What a message's List-Unsubscribe fields say, for a message stored before they were
/// kept: read from its kept header block, or else asked for from the server.
///
/// # Returns
///
/// The fields, or `None` while they are being downloaded.
fn stored_list_header(
    state: &AppState,
    conn: &Connection,
    id: MessageId,
    message: &MessageView,
) -> Result<Option<ListHeader>, AppError> {
    if let Some(list) = message.list_header() {
        return Ok(Some(list));
    }
    // Being read again from the server, fields and all.
    if message.needs_refresh() {
        return Ok(None);
    }
    if let Some(list) = mailbox::read_list_header(conn, id)? {
        return Ok(Some(list));
    }
    jobs::enqueue(conn, message.account(), &Job::FetchHeaders { message: id })?;
    state.workers.wake(message.account());
    Ok(None)
}

/// What a message opened in the reader still needs from the server: the images its HTML
/// shows that are not downloaded yet, or for a message stored before those were kept, the
/// message itself.
fn reader_job(
    state: &AppState,
    conn: &Connection,
    id: MessageId,
    message: &MessageView,
) -> rusqlite::Result<Option<Job>> {
    if message.needs_refresh() {
        return Ok(Some(Job::Refresh { message: id }));
    }
    let missing: Vec<String> = cache::inline_images(conn, id)?
        .into_iter()
        .filter(|image| {
            !image
                .key
                .as_deref()
                .is_some_and(|key| state.services.cache.has(key))
        })
        .map(|image| image.section)
        .collect();
    Ok((!missing.is_empty()).then_some(Job::FetchParts {
        message: id,
        sections: missing,
    }))
}

/// Loads a message for the reader, and queues what it still needs from the server (see
/// [`reader_job`]).
fn get_message(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    id: MessageId,
) -> Result<Response, AppError> {
    let message = mailbox::get_message(conn, user, id)?.ok_or(AppError::NotFound)?;
    let reading = settings::reading(conn, user)?;
    let job = reader_job(state, conn, id, &message)?;
    let images_pending = matches!(job, Some(Job::FetchParts { .. }));
    if let Some(job) = job {
        jobs::enqueue(conn, message.account(), &job)?;
        state.workers.wake(message.account());
    }
    let list = stored_list_header(state, conn, id, &message)?;
    let remote_images = mailbox::html_body(conn, user, id)?
        .is_some_and(|body| display::has_remote_images(&body.html));
    Ok(Response::json(&ReaderMessage {
        images: ImagesView {
            images_allowed: images_allowed(conn, user, reading, message.sender_address())?,
            images_pending,
            remote_images,
        },
        unsubscribe: list.as_ref().and_then(UnsubscribeView::new),
        unsubscribe_pending: list.is_none(),
        message: &message,
    }))
}

/// Asks the sender of a list's message to stop sending the account mail, in the
/// background: a one-click request or a mail, as the message offers. An
/// `unsubscribe_result` event reports how it went.
///
/// # Errors
///
/// Returns `NotFound` for another user's message, and `Conflict` when the message offers no
/// way rsmail can take (the reader opens the sender's page instead).
fn request_unsubscribe(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    id: MessageId,
) -> Result<Response, AppError> {
    let message = mailbox::get_message(conn, user, id)?.ok_or(AppError::NotFound)?;
    let offered = message
        .list_header()
        .and_then(|list| unsubscribe::method(&list.value, list.one_click));
    if !matches!(offered, Some(Method::OneClick(_) | Method::Mail(_))) {
        return Err(AppError::Conflict(
            "This message offers no way for rsmail to unsubscribe.".to_owned(),
        ));
    }
    jobs::enqueue(conn, message.account(), &Job::Unsubscribe { message: id })?;
    state.workers.wake(message.account());
    Ok(Response::empty_204().with_status_code(202))
}

/// The MIME type of an image that may go in a `data:` URL: `image/` and a plain subtype.
fn image_type(mime_type: &str) -> Option<&str> {
    let subtype = mime_type.strip_prefix("image/")?;
    let plain = !subtype.is_empty()
        && subtype
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'));
    plain.then_some(mime_type)
}

/// The message's HTML with the images it shows by Content-ID embedded as `data:` URLs, for
/// those already downloaded. The page's policy allows `data:` images, and a URL inside the
/// page needs no request (one from the sandboxed frame would lack the sign-in cookie).
fn embed_inline_images<'a>(
    state: &AppState,
    conn: &Connection,
    id: MessageId,
    html: &'a str,
) -> Result<std::borrow::Cow<'a, str>, AppError> {
    let images = cache::inline_images(conn, id)?;
    if images.is_empty() {
        return Ok(std::borrow::Cow::Borrowed(html));
    }
    let mut used = Vec::new();
    let embedded = display::embed_images(html, |content_id| {
        let image = images.iter().find(|image| image.content_id == content_id)?;
        let key = image.key.as_deref()?;
        let mime_type = image_type(&image.mime_type)?;
        let bytes = state.services.cache.read(key).ok()?;
        used.push(key.to_owned());
        Some(format!(
            "data:{mime_type};base64,{}",
            STANDARD.encode(bytes)
        ))
    });
    let now = sync::unix_now();
    for key in used {
        cache::touch(conn, &key, now)?;
    }
    Ok(embedded)
}

/// Serves a message's HTML body as a page of its own, for the reader's sandboxed iframe,
/// prepared for the user's text size and quote settings. `?images=1` loads remote images
/// even when the settings would not. `?fit=1` makes wide mail fit a phone's screen.
fn message_html(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    id: MessageId,
    request: &Request,
) -> Result<Response, AppError> {
    let body = mailbox::html_body(conn, user, id)?.ok_or(AppError::NotFound)?;
    let html = embed_inline_images(state, conn, id, &body.html)?;
    let reading = settings::reading(conn, user)?;
    let images = request.get_param("images").as_deref() == Some("1")
        || images_allowed(conn, user, reading, &body.from_addr)?;
    let options = display::Options {
        min_font_px: reading.min_font_px,
        quote_levels: reading.quote_levels,
    };
    let mut style = display::page_style(options);
    let mut prepared = display::prepare(&html, options);
    let fit = request.get_param("fit").as_deref() == Some("1");
    if fit {
        style.push_str(display::FIT_STYLE);
        prepared = display::fit_width(&prepared);
    }
    let page = format!("{MAIL_PAGE_START}{style}{MAIL_PAGE_BODY}{prepared}{MAIL_PAGE_END}");
    Ok(Response::html(page)
        .with_unique_header("Content-Security-Policy", mail_page_policy(images, fit))
        .with_unique_header("X-Content-Type-Options", "nosniff")
        .with_unique_header("Referrer-Policy", "no-referrer")
        .with_unique_header("Cache-Control", "private, no-cache"))
}

/// Tells the user's tabs, and the notifier, that `folders` of `account` changed.
fn announce_changes(state: &AppState, user: UserId, account: AccountId, folders: &[FolderId]) {
    for folder in folders {
        state.services.events.publish(
            user,
            &Event::MailboxChanged {
                account_id: account,
                folder_id: *folder,
            },
        );
    }
    let notifier = &state.services.notifier;
    notifier.send(Notice::MailChanged { user, account });
}

/// The flags to change; an absent one is left alone.
#[derive(Deserialize)]
struct FlagsInput {
    seen: Option<bool>,
    flagged: Option<bool>,
}

/// Whether each of `folders` is being deleted. A change to a message that is only there would
/// find it gone from the folder.
fn all_deleting(conn: &Connection, folders: &[FolderId]) -> rusqlite::Result<bool> {
    for folder in folders {
        if !jobs::is_deleting(conn, *folder)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Sets or clears a message's read and flagged state: at once in the local copy (and in
/// the user's other tabs), then on the server through the account's worker.
fn set_flags(
    state: &AppState,
    conn: &mut Connection,
    user: UserId,
    id: MessageId,
    request: &Request,
) -> Result<Response, AppError> {
    let input: FlagsInput = json_input(request)?;
    let changes = [
        (MessageFlag::Seen, input.seen),
        (MessageFlag::Flagged, input.flagged),
    ];
    let tx = conn.transaction()?;
    let mut touched = Vec::new();
    let mut account = None;
    for (flag, on) in changes {
        let Some(on) = on else { continue };
        let change = mailbox::set_flag(&tx, user, id, flag, on)?.ok_or(AppError::NotFound)?;
        account = Some(change.account);
        // Nothing changed locally: the server already agrees, or a waiting job will make it.
        if !change.folders.is_empty() {
            // Reading is no trouble: the messages of a deleted folder get marked read anyway.
            if (flag, on) != (MessageFlag::Seen, true) && all_deleting(&tx, &change.folders)? {
                return Err(AppError::Conflict(
                    "This folder is being deleted, so its messages cannot be changed now."
                        .to_owned(),
                ));
            }
            jobs::enqueue_flag(&tx, change.account, id, flag, on)?;
            touched.extend(change.folders);
        }
    }
    tx.commit()?;
    if let Some(account) = account.filter(|_| !touched.is_empty()) {
        state.workers.wake(account);
        touched.sort_unstable_by_key(|folder| i64::from(*folder));
        touched.dedup();
        announce_changes(state, user, account, &touched);
    }
    Ok(Response::empty_204())
}

/// Marks every unread message of a folder read: at once in the local copy (and in the
/// user's other tabs), then on the server through the account's worker, a batch of
/// messages per IMAP command. Answers how many messages were marked.
fn mark_folder_read(
    state: &AppState,
    conn: &mut Connection,
    user: UserId,
    id: FolderId,
) -> Result<Response, AppError> {
    let tx = conn.transaction()?;
    let marked = mailbox::mark_folder_read(&tx, user, id)?.ok_or(AppError::NotFound)?;
    jobs::enqueue_flags(
        &tx,
        marked.account,
        &marked.messages,
        MessageFlag::Seen,
        true,
    )?;
    tx.commit()?;
    if !marked.messages.is_empty() {
        state.workers.wake(marked.account);
        announce_changes(state, user, marked.account, &marked.folders);
    }
    Ok(Response::json(&FolderMarkedView {
        marked: marked.messages.len(),
    }))
}

/// The answer to marking a folder read.
#[derive(Serialize)]
struct FolderMarkedView {
    /// How many messages were unread and are now read.
    marked: usize,
}

/// Deletes every message of the user's Trash or Junk for good: at once in the local copy
/// (and in the user's other tabs), then on the server through the account's worker, a
/// batch of messages per IMAP command. Only the messages known here are deleted, never
/// `1:*`, so mail that reached the folder since stays. Answers how many were deleted.
fn empty_folder(
    state: &AppState,
    conn: &mut Connection,
    user: UserId,
    id: FolderId,
) -> Result<Response, AppError> {
    let tx = conn.transaction()?;
    mailbox::folder_info(&tx, user, id)?.ok_or(AppError::NotFound)?;
    let emptied = mailbox::empty_folder(&tx, user, id)?
        .ok_or_else(|| AppError::BadRequest("Only Trash and Junk can be emptied.".to_owned()))?;
    jobs::enqueue_empty(&tx, emptied.account, id, &emptied.messages)?;
    tx.commit()?;
    if !emptied.messages.is_empty() {
        state.workers.wake(emptied.account);
        announce_changes(state, user, emptied.account, &[id]);
    }
    Ok(Response::json(&FolderEmptiedView {
        deleted: emptied.messages.len(),
    }))
}

/// The answer to emptying a folder.
#[derive(Serialize)]
struct FolderEmptiedView {
    /// How many messages were deleted for good.
    deleted: usize,
}

/// A folder to create.
#[derive(Deserialize)]
struct NewFolderInput {
    name: String,
    /// The folder to put it in; `None` for the top level.
    parent: Option<FolderId>,
    /// What the tab calls this request, for the event that answers it.
    request: String,
}

/// A folder's new name, and where it goes.
#[derive(Deserialize)]
struct RenameInput {
    name: String,
    spot: Spot<FolderId>,
    /// As in `NewFolderInput`.
    request: String,
}

/// The deletion of a folder.
#[derive(Deserialize)]
struct FolderDeletionInput {
    /// As in `NewFolderInput`.
    request: String,
}

/// Queues a change to `account`'s folders. The mail server decides about it, so the answer
/// is `202 Accepted`: a `folder_result` event says how it went.
fn queue_folder_job(
    state: &AppState,
    conn: &Connection,
    account: AccountId,
    job: &Job,
) -> Result<Response, AppError> {
    jobs::enqueue(conn, account, job)?;
    state.workers.wake(account);
    Ok(Response::empty_204().with_status_code(202))
}

/// Checks that `parent` is a folder of `account`, one of the user's.
fn require_parent(
    conn: &Connection,
    user: UserId,
    account: AccountId,
    parent: FolderId,
) -> Result<(), AppError> {
    let parent = mailbox::folder_info(conn, user, parent)?.ok_or(AppError::NotFound)?;
    if parent.account != account {
        return Err(AppError::BadRequest(
            "Choose a folder of the same account.".to_owned(),
        ));
    }
    Ok(())
}

/// Has a folder created in one of the user's accounts.
fn create_folder(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    account: AccountId,
    request: &Request,
) -> Result<Response, AppError> {
    let input: NewFolderInput = json_input(request)?;
    require_account(conn, user, account)?;
    let name = folders::clean_name(&input.name)?;
    if let Some(parent) = input.parent {
        require_parent(conn, user, account, parent)?;
    }
    let job = Job::CreateFolder {
        parent: input.parent,
        name,
        request: input.request,
    };
    queue_folder_job(state, conn, account, &job)
}

/// Looks up a folder of the user's that can be renamed, deleted or given a color: not one with
/// a special purpose.
fn ordinary_folder(conn: &Connection, user: UserId, id: FolderId) -> Result<FolderInfo, AppError> {
    let folder = mailbox::folder_info(conn, user, id)?.ok_or(AppError::NotFound)?;
    if folder.special {
        return Err(Refusal::Special.into());
    }
    Ok(folder)
}

/// Has one of the user's folders renamed, moved into another, or both.
fn rename_folder(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    id: FolderId,
    request: &Request,
) -> Result<Response, AppError> {
    let input: RenameInput = json_input(request)?;
    let account = ordinary_folder(conn, user, id)?.account;
    let name = folders::clean_name(&input.name)?;
    if let Spot::Inside(parent) = &input.spot {
        require_parent(conn, user, account, *parent)?;
    }
    let job = Job::RenameFolder(Rename {
        folder: id,
        spot: input.spot,
        name,
        request: input.request,
        target: None,
    });
    queue_folder_job(state, conn, account, &job)
}

/// Has one of the user's folders deleted, its messages moved to Trash first.
fn delete_folder(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    id: FolderId,
    request: &Request,
) -> Result<Response, AppError> {
    let input: FolderDeletionInput = json_input(request)?;
    let account = ordinary_folder(conn, user, id)?.account;
    let job = Job::DeleteFolder(Deletion {
        folder: id,
        request: input.request,
        emptying: None,
    });
    queue_folder_job(state, conn, account, &job)
}

/// The color to give a folder.
#[derive(Deserialize)]
struct ColorInput {
    color: FolderColor,
}

/// Gives one of the user's folders a color, here only: IMAP has no colors. The user's tabs
/// show it at once.
fn color_folder(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    id: FolderId,
    request: &Request,
) -> Result<Response, AppError> {
    let input: ColorInput = json_input(request)?;
    let account = ordinary_folder(conn, user, id)?.account;
    mailbox::set_folder_color(conn, id, input.color)?;
    state.services.events.publish(
        user,
        &Event::MailboxChanged {
            account_id: account,
            folder_id: id,
        },
    );
    Ok(Response::empty_204())
}

/// A move of a message out of `from` into `to`.
#[derive(Deserialize)]
struct MoveInput {
    from: FolderId,
    to: FolderId,
}

/// A delete for good of a message out of `from`. Its own request, so that a move missing
/// its target can never turn into one.
#[derive(Deserialize)]
struct DeleteInput {
    from: FolderId,
}

/// Moves a message to another folder of its account (`to`), or deletes it for good: at
/// once in the local copy, then on the server through the account's worker. An unread
/// message moved to Trash is marked read on the way, so Trash does not count it as new.
fn relocate(
    state: &AppState,
    conn: &mut Connection,
    user: UserId,
    id: MessageId,
    from: FolderId,
    to: Option<FolderId>,
) -> Result<Response, AppError> {
    let tx = conn.transaction()?;
    let mut to_trash = false;
    if let Some(to) = to {
        let target = mailbox::folder_info(&tx, user, to)?.ok_or(AppError::NotFound)?;
        let source = mailbox::folder_info(&tx, user, from)?.ok_or(AppError::NotFound)?;
        if to == from || target.account != source.account {
            return Err(AppError::BadRequest(
                "Choose another folder of the same account.".to_owned(),
            ));
        }
        to_trash = target.trash;
    }
    let unlinked = mailbox::unlink(&tx, user, id, from)?.ok_or(AppError::NotFound)?;
    if jobs::is_deleting(&tx, from)? {
        // The message goes to Trash with the rest, before this move could run.
        return Err(AppError::Conflict(
            "This folder is being deleted, so its messages cannot be moved now.".to_owned(),
        ));
    }
    let job = match to {
        Some(to) => Job::Move {
            message: id,
            folder: from,
            uid: unlinked.uid,
            to,
            mark_read: to_trash && !unlinked.seen,
        },
        None => Job::Delete {
            message: id,
            folder: from,
            uid: unlinked.uid,
        },
    };
    jobs::enqueue(&tx, unlinked.account, &job)?;
    tx.commit()?;
    state.workers.wake(unlinked.account);
    announce_changes(state, user, unlinked.account, &[from]);
    Ok(Response::empty_204())
}

#[derive(Deserialize)]
struct TrustInput {
    sender: String,
}

/// Body of `PUT /api/settings/list-density`.
#[derive(Deserialize)]
struct DensityInput {
    list_density: Density,
}

/// Answer to readying an attachment that is already downloaded.
#[derive(Serialize)]
struct Ready {
    ready: bool,
}

/// Readies an attachment for download: at once (`{"ready": true}`) if it is in the cache;
/// otherwise its account's worker downloads it (`202 Accepted`) and a `parts_ready` event
/// follows.
fn prepare_attachment(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    id: MessageId,
    section: &str,
) -> Result<Response, AppError> {
    let part = cache::part(conn, user, id, section)?.ok_or(AppError::NotFound)?;
    if let Some(key) = part
        .key
        .as_deref()
        .filter(|key| state.services.cache.has(key))
    {
        cache::touch(conn, key, sync::unix_now())?;
        return Ok(Response::json(&Ready { ready: true }));
    }
    let job = Job::FetchParts {
        message: id,
        sections: vec![section.to_owned()],
    };
    jobs::enqueue(conn, part.account, &job)?;
    state.workers.wake(part.account);
    Ok(Response::empty_204().with_status_code(202))
}

/// A message's whole header block, as text.
#[derive(Serialize)]
struct HeadersView {
    headers: String,
}

/// Answers with a message's whole header block if it was downloaded before. Otherwise its
/// account's worker downloads it (`202 Accepted`) and a `headers_ready` event follows. A
/// `POST`, like readying an attachment, since it may queue that download.
fn message_headers(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    id: MessageId,
) -> Result<Response, AppError> {
    let found = mailbox::headers(conn, user, id)?.ok_or(AppError::NotFound)?;
    if let Some(raw) = found.raw {
        // Headers are ASCII by the standard; anything else shows as a replacement mark
        // rather than failing.
        let headers = String::from_utf8_lossy(&raw).into_owned();
        return Ok(Response::json(&HeadersView { headers }));
    }
    jobs::enqueue(conn, found.account, &Job::FetchHeaders { message: id })?;
    state.workers.wake(found.account);
    Ok(Response::empty_204().with_status_code(202))
}

/// The type a download is sent as: the part's own, when it is a well-formed MIME type.
fn download_type(mime_type: &str) -> String {
    let token = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&byte))
    };
    match mime_type.split_once('/') {
        Some((kind, subtype)) if token(kind) && token(subtype) => mime_type.to_owned(),
        _ => "application/octet-stream".to_owned(),
    }
}

/// `Content-Disposition` for a download: saved, never shown in the browser, under the
/// sender's file name. `filename` is a plain ASCII stand-in for old browsers; `filename*`
/// carries the real name (RFC 6266).
fn content_disposition(filename: Option<&str>, mime_type: &str) -> String {
    let name = filename
        // Only the last part of a name like `C:\Users\ann\report.pdf`.
        .and_then(|name| name.rsplit(['/', '\\']).next())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(if mime_type == "message/rfc822" {
            "message.eml"
        } else {
            "attachment"
        });
    let ascii: String = name
        .chars()
        .map(|character| {
            let plain = character == ' '
                || (character.is_ascii_graphic() && !matches!(character, '"' | '\\' | '%' | ';'));
            if plain { character } else { '_' }
        })
        .collect();
    let mut encoded = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            // Writing to a `String` cannot fail.
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

/// Sends a downloaded attachment as a file to save. Its type is kept, so the system opens
/// it with the right program, but it is never shown inside rsmail: `attachment`
/// disposition, no type sniffing, and a sandbox in case it is opened directly.
fn download_attachment(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    id: MessageId,
    section: &str,
) -> Result<Response, AppError> {
    let part = cache::part(conn, user, id, section)?.ok_or(AppError::NotFound)?;
    let key = part.key.ok_or(AppError::NotFound)?;
    let file = match state.services.cache.open(&key) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Deleted from the disk: download it again next time.
            cache::forget(conn, &key)?;
            return Err(AppError::NotFound);
        }
        Err(error) => return Err(AppError::Internal(error.into())),
    };
    Ok(Response::from_file(download_type(&part.mime_type), file)
        .with_unique_header(
            "Content-Disposition",
            content_disposition(part.filename.as_deref(), &part.mime_type),
        )
        .with_unique_header("X-Content-Type-Options", "nosniff")
        .with_unique_header("Content-Security-Policy", "sandbox; default-src 'none'")
        .with_unique_header("Cache-Control", "private, no-cache"))
}

/// Starts a draft: new, or a reply or forward of a stored message.
fn create_draft(conn: &Connection, user: UserId, request: &Request) -> Result<Response, AppError> {
    let input: NewDraft = json_input(request)?;
    let draft = drafts::create(conn, user, &input, sync::unix_now())?;
    Ok(Response::json(&draft).with_status_code(201))
}

/// Queues copying a draft to the account's Drafts folder.
fn queue_draft_copy(
    state: &AppState,
    conn: &Connection,
    account: AccountId,
    draft: DraftId,
) -> Result<(), AppError> {
    jobs::enqueue(conn, account, &Job::SaveDraft { draft })?;
    state.workers.wake(account);
    Ok(())
}

/// Saves what the user typed, and now and then copies the draft to the Drafts folder.
fn update_draft(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    id: DraftId,
    request: &Request,
) -> Result<Response, AppError> {
    let input: DraftInput = json_input(request)?;
    let saved = drafts::update(conn, user, id, &input, sync::unix_now())?;
    if saved.copy_due {
        queue_draft_copy(state, conn, saved.account, id)?;
    }
    Ok(Response::empty_204())
}

/// The composer closed: a draft with changes since its last copy is copied. The body may
/// carry the last edits (JSON, as for an update), so a closing tab needs one request, not
/// two that could arrive in either order.
fn close_draft(
    state: &AppState,
    conn: &mut Connection,
    user: UserId,
    id: DraftId,
    request: &Request,
) -> Result<Response, AppError> {
    let sends_fields = request
        .header("Content-Type")
        .is_some_and(|value| value.starts_with("application/json"));
    let tx = conn.transaction()?;
    if sends_fields {
        let input: DraftInput = json_input(request)?;
        drafts::update(&tx, user, id, &input, sync::unix_now())?;
    }
    let saved = drafts::close(&tx, user, id)?;
    tx.commit()?;
    if saved.copy_due {
        queue_draft_copy(state, conn, saved.account, id)?;
    }
    Ok(Response::empty_204())
}

/// Discards a draft, and its copy in the Drafts folder. Its uploads leave the cache with
/// the next sweep.
fn discard_draft(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    id: DraftId,
) -> Result<Response, AppError> {
    let (account, saved_id) = drafts::delete(conn, user, id)?;
    if let Some(message_id) = saved_id {
        jobs::enqueue(conn, account, &Job::DeleteDraftCopy { message_id })?;
        state.workers.wake(account);
    }
    Ok(Response::empty_204())
}

/// Answer to a send: how long it can still be taken back.
#[derive(Serialize)]
struct Queued {
    undo_ms: i64,
}

/// Sends a draft once its undo window has passed. The worker sends it one second after
/// the window the page shows, so an undo clicked at the last moment still arrives in time.
fn send_draft(
    state: &AppState,
    conn: &mut Connection,
    user: UserId,
    id: DraftId,
) -> Result<Response, AppError> {
    let tx = conn.transaction()?;
    let account = drafts::queue_send(&tx, user, id)?;
    let run_at = sync::unix_now().saturating_add(drafts::UNDO_SECS + 1);
    jobs::enqueue_at(&tx, account, &Job::Send { draft: id }, run_at)?;
    tx.commit()?;
    // The worker sets its timer for the send.
    state.workers.wake(account);
    let queued = Queued {
        undo_ms: drafts::UNDO_SECS * 1000,
    };
    Ok(Response::json(&queued).with_status_code(202))
}

/// Takes back a send in its undo window, and gives the draft back to edit.
fn undo_send(conn: &mut Connection, user: UserId, id: DraftId) -> Result<Response, AppError> {
    let tx = conn.transaction()?;
    let account = drafts::undo_send(&tx, user, id)?;
    jobs::cancel(&tx, account, &Job::Send { draft: id })?;
    tx.commit()?;
    let draft = drafts::get(conn, user, id)?.ok_or(AppError::NotFound)?;
    Ok(Response::json(&draft))
}

/// The name an uploaded file is attached under: its last path segment, without control
/// characters, cut to [`MAX_FILENAME_CHARS`].
fn upload_name(header: Option<&str>) -> String {
    let decoded = header.map_or_default(display::percent_decode);
    let base = decoded.rsplit(['/', '\\']).next().unwrap_or_default();
    let name: String = base
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_FILENAME_CHARS)
        .collect();
    let name = name.trim();
    if name.is_empty() {
        UNNAMED_UPLOAD.to_owned()
    } else {
        name.to_owned()
    }
}

/// Attaches a file to a draft. The body is the file itself, its name in the `X-Filename`
/// header (as `encodeURIComponent` writes it) and its type in `Content-Type`, so there is
/// no multipart form to parse.
fn attach_file(
    state: &AppState,
    conn: &Connection,
    user: UserId,
    id: DraftId,
    request: &Request,
) -> Result<Response, AppError> {
    let filename = upload_name(request.header("X-Filename"));
    let declared = request.header("Content-Type").unwrap_or_default();
    let mime_type = download_type(declared.split(';').next().unwrap_or_default().trim());
    let body = request
        .data()
        .ok_or_else(|| AppError::BadRequest("The file was sent without content.".to_owned()))?;
    let mut content = Vec::new();
    body.take(MAX_UPLOAD_BYTES + 1)
        .read_to_end(&mut content)
        .map_err(|error| AppError::BadRequest(format!("The upload broke off: {error}")))?;
    let size = u64::try_from(content.len()).unwrap_or(u64::MAX);
    if size > MAX_UPLOAD_BYTES {
        return Err(AppError::BadRequest(
            "Files over 25 MB cannot be attached.".to_owned(),
        ));
    }
    let key = state
        .services
        .cache
        .put(&content)
        .context("storing an upload")?;
    let file = drafts::add_file(conn, user, id, &filename, &mime_type, size, &key)?;
    Ok(Response::json(&file).with_status_code(201))
}

/// Markdown to preview.
#[derive(Deserialize)]
struct MarkdownInput {
    text: String,
}

/// The preview of a draft.
#[derive(Serialize)]
struct Preview {
    html: String,
}

/// The answer to saving a rule.
#[derive(Serialize)]
struct RuleSaved {
    rule: RuleView,
    /// The messages it took out of the inbox at once, if that was asked for.
    moved: Vec<MessageId>,
}

/// Saves a rule with `save` and, if the form asks for it, applies it to the mail already
/// in the inbox: at once in the local copy (and in the user's other tabs), then on the
/// server through the account's worker.
fn save_rule<F>(
    state: &AppState,
    conn: &mut Connection,
    user: UserId,
    request: &Request,
    save: F,
) -> Result<Response, AppError>
where
    F: FnOnce(&Connection, &RuleInput) -> Result<RuleView, RuleError>,
{
    let input: RuleInput = json_input(request)?;
    let tx = conn.transaction()?;
    let rule = save(&tx, &input)?;
    let applied = if input.applies_now() {
        rules::apply(&tx, &rule)?
    } else {
        None
    };
    tx.commit()?;
    let moved = applied.map_or_default(|applied| {
        if !applied.messages.is_empty() {
            state.workers.wake(rule.account());
            announce_changes(state, user, rule.account(), &[applied.inbox]);
        }
        applied.messages
    });
    Ok(Response::json(&RuleSaved { rule, moved }))
}

/// Conditions to try on the inbox.
#[derive(Deserialize)]
struct MatchesInput {
    conditions: Vec<Condition>,
}

/// The answer to trying them.
#[derive(Serialize)]
struct MatchesView {
    /// How many messages of the inbox match.
    count: usize,
}

/// Switches a rule on or off.
#[derive(Deserialize)]
struct EnabledInput {
    enabled: bool,
}

/// Moves a rule up or down the order.
#[derive(Deserialize)]
struct ShiftInput {
    direction: Direction,
}

/// Mail rules, and whatever [`settings_api`] answers.
fn rule_api(
    state: &AppState,
    conn: &mut Connection,
    user: UserId,
    request: &Request,
) -> Result<Response, AppError> {
    router!(request,
        (GET) (/api/accounts/{id: AccountId}/rules) => {
            require_account(conn, user, id)?;
            Ok(Response::json(&rules::list(conn, id)?))
        },
        (POST) (/api/accounts/{id: AccountId}/rules) => {
            require_account(conn, user, id)?;
            save_rule(state, conn, user, request, |tx, input| rules::create(tx, user, id, input))
                .map(|response| response.with_status_code(201))
        },
        (POST) (/api/accounts/{id: AccountId}/rules/matches) => {
            require_account(conn, user, id)?;
            let input: MatchesInput = json_input(request)?;
            let count = rules::count_matches(conn, id, &input.conditions)?;
            Ok(Response::json(&MatchesView { count }))
        },
        (PUT) (/api/rules/{id: RuleId}) => {
            save_rule(state, conn, user, request, |tx, input| rules::update(tx, user, id, input))
        },
        (DELETE) (/api/rules/{id: RuleId}) => {
            rules::delete(conn, user, id)?;
            Ok(Response::empty_204())
        },
        (PUT) (/api/rules/{id: RuleId}/enabled) => {
            let input: EnabledInput = json_input(request)?;
            rules::set_enabled(conn, user, id, input.enabled)?;
            Ok(Response::empty_204())
        },
        (POST) (/api/rules/{id: RuleId}/shift) => {
            let input: ShiftInput = json_input(request)?;
            let tx = conn.transaction()?;
            let rules = rules::shift(&tx, user, id, input.direction)?;
            tx.commit()?;
            Ok(Response::json(&rules))
        },
        _ => settings_api(state, conn, user, request)
    )
}

/// Switches the connection to a WebSocket that carries the user's live updates.
fn live(state: &AppState, user: UserId, request: &Request) -> Result<Response, AppError> {
    let (response, upgraded) = websocket::start::<&'static str>(request, None)
        .map_err(|error| AppError::BadRequest(error.to_string()))?;
    events::spawn_live_session(upgraded, state.services.events.subscribe(user));
    Ok(response)
}

/// The user's settings, and each account's notification settings.
fn settings_api(
    state: &AppState,
    conn: &mut Connection,
    user: UserId,
    request: &Request,
) -> Result<Response, AppError> {
    let cipher = &state.services.cipher;
    router!(request,
        (GET) (/api/settings) => {
            Ok(Response::json(&settings::get(conn, user)?))
        },
        (PUT) (/api/settings) => {
            let input: SettingsInput = json_input(request)?;
            Ok(Response::json(&settings::save(conn, user, &input)?))
        },
        (POST) (/api/settings/trusted-senders) => {
            let input: TrustInput = json_input(request)?;
            settings::trust_sender(conn, user, &input.sender)?;
            Ok(Response::empty_204())
        },
        (PUT) (/api/settings/list-density) => {
            let input: DensityInput = json_input(request)?;
            settings::set_density(conn, user, input.list_density)?;
            Ok(Response::empty_204())
        },
        (GET) (/api/accounts/{id: AccountId}/notifications) => {
            require_account(conn, user, id)?;
            Ok(Response::json(&notifications::get(conn, id)?))
        },
        (PUT) (/api/accounts/{id: AccountId}/notifications) => {
            require_account(conn, user, id)?;
            let input: NotificationsInput = json_input(request)?;
            let tx = conn.transaction()?;
            let saved = notifications::save(&tx, cipher, user, id, &input)?;
            tx.commit()?;
            Ok(Response::json(&saved))
        },
        (POST) (/api/accounts/{id: AccountId}/notifications/test) => {
            require_account(conn, user, id)?;
            // The push goes out on the notifier thread; the result arrives as a live event.
            state.services.notifier.send(Notice::Test { user, account: id });
            Ok(Response::empty_204().with_status_code(202))
        },
        _ => Err(AppError::NotFound)
    )
}

/// Writing mail, and whatever [`rule_api`] answers.
fn draft_api(
    state: &AppState,
    conn: &mut Connection,
    user: UserId,
    request: &Request,
) -> Result<Response, AppError> {
    router!(request,
        (POST) (/api/drafts) => {
            create_draft(conn, user, request)
        },
        (GET) (/api/drafts/{id: DraftId}) => {
            Ok(Response::json(&drafts::get(conn, user, id)?.ok_or(AppError::NotFound)?))
        },
        (PUT) (/api/drafts/{id: DraftId}) => {
            update_draft(state, conn, user, id, request)
        },
        (DELETE) (/api/drafts/{id: DraftId}) => {
            discard_draft(state, conn, user, id)
        },
        (POST) (/api/drafts/{id: DraftId}/close) => {
            close_draft(state, conn, user, id, request)
        },
        (POST) (/api/drafts/{id: DraftId}/send) => {
            send_draft(state, conn, user, id)
        },
        (POST) (/api/drafts/{id: DraftId}/undo) => {
            undo_send(conn, user, id)
        },
        (POST) (/api/drafts/{id: DraftId}/files) => {
            attach_file(state, conn, user, id, request)
        },
        (DELETE) (/api/drafts/{id: DraftId}/files/{file: FileId}) => {
            drafts::remove_file(conn, user, id, file)?;
            Ok(Response::empty_204())
        },
        (POST) (/api/markdown) => {
            let input: MarkdownInput = json_input(request)?;
            Ok(Response::json(&Preview { html: compose::preview(&input.text) }))
        },
        (GET) (/api/contacts) => {
            Ok(Response::json(&drafts::contacts(conn, user)?))
        },
        _ => rule_api(state, conn, user, request)
    )
}

/// Reading and filing messages, and whatever [`draft_api`] answers.
fn message_api(
    state: &AppState,
    conn: &mut Connection,
    user: UserId,
    request: &Request,
) -> Result<Response, AppError> {
    router!(request,
        (GET) (/api/messages/{id: MessageId}) => {
            get_message(state, conn, user, id)
        },
        (PUT) (/api/messages/{id: MessageId}/flags) => {
            set_flags(state, conn, user, id, request)
        },
        (POST) (/api/messages/{id: MessageId}/move) => {
            let input: MoveInput = json_input(request)?;
            relocate(state, conn, user, id, input.from, Some(input.to))
        },
        (POST) (/api/messages/{id: MessageId}/delete) => {
            let input: DeleteInput = json_input(request)?;
            relocate(state, conn, user, id, input.from, None)
        },
        (GET) (/api/messages/{id: MessageId}/body) => {
            message_html(state, conn, user, id, request)
        },
        (POST) (/api/messages/{id: MessageId}/attachments/{section: String}) => {
            prepare_attachment(state, conn, user, id, &section)
        },
        (GET) (/api/messages/{id: MessageId}/attachments/{section: String}) => {
            download_attachment(state, conn, user, id, &section)
        },
        (POST) (/api/messages/{id: MessageId}/headers) => {
            message_headers(state, conn, user, id)
        },
        (POST) (/api/messages/{id: MessageId}/unsubscribe) => {
            request_unsubscribe(state, conn, user, id)
        },
        (POST) (/api/messages/{id: MessageId}/edit) => {
            let draft = drafts::for_message(conn, user, id, sync::unix_now())?;
            Ok(Response::json(&draft))
        },
        _ => draft_api(state, conn, user, request)
    )
}

/// Routes a request to the function that answers it. The routes are split by subject; each
/// part hands on what it does not know.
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
        (POST) (/api/accounts/{id: AccountId}/folders) => {
            create_folder(state, &conn, user, id, request)
        },
        (PUT) (/api/folders/{id: FolderId}) => {
            rename_folder(state, &conn, user, id, request)
        },
        (DELETE) (/api/folders/{id: FolderId}) => {
            delete_folder(state, &conn, user, id, request)
        },
        (PUT) (/api/folders/{id: FolderId}/color) => {
            color_folder(state, &conn, user, id, request)
        },
        (GET) (/api/folders/{id: FolderId}/messages) => {
            list_messages(&conn, user, id, request)
        },
        (GET) (/api/search) => {
            search_messages(state, &conn, user, request)
        },
        (POST) (/api/folders/{id: FolderId}/read) => {
            mark_folder_read(state, &mut conn, user, id)
        },
        (POST) (/api/folders/{id: FolderId}/empty) => {
            empty_folder(state, &mut conn, user, id)
        },
        (GET) (/api/live) => {
            live(state, user, request)
        },
        _ => message_api(state, &mut conn, user, request)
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
    let started = Instant::now();
    let response = route(state, request).unwrap_or_else(Response::from);
    // URLs carry ids and page cursors, never secrets. A search's words are the user's
    // own, so for a search only the path is logged.
    let path = request.url();
    let url = if path == "/api/search" {
        path.as_str()
    } else {
        request.raw_url()
    };
    tracing::debug!(
        method = request.method(),
        url,
        status = response.status_code,
        ms = started.elapsed().as_millis(),
        "request"
    );
    response
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use serde_json::{Value, json};

    use super::*;
    use crate::config::test_config;
    use crate::jobs::tests::{services, test_services};
    use crate::remote::Role;
    use crate::remote::fake::{FakeFolder, FakeMessage, FakeStore};
    use crate::sync::{self, EarlyMail};

    const PROXY: &str = "10.0.0.2:40000";
    const ORIGIN: &str = "https://mail.example.com";

    fn state() -> AppState {
        let services = services();
        let workers = Workers::without_watchers(Arc::clone(&services));
        AppState::new(test_config(), services, workers)
    }

    /// Like [`state`], but jobs stay queued: no worker fails to log in and puts back what
    /// a request changed locally while the test looks at it.
    fn idle_state() -> AppState {
        let services = services();
        let workers = Workers::idle(Arc::clone(&services));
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
        let body = body.map_or_default(|body| body.to_string().into_bytes());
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
        assert!(!html.contains(VERSION_PLACEHOLDER));
        assert!(html.contains(&format!(">rsmail {VERSION}<")));
        assert!(!html.contains(REPOSITORY_PLACEHOLDER));
        assert!(html.contains(r#"href="https://github.com/uintptr/rsmail""#));
        let notes = format!("https://github.com/uintptr/rsmail/releases/tag/v{VERSION}");
        assert!(html.contains(&format!("href=\"{notes}\"")));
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
        let html = r#"<p onclick="steal()">Hi <img src="https://tracker.example/p.gif"></p>
                      <script>alert(1)</script>"#;
        synced_account_with(state, FakeMessage::html(1, "h@x", "Newsletter", html))
    }

    /// Like [`synced_account`], with `message` as the inbox's only message.
    fn synced_account_with(state: &AppState, message: FakeMessage) -> AccountId {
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
        let mut store = FakeStore::new(vec![FakeFolder {
            messages: vec![message],
            ..FakeFolder::new("INBOX", Some(Role::Inbox))
        }]);
        sync::sync_account(pool, &mut store, account, &mut EarlyMail::default(), |_| {})
            .expect("synced");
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
    fn mail_pages_never_run_scripts_and_share_the_origin_only_on_a_phone() {
        for images in [false, true] {
            for fit in [false, true] {
                let policy = mail_page_policy(images, fit);
                assert!(policy.starts_with("default-src 'none';"), "{policy}");
                assert!(policy.contains("; sandbox "), "{policy}");
                assert!(!policy.contains("script"), "{policy}");
                assert_eq!(policy.contains("allow-same-origin"), fit, "{policy}");
            }
        }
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
        let fitted = send(
            &state,
            "GET",
            &format!("/api/messages/{id}/body?fit=1"),
            None,
        );
        assert!(text_body(fitted).contains(display::FIT_STYLE));
        let page = text_body(blocked);
        assert!(!page.contains(display::FIT_STYLE), "{page}");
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
            &format!("/api/messages/{id}/flags"),
            Some(json!({"seen": true})),
        );
        let folders = json_body(send(&state, "GET", &folders_url, None));
        let shown = json_body(send(&state, "GET", &format!("/api/messages/{id}"), None));
        let missing = send(
            &state,
            "PUT",
            "/api/messages/999/flags",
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
    fn reading_or_moving_mail_here_tells_the_notifier() {
        let test = test_services();
        let workers = Workers::idle(Arc::clone(&test.services));
        let state = AppState::new(test_config(), Arc::clone(&test.services), workers);
        let account = synced_account(&state);
        let id = only_message(&state);
        let inbox: i64 = state
            .services
            .pool
            .get()
            .expect("connection")
            .query_row("SELECT id FROM folders WHERE role = 'inbox'", [], |row| {
                row.get(0)
            })
            .expect("inbox");
        let told = |method, url: &str, body| {
            test.notices.try_iter().for_each(drop);
            assert_eq!(send(&state, method, url, Some(body)).status_code, 204);
            test.notices.try_iter().collect::<Vec<Notice>>()
        };

        let read = told(
            "PUT",
            &format!("/api/messages/{id}/flags"),
            json!({"seen": true}),
        );
        let deleted = told(
            "POST",
            &format!("/api/messages/{id}/delete"),
            json!({"from": inbox}),
        );

        let changed = Notice::MailChanged {
            user: UserId::from(1),
            account,
        };
        assert_eq!([read, deleted], [vec![changed.clone()], vec![changed]]);
    }

    #[test]
    fn a_folder_can_be_marked_read_over_the_api() {
        let state = idle_state();
        let account = synced_account(&state);
        let folders_url = format!("/api/accounts/{}/folders", i64::from(account));
        let inbox = json_body(send(&state, "GET", &folders_url, None))[0]["id"].clone();
        let url = format!("/api/folders/{inbox}/read");

        let marked = json_body(send(&state, "POST", &url, None));
        let folders = json_body(send(&state, "GET", &folders_url, None));
        let again = json_body(send(&state, "POST", &url, None));
        let missing = send(&state, "POST", "/api/folders/999/read", None);
        let stranger = send_as(&state, "eve", "POST", &url, None);

        assert_eq!(marked, json!({"marked": 1}));
        assert_eq!(folders[0]["unread"], 0);
        assert_eq!(again, json!({"marked": 0}));
        assert_eq!(missing.status_code, 404);
        assert_eq!(stranger.status_code, 404);
    }

    #[test]
    fn trash_and_junk_can_be_emptied_over_the_api() {
        let state = idle_state();
        let account = synced_account(&state);
        let folders_url = format!("/api/accounts/{}/folders", i64::from(account));
        let folder = json_body(send(&state, "GET", &folders_url, None))[0]["id"].clone();
        let url = format!("/api/folders/{folder}/empty");

        let not_trash = send(&state, "POST", &url, None);
        state
            .services
            .pool
            .get()
            .expect("connection")
            .execute("UPDATE folders SET role = 'trash'", [])
            .expect("now Trash");
        let emptied = json_body(send(&state, "POST", &url, None));
        let folders = json_body(send(&state, "GET", &folders_url, None));
        let again = json_body(send(&state, "POST", &url, None));
        let missing = send(&state, "POST", "/api/folders/999/empty", None);
        let stranger = send_as(&state, "eve", "POST", &url, None);
        let queued: i64 = state
            .services
            .pool
            .get()
            .expect("connection")
            .query_row(
                "SELECT count(*) FROM jobs WHERE payload LIKE '{\"kind\":\"empty\"%'",
                [],
                |row| row.get(0),
            )
            .expect("count");

        assert_eq!(not_trash.status_code, 400, "only Trash and Junk");
        assert_eq!(emptied, json!({"deleted": 1}));
        assert_eq!(folders[0]["total"], 0);
        assert_eq!(again, json!({"deleted": 0}));
        assert_eq!(missing.status_code, 404);
        assert_eq!(stranger.status_code, 404);
        assert_eq!(queued, 1);
    }

    #[test]
    fn messages_can_be_starred_moved_and_deleted_over_the_api() {
        let state = idle_state();
        let account = synced_account(&state);
        let id = only_message(&state);
        let folders_url = format!("/api/accounts/{}/folders", i64::from(account));
        let inbox = json_body(send(&state, "GET", &folders_url, None))[0]["id"].clone();

        let starred = send(
            &state,
            "PUT",
            &format!("/api/messages/{id}/flags"),
            Some(json!({"flagged": true})),
        );
        let shown = json_body(send(&state, "GET", &format!("/api/messages/{id}"), None));
        let into_itself = send(
            &state,
            "POST",
            &format!("/api/messages/{id}/move"),
            Some(json!({"from": inbox, "to": inbox})),
        );
        let nowhere = send(
            &state,
            "POST",
            &format!("/api/messages/{id}/move"),
            Some(json!({"from": inbox, "to": 999})),
        );
        let missing_target = send(
            &state,
            "POST",
            &format!("/api/messages/{id}/move"),
            Some(json!({"from": inbox})),
        );
        let deleted = send(
            &state,
            "POST",
            &format!("/api/messages/{id}/delete"),
            Some(json!({"from": inbox})),
        );
        let folders = json_body(send(&state, "GET", &folders_url, None));

        assert_eq!(starred.status_code, 204);
        assert_eq!(shown["flagged"], true);
        assert_eq!(into_itself.status_code, 400);
        assert_eq!(nowhere.status_code, 404);
        assert_eq!(
            missing_target.status_code, 400,
            "a move without a target never deletes"
        );
        assert_eq!(deleted.status_code, 204);
        assert_eq!(folders[0]["total"], 0);
    }

    #[test]
    fn folders_can_be_created_renamed_and_deleted_over_the_api() {
        let state = idle_state();
        let account = synced_account(&state);
        let folders_url = format!("/api/accounts/{}/folders", i64::from(account));
        let folder: i64 = {
            let conn = state.services.pool.get().expect("connection");
            conn.query_row(
                "INSERT INTO folders (account_id, name, display_name, depth, position) \
                 VALUES (?1, 'Bills', 'Bills', 0, 9) RETURNING id",
                [account],
                |row| row.get(0),
            )
            .expect("folder")
        };
        let inbox = &json_body(send(&state, "GET", &folders_url, None))[0]["id"];
        let url = format!("/api/folders/{folder}");
        let inbox_url = format!("/api/folders/{inbox}");

        let accepted = [
            send(
                &state,
                "POST",
                &folders_url,
                Some(json!({ "name": " Trips ", "parent": folder, "request": "a" })),
            ),
            send(
                &state,
                "PUT",
                &url,
                Some(json!({ "name": "Paid", "spot": { "inside": folder }, "request": "b" })),
            ),
            send(&state, "DELETE", &url, Some(json!({ "request": "c" }))),
        ];
        let refused = [
            send(
                &state,
                "POST",
                &folders_url,
                Some(json!({ "name": " ", "request": "d" })),
            ),
            send(
                &state,
                "PUT",
                &inbox_url,
                Some(json!({ "name": "In", "spot": "stay", "request": "d" })),
            ),
            send(
                &state,
                "DELETE",
                &inbox_url,
                Some(json!({ "request": "d" })),
            ),
        ];
        let missing = [
            send(
                &state,
                "POST",
                &folders_url,
                Some(json!({ "name": "Trips", "parent": 999, "request": "d" })),
            ),
            send_as(
                &state,
                "eve",
                "POST",
                &folders_url,
                Some(json!({ "name": "Trips", "request": "d" })),
            ),
            send_as(
                &state,
                "eve",
                "DELETE",
                &url,
                Some(json!({ "request": "d" })),
            ),
        ];

        let queued: Vec<Value> = state
            .services
            .pool
            .get()
            .expect("connection")
            .prepare("SELECT payload FROM jobs WHERE payload LIKE '%_folder%' ORDER BY id")
            .expect("query prepares")
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query runs")
            .map(|payload| serde_json::from_str(&payload.expect("row")).expect("JSON"))
            .collect();
        assert_eq!(
            queued,
            [
                json!({
                    "kind": "create_folder", "parent": folder, "name": "Trips", "request": "a"
                }),
                json!({
                    "kind": "rename_folder", "folder": folder,
                    "spot": { "inside": folder }, "name": "Paid", "request": "b"
                }),
                json!({ "kind": "delete_folder", "folder": folder, "request": "c" }),
            ]
        );
        assert_eq!(accepted.map(|response| response.status_code), [202; 3]);
        assert_eq!(refused.map(|response| response.status_code), [400; 3]);
        assert_eq!(missing.map(|response| response.status_code), [404; 3]);
    }

    #[test]
    fn a_folder_can_be_given_a_color_over_the_api() {
        let state = idle_state();
        let account = synced_account(&state);
        // Given back after each use: the requests need it too.
        let conn = || state.services.pool.get().expect("connection");
        let folder: i64 = conn()
            .query_row(
                "INSERT INTO folders (account_id, name, display_name, depth, position) \
                 VALUES (?1, 'Bills', 'Bills', 0, 9) RETURNING id",
                [account],
                |row| row.get(0),
            )
            .expect("folder");
        let folders_url = format!("/api/accounts/{}/folders", i64::from(account));
        let folders = || json_body(send(&state, "GET", &folders_url, None));
        let url = format!("/api/folders/{folder}/color");
        let inbox_url = format!("/api/folders/{}/color", folders()[0]["id"]);
        let tab = state.services.events.subscribe(UserId::from(1));
        let red = || Some(json!({"color": "red"}));

        let before = folders()[1]["color"].clone();
        let colored = send(&state, "PUT", &url, Some(json!({"color": "blue"})));
        let told: Value =
            serde_json::from_str(&tab.try_recv().expect("the tabs are told")).expect("JSON");
        let unknown = send(&state, "PUT", &url, Some(json!({"color": "#123456"})));
        let special = send(&state, "PUT", &inbox_url, red());
        let stranger = send_as(&state, "eve", "PUT", &url, red());
        let after = folders()[1]["color"].clone();
        conn()
            .execute(
                "UPDATE folders SET role = 'archive' WHERE id = ?1",
                [folder],
            )
            .expect("now a special folder");

        assert_eq!([before, after], ["none", "blue"]);
        assert_eq!(colored.status_code, 204);
        assert_eq!(
            told,
            json!({"type": "mailbox_changed", "account_id": account, "folder_id": folder})
        );
        assert_eq!([unknown.status_code, special.status_code], [400, 400]);
        assert_eq!(stranger.status_code, 404);
        assert_eq!(folders()[1]["color"], "none", "it has no menu to change it");
    }

    #[test]
    fn unread_mail_put_in_trash_is_marked_read_on_the_way() {
        // The move job queued for the inbox's message, moved to a new folder with `role`
        // after it was marked read (`read`) or not.
        let queued_move = |role: &str, read: bool| -> Value {
            let state = idle_state();
            let account = synced_account(&state);
            let id = only_message(&state);
            let (inbox, to): (i64, i64) = {
                let conn = state.services.pool.get().expect("connection");
                let to = conn
                    .query_row(
                        "INSERT INTO folders (account_id, name, display_name, depth, position, role) \
                         VALUES (?1, ?2, ?2, 0, 9, ?2) RETURNING id",
                        rusqlite::params![account, role],
                        |row| row.get(0),
                    )
                    .expect("folder");
                let inbox = conn
                    .query_row("SELECT id FROM folders WHERE role = 'inbox'", [], |row| {
                        row.get(0)
                    })
                    .expect("inbox");
                (inbox, to)
            };
            if read {
                let marked = send(
                    &state,
                    "PUT",
                    &format!("/api/messages/{id}/flags"),
                    Some(json!({"seen": true})),
                );
                assert_eq!(marked.status_code, 204);
            }
            let moved = send(
                &state,
                "POST",
                &format!("/api/messages/{id}/move"),
                Some(json!({"from": inbox, "to": to})),
            );
            assert_eq!(moved.status_code, 204);
            let payload: String = state
                .services
                .pool
                .get()
                .expect("connection")
                .query_row(
                    "SELECT payload FROM jobs WHERE payload LIKE '{\"kind\":\"move\"%'",
                    [],
                    |row| row.get(0),
                )
                .expect("move queued");
            serde_json::from_str(&payload).expect("json")
        };

        let trashed = queued_move("trash", false);
        let archived = queued_move("archive", false);
        let trashed_read = queued_move("trash", true);

        assert_eq!(trashed["mark_read"], true);
        assert_eq!(
            archived.get("mark_read"),
            None,
            "only Trash marks mail read"
        );
        assert_eq!(
            trashed_read.get("mark_read"),
            None,
            "nothing to mark when already read"
        );
    }

    #[test]
    fn a_message_in_a_folder_that_is_being_deleted_stays_as_it_is() {
        let state = idle_state();
        let account = synced_account(&state);
        let id = only_message(&state);
        let news = news_folder(&state, account);
        let inbox: FolderId = {
            let conn = state.services.pool.get().expect("connection");
            let inbox = conn
                .query_row("SELECT id FROM folders WHERE role = 'inbox'", [], |row| {
                    row.get(0)
                })
                .expect("inbox");
            let deletion = Job::DeleteFolder(Deletion {
                folder: inbox,
                request: "a".to_owned(),
                emptying: None,
            });
            jobs::enqueue(&conn, account, &deletion).expect("queued");
            inbox
        };

        let moved = send(
            &state,
            "POST",
            &format!("/api/messages/{id}/move"),
            Some(json!({ "from": inbox, "to": news })),
        );
        let flag = |change: Value| {
            let url = format!("/api/messages/{id}/flags");
            send(&state, "PUT", &url, Some(change)).status_code
        };
        let starred = flag(json!({ "flagged": true }));
        // Opening a message does this, and it ends up read in Trash anyway.
        let read = flag(json!({ "seen": true }));
        let unread = flag(json!({ "seen": false }));

        let folders_url = format!("/api/accounts/{}/folders", i64::from(account));
        let folders = json_body(send(&state, "GET", &folders_url, None));
        assert_eq!(moved.status_code, 409);
        assert_eq!((starred, read, unread), (409, 204, 409));
        assert_eq!(folders[0]["total"], 1, "it is still there");
        assert_eq!(folders[0]["unread"], 0);
    }

    /// Adds a folder named "News" to `account` and returns its id.
    fn news_folder(state: &AppState, account: AccountId) -> i64 {
        state
            .services
            .pool
            .get()
            .expect("connection")
            .query_row(
                "INSERT INTO folders (account_id, name, display_name, depth, position) \
                 VALUES (?1, 'News', 'News', 0, 9) RETURNING id",
                [account],
                |row| row.get(0),
            )
            .expect("folder")
    }

    #[test]
    fn rules_are_managed_over_the_api() {
        let state = idle_state();
        let account = synced_account(&state);
        let news = news_folder(&state, account);
        let list = format!("/api/accounts/{}/rules", i64::from(account));
        let form = |text: &str| {
            json!({
                "conditions": [{ "field": "subject", "how": "contains", "text": text }],
                "folder_id": news, "mark_read": true
            })
        };

        let created = send(&state, "POST", &list, Some(form("digest")));
        let status = created.status_code;
        let created = json_body(created);
        let first = format!("/api/rules/{}", created["rule"]["id"]);
        let second = json_body(send(&state, "POST", &list, Some(form("offers"))));
        let second = &second["rule"]["id"];
        let changed = json_body(send(&state, "PUT", &first, Some(form("weekly"))));
        let off = send(
            &state,
            "PUT",
            &format!("{first}/enabled"),
            Some(json!({ "enabled": false })),
        );
        let shifted = json_body(send(
            &state,
            "POST",
            &format!("/api/rules/{second}/shift"),
            Some(json!({ "direction": "up" })),
        ));
        let deleted = send(&state, "DELETE", &format!("/api/rules/{second}"), None);
        let left = json_body(send(&state, "GET", &list, None));

        assert_eq!(status, 201);
        assert_eq!(created["moved"], json!([]));
        assert_eq!(changed["rule"]["conditions"][0]["text"], "weekly");
        assert_eq!(off.status_code, 204);
        assert_eq!(&shifted[0]["id"], second);
        assert_eq!(shifted[1]["enabled"], false);
        assert_eq!(deleted.status_code, 204);
        assert_eq!(left.as_array().map(Vec::len), Some(1));
        assert_eq!(left[0]["folder"], "News");
        assert_eq!(left[0]["folder_id"], news);
        assert_eq!(queued_jobs(&state).first(), None, "no mail was moved");
    }

    #[test]
    fn a_new_rule_can_move_the_mail_already_in_the_inbox() {
        let state = idle_state();
        let account = synced_account(&state);
        let news = news_folder(&state, account);
        let message = only_message(&state);
        let tab = state.services.events.subscribe(
            state
                .services
                .pool
                .get()
                .expect("connection")
                .query_row("SELECT id FROM users", [], |row| row.get(0))
                .expect("user"),
        );
        let conditions = json!([{ "field": "from", "how": "is", "text": "ann@example.com" }]);
        let list = format!("/api/accounts/{}/rules", i64::from(account));

        let found = json_body(send(
            &state,
            "POST",
            &format!("{list}/matches"),
            Some(json!({ "conditions": conditions })),
        ));
        let refused = send(
            &state,
            "POST",
            &list,
            Some(json!({ "conditions": [], "folder_id": news, "apply": true })),
        );
        let kept = json_body(send(
            &state,
            "GET",
            &format!("/api/messages/{message}"),
            None,
        ));
        let created = json_body(send(
            &state,
            "POST",
            &list,
            Some(json!({ "conditions": conditions, "folder_id": news, "apply": true })),
        ));

        assert_eq!(found["count"], 1);
        assert_eq!(refused.status_code, 400);
        assert_eq!(json_body(refused)["error"], "Add a condition.");
        assert_eq!(
            kept["folders"].as_array().map(Vec::len),
            Some(1),
            "a refused rule moves nothing"
        );
        assert_eq!(created["moved"], json!([message]));
        let jobs = queued_jobs(&state);
        assert_eq!(jobs.len(), 1, "{jobs:?}");
        assert!(jobs[0].contains(r#""kind":"file""#), "{jobs:?}");
        wait_for_event(&tab, &["mailbox_changed"]);
    }

    #[test]
    fn other_users_rules_are_not_found() {
        let state = idle_state();
        let account = synced_account(&state);
        let news = news_folder(&state, account);
        let list = format!("/api/accounts/{}/rules", i64::from(account));
        let conditions = json!([{ "field": "from", "how": "is", "text": "ann@example.com" }]);
        let form = json!({ "conditions": conditions, "folder_id": news, "apply": true });
        let mine = json!({ "conditions": conditions, "folder_id": news });
        let created = json_body(send(&state, "POST", &list, Some(mine)));
        let rule = format!("/api/rules/{}", created["rule"]["id"]);

        let refused = [
            send_as(&state, "eve", "GET", &list, None),
            send_as(&state, "eve", "POST", &list, Some(form.clone())),
            send_as(
                &state,
                "eve",
                "POST",
                &format!("{list}/matches"),
                Some(json!({ "conditions": conditions })),
            ),
            send_as(&state, "eve", "PUT", &rule, Some(form)),
            send_as(
                &state,
                "eve",
                "PUT",
                &format!("{rule}/enabled"),
                Some(json!({ "enabled": false })),
            ),
            send_as(
                &state,
                "eve",
                "POST",
                &format!("{rule}/shift"),
                Some(json!({ "direction": "up" })),
            ),
            send_as(&state, "eve", "DELETE", &rule, None),
        ];
        let rules = json_body(send(&state, "GET", &list, None));

        assert!(refused.iter().all(|response| response.status_code == 404));
        assert_eq!(rules, json!([created["rule"]]));
        assert_eq!(queued_jobs(&state).first(), None);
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
    fn notifications_are_saved_per_account_and_a_test_push_is_queued() {
        let state = idle_state();
        let id_of = |response| json_body(response)["id"].as_i64().expect("id");
        let add = |email: &str| {
            let form = Some(account_form(email));
            id_of(send(&state, "POST", "/api/accounts", form))
        };
        let (work, home) = (add("work@example.com"), add("home@example.com"));
        let url = format!("/api/accounts/{work}/notifications");
        let test_url = format!("{url}/test");
        let form = |topic: &str| {
            Some(json!({
                "push": true, "ntfy_url": "https://ntfy.example.com", "ntfy_topic": topic,
                "ntfy_token": "tk_x", "ntfy_detail": "full"
            }))
        };

        let saved = send(&state, "PUT", &url, form("joe-mail"));
        let refused = send(&state, "PUT", &url, form("no spaces"));
        let test_push = send(&state, "POST", &test_url, Some(json!({})));
        let read = json_body(send(&state, "GET", &url, None));
        let other_url = format!("/api/accounts/{home}/notifications");
        let other = json_body(send(&state, "GET", &other_url, None));
        let strangers = [
            send_as(&state, "eve", "GET", &url, None),
            send_as(&state, "eve", "PUT", &url, form("eve")),
            send_as(&state, "eve", "POST", &test_url, Some(json!({}))),
        ];

        assert_eq!(saved.status_code, 200);
        assert_eq!(refused.status_code, 400);
        assert_eq!(test_push.status_code, 202);
        assert_eq!(read["ntfy_topic"], "joe-mail");
        assert_eq!(
            (&read["push"], &read["ntfy_has_token"]),
            (&json!(true), &json!(true))
        );
        assert!(read.get("ntfy_token").is_none());
        assert_eq!(other["push"], false, "the other account keeps its own");
        assert!(strangers.iter().all(|response| response.status_code == 404));
    }

    #[test]
    fn the_list_density_has_its_own_call() {
        let state = state();
        let density_url = "/api/settings/list-density";

        let before = json_body(send(&state, "GET", "/api/settings", None));
        let roomy = send(
            &state,
            "PUT",
            density_url,
            Some(json!({"list_density": "comfortable"})),
        );
        let refused = send(
            &state,
            "PUT",
            density_url,
            Some(json!({"list_density": "tiny"})),
        );
        let after = json_body(send(&state, "GET", "/api/settings", None));

        assert_eq!(before["list_density"], "compact");
        assert_eq!(roomy.status_code, 204);
        assert_eq!(refused.status_code, 400);
        assert_eq!(after["list_density"], "comfortable");
    }

    /// Does a worker's part of a download by hand (the test account's password does not
    /// decrypt, so no worker could log in).
    fn store_part(state: &AppState, message: i64, section: &str, content: &[u8]) {
        let key = state.services.cache.put(content).expect("stored");
        let conn = state.services.pool.get().expect("connection");
        let size = u64::try_from(content.len()).expect("small");
        cache::record(&conn, MessageId::from(message), section, &key, size, 0).expect("recorded");
    }

    /// What opening message `id` would ask of the server.
    fn reader_job_for(state: &AppState, id: i64) -> Option<Job> {
        let conn = state.services.pool.get().expect("connection");
        let id = MessageId::from(id);
        let user = UserId::from(1);
        let message = mailbox::get_message(&conn, user, id)
            .expect("loaded")
            .expect("found");
        reader_job(state, &conn, id, &message).expect("decided")
    }

    /// Waits for a live event of joe's that contains every one of `parts`.
    fn wait_for_event(tab: &std::sync::mpsc::Receiver<Arc<str>>, parts: &[&str]) -> String {
        let started = Instant::now();
        loop {
            let left = std::time::Duration::from_secs(5).saturating_sub(started.elapsed());
            let event = tab.recv_timeout(left).expect("the event arrives");
            if parts.iter().all(|part| event.contains(part)) {
                return event.to_string();
            }
        }
    }

    #[test]
    fn search_finds_the_users_mail_and_marks_the_matched_words() {
        let state = state();
        let account = i64::from(synced_account_with(
            &state,
            FakeMessage::text(
                1,
                "maya@example.net",
                "Quarterly invoice",
                "Please pay the invoice by Friday.",
            ),
        ));
        // A PDF whose text was read: its words are found too.
        state
            .services
            .pool
            .get()
            .expect("connection")
            .execute(
                "INSERT INTO attachments (message_id, section, filename, mime_type, size, text, \
                 text_read_at) SELECT id, '2', 'terms.pdf', 'application/pdf', 10, \
                 'Payment is due within thirty days.', 0 FROM messages",
                [],
            )
            .expect("attachment added");
        search::index_now(&state.services);
        let folders = json_body(send(
            &state,
            "GET",
            &format!("/api/accounts/{account}/folders"),
            None,
        ));
        let inbox = &folders[0]["id"];
        let get = |user: &str, query: &str| {
            send_as(
                &state,
                user,
                "GET",
                &format!("/api/search?account={account}&{query}"),
                None,
            )
        };

        let found = json_body(get("joe", "q=invoi"));
        let typo = json_body(get("joe", "q=invoise%20"));
        let attached = json_body(get("joe", "q=thirty%20"));
        let scoped = json_body(get("joe", &format!("folder={inbox}&q=friday%20")));
        let nothing = json_body(get("joe", "q=%20%21"));
        let too_far = get("joe", "q=invoice&offset=10001");
        let stranger = get("anna", "q=invoice");
        let no_account = send(&state, "GET", "/api/search?q=invoice", None);

        let row = &found["messages"][0];
        assert_eq!(found["total"], 1);
        assert_eq!(found["next"], Value::Null);
        assert_eq!(&row["folder_id"], inbox);
        assert_eq!(row["subject"], "Quarterly invoice");
        assert_eq!(
            row["marks"]["subject"],
            json!(["Quarterly ", "invoice", ""])
        );
        assert_eq!(
            row["marks"]["snippet"],
            json!(["Please pay the ", "invoice", " by Friday."])
        );
        assert_eq!(found["typos"], false);
        assert_eq!(
            attached["messages"][0]["marks"]["snippet"],
            json!(["terms.pdf: Payment is due within ", "thirty", " days."])
        );
        assert_eq!(typo["total"], 1);
        assert_eq!(typo["typos"], true);
        assert_eq!(
            typo["messages"][0]["marks"]["subject"],
            json!(["Quarterly ", "invoice", ""])
        );
        assert_eq!(scoped["total"], 1);
        assert_eq!(nothing["total"], 0);
        assert_eq!(too_far.status_code, 400);
        assert_eq!(stranger.status_code, 404);
        assert_eq!(no_account.status_code, 400);
    }

    #[test]
    fn whole_headers_are_downloaded_on_request_then_kept() {
        let state = state();
        synced_account(&state);
        let id = only_message(&state);
        let url = format!("/api/messages/{id}/headers");
        let tab = state.services.events.subscribe(UserId::from(1));
        let raw = "Subject: Hi\r\nX-Spam-Status: No\r\n\r\n";

        let queued = send(&state, "POST", &url, None);
        // The worker takes the job; it cannot log in here, so the download fails.
        let failed = wait_for_event(&tab, &[r#""headers_ready""#]);
        mailbox::store_headers(
            &state.services.pool.get().expect("connection"),
            MessageId::from(id),
            raw.as_bytes(),
        )
        .expect("stored");
        let kept = send(&state, "POST", &url, None);
        let unknown = send(&state, "POST", "/api/messages/999999/headers", None);

        assert_eq!(queued.status_code, 202);
        assert!(failed.contains("cannot be decrypted"), "{failed}");
        assert_eq!(json_body(kept), json!({ "headers": raw }));
        assert_eq!(unknown.status_code, 404);
    }

    /// The payloads of the jobs waiting in the queue.
    fn queued_jobs(state: &AppState) -> Vec<String> {
        state
            .services
            .pool
            .get()
            .expect("connection")
            .prepare("SELECT payload FROM jobs ORDER BY id")
            .expect("query")
            .query_map([], |row| row.get(0))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("payloads")
    }

    /// An HTML newsletter whose header holds `fields`.
    fn newsletter(fields: &str) -> FakeMessage {
        let html = r#"<p>Five winter hikes</p><img src="https://news.example/hills.jpg">"#;
        let mut message = FakeMessage::html(1, "n@x", "Winter hikes", html);
        message.header = format!("{fields}{}", message.header);
        message
    }

    #[test]
    fn the_reader_offers_a_list_s_one_click_unsubscribe_and_queues_it() {
        let state = idle_state();
        synced_account_with(
            &state,
            newsletter(
                "List-Unsubscribe: <mailto:u@news.example>, <https://news.example/u?id=7>\r\n\
                 List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n",
            ),
        );
        let id = only_message(&state);

        let reader = json_body(send(&state, "GET", &format!("/api/messages/{id}"), None));
        let asked = send(
            &state,
            "POST",
            &format!("/api/messages/{id}/unsubscribe"),
            None,
        );
        let unknown = send(&state, "POST", "/api/messages/999999/unsubscribe", None);

        assert_eq!(
            reader["unsubscribe"],
            json!({ "method": "one_click", "host": "news.example" })
        );
        assert_eq!(reader["unsubscribe_pending"], false);
        assert_eq!(reader["unsubscribed_at"], Value::Null);
        assert_eq!(reader["remote_images"], true);
        assert_eq!(asked.status_code, 202);
        assert_eq!(unknown.status_code, 404);
        assert_eq!(
            queued_jobs(&state),
            [format!(r#"{{"kind":"unsubscribe","message":{id}}}"#)]
        );
    }

    #[test]
    fn a_list_with_only_a_page_is_opened_by_the_user() {
        let state = idle_state();
        synced_account_with(
            &state,
            newsletter("List-Unsubscribe: <https://news.example/u?id=7>\r\n"),
        );
        let id = only_message(&state);

        let reader = json_body(send(&state, "GET", &format!("/api/messages/{id}"), None));
        let asked = send(
            &state,
            "POST",
            &format!("/api/messages/{id}/unsubscribe"),
            None,
        );

        assert_eq!(
            reader["unsubscribe"],
            json!({ "method": "link", "url": "https://news.example/u?id=7", "host": "news.example" })
        );
        assert_eq!(asked.status_code, 409);
        assert_eq!(queued_jobs(&state).first(), None);
    }

    #[test]
    fn plain_mail_offers_no_unsubscribe_and_has_no_remote_images() {
        let state = idle_state();
        synced_account_with(&state, FakeMessage::text(1, "t@x", "Lunch", "Noon?"));
        let id = only_message(&state);

        let reader = json_body(send(&state, "GET", &format!("/api/messages/{id}"), None));

        assert_eq!(reader["unsubscribe"], Value::Null);
        assert_eq!(reader["unsubscribe_pending"], false);
        assert_eq!(reader["remote_images"], false);
    }

    #[test]
    fn a_message_stored_before_list_fields_were_kept_gets_them_from_its_header() {
        let state = idle_state();
        synced_account_with(&state, newsletter(""));
        let id = only_message(&state);
        let conn = state.services.pool.get().expect("connection");
        conn.execute("UPDATE messages SET list_unsubscribe = NULL", [])
            .expect("aged");
        drop(conn);

        let before = json_body(send(&state, "GET", &format!("/api/messages/{id}"), None));
        let queued = queued_jobs(&state);
        mailbox::store_headers(
            &state.services.pool.get().expect("connection"),
            MessageId::from(id),
            b"Subject: Winter hikes\r\nList-Unsubscribe: <mailto:u@news.example>\r\n\r\n",
        )
        .expect("stored");
        let after = json_body(send(&state, "GET", &format!("/api/messages/{id}"), None));

        assert_eq!(before["unsubscribe"], Value::Null);
        assert_eq!(before["unsubscribe_pending"], true);
        assert_eq!(
            queued,
            [format!(r#"{{"kind":"fetch_headers","message":{id}}}"#)]
        );
        assert_eq!(
            after["unsubscribe"],
            json!({ "method": "mail", "address": "u@news.example" })
        );
        assert_eq!(after["unsubscribe_pending"], false);
    }

    #[test]
    fn attachments_are_readied_then_downloaded_as_files() {
        let state = state();
        synced_account_with(&state, FakeMessage::with_image_and_pdf(1, "logo@x"));
        let id = only_message(&state);
        let url = format!("/api/messages/{id}/attachments/3");

        let tab = state.services.events.subscribe(UserId::from(1));
        let before_open = reader_job_for(&state, id);
        let reader = json_body(send(&state, "GET", &format!("/api/messages/{id}"), None));
        let queued = send(&state, "POST", &url, None);
        // The worker takes the job; it cannot log in here, so the download fails.
        let failed = wait_for_event(&tab, &[r#""parts_ready""#, r#""sections":["3"]"#]);
        let early = send(&state, "GET", &url, None);
        let unknown = send(
            &state,
            "POST",
            &format!("/api/messages/{id}/attachments/9"),
            None,
        );
        store_part(&state, id, "3", b"%PDF-1");
        let ready = send(&state, "POST", &url, None);
        let file = send(&state, "GET", &url, None);

        // Only the PDF is listed: the image belongs in the body.
        assert_eq!(reader["attachments"].as_array().map(Vec::len), Some(1));
        assert_eq!(reader["attachments"][0]["filename"], "report.pdf");
        assert_eq!(reader["images_pending"], true);
        assert_eq!(
            before_open,
            Some(Job::FetchParts {
                message: MessageId::from(id),
                sections: vec!["2".to_owned()]
            })
        );
        assert_eq!(queued.status_code, 202);
        assert!(failed.contains("cannot be decrypted"), "{failed}");
        assert_eq!(early.status_code, 404);
        assert_eq!(unknown.status_code, 404);
        assert_eq!(ready.status_code, 200);
        assert_eq!(json_body(ready), json!({"ready": true}));
        assert_eq!(header(&file, "Content-Type"), Some("application/pdf"));
        assert_eq!(
            header(&file, "Content-Disposition"),
            Some("attachment; filename=\"report.pdf\"; filename*=UTF-8''report.pdf")
        );
        assert_eq!(header(&file, "X-Content-Type-Options"), Some("nosniff"));
        assert_eq!(text_body(file), "%PDF-1");
    }

    #[test]
    fn images_the_html_shows_are_embedded_once_downloaded() {
        let state = state();
        synced_account_with(&state, FakeMessage::with_image_and_pdf(1, "logo@x"));
        let id = only_message(&state);
        let body_url = format!("/api/messages/{id}/body");

        let before = text_body(send(&state, "GET", &body_url, None));
        store_part(&state, id, "2", b"\x89PNG");
        let after = text_body(send(&state, "GET", &body_url, None));
        let reader = json_body(send(&state, "GET", &format!("/api/messages/{id}"), None));

        assert_eq!(reader_job_for(&state, id), None);
        assert!(before.contains(r#"src="cid:logo@x""#), "{before}");
        assert!(
            after.contains(r#"src="data:image/png;base64,iVBORw==""#),
            "{after}"
        );
        assert_eq!(reader["images_pending"], false);
    }

    #[test]
    fn opening_a_message_stored_before_content_ids_reads_it_again() {
        let state = state();
        synced_account_with(&state, FakeMessage::with_image_and_pdf(1, "logo@x"));
        let id = only_message(&state);
        state
            .services
            .pool
            .get()
            .expect("connection")
            .execute("UPDATE messages SET refresh = 1", [])
            .expect("aged");

        let job = reader_job_for(&state, id);
        let reader = json_body(send(&state, "GET", &format!("/api/messages/{id}"), None));

        assert_eq!(
            job,
            Some(Job::Refresh {
                message: MessageId::from(id)
            })
        );
        assert_eq!(reader["refreshing"], true);
        assert_eq!(reader["images_pending"], false);
    }

    #[test]
    fn downloads_get_a_safe_name_and_type() {
        assert_eq!(
            content_disposition(
                Some("C:\\Users\\ann\\résumé \"final\".pdf"),
                "application/pdf"
            ),
            "attachment; filename=\"r_sum_ _final_.pdf\"; \
             filename*=UTF-8''r%C3%A9sum%C3%A9%20%22final%22.pdf"
        );
        assert_eq!(
            content_disposition(None, "message/rfc822"),
            "attachment; filename=\"message.eml\"; filename*=UTF-8''message.eml"
        );
        assert_eq!(download_type("text/html"), "text/html");
        assert_eq!(
            download_type("text/html; charset=x"),
            "application/octet-stream"
        );
        assert_eq!(image_type("image/svg+xml"), Some("image/svg+xml"));
        assert_eq!(image_type("image/png\"><script>"), None);
        assert_eq!(image_type("text/html"), None);
    }

    /// Posts a file to `url` as the composer does: the file as the body, its name in
    /// `X-Filename`.
    fn send_file(
        state: &AppState,
        url: &str,
        name: Option<&str>,
        mime_type: &str,
        content: &[u8],
    ) -> Response {
        let mut headers = vec![
            ("Remote-User".to_owned(), "joe".to_owned()),
            ("Origin".to_owned(), ORIGIN.to_owned()),
            ("Content-Type".to_owned(), mime_type.to_owned()),
        ];
        if let Some(name) = name {
            headers.push(("X-Filename".to_owned(), name.to_owned()));
        }
        let request = Request::fake_http_from(
            PROXY.parse().expect("valid peer"),
            "POST",
            url,
            headers,
            content.to_vec(),
        );
        handle(state, &request)
    }

    #[test]
    fn drafts_are_written_sent_and_taken_back_over_the_api() {
        let state = state();
        let account = synced_account(&state);
        let message = only_message(&state);
        let account_id = i64::from(account);

        let created = send(
            &state,
            "POST",
            "/api/drafts",
            Some(json!({"account": account_id, "to": "ann@example.org", "subject": "Lunch"})),
        );
        assert_eq!(created.status_code, 201);
        let draft = json_body(created);
        let id = draft["id"].as_i64().expect("an id");
        let url = format!("/api/drafts/{id}");
        let typed = send(
            &state,
            "PUT",
            &url,
            Some(json!({"to": "ann@example.org", "subject": "Lunch", "body": "**Noon?**"})),
        );
        let shown = json_body(send(&state, "GET", &url, None));
        let preview = json_body(send(
            &state,
            "POST",
            "/api/markdown",
            Some(json!({"text": "**Noon?**"})),
        ));
        let queued = send(&state, "POST", &format!("{url}/send"), None);
        let while_queued = send(&state, "PUT", &url, Some(json!({"body": "changed"})));
        let undone = send(&state, "POST", &format!("{url}/undo"), None);
        let job_left = {
            let conn = state.services.pool.get().expect("connection");
            let send = Job::Send {
                draft: DraftId::from(id),
            };
            jobs::cancel(&conn, account, &send).expect("checked")
        };
        let discarded = send(&state, "DELETE", &url, None);
        let gone = send(&state, "GET", &url, None);

        assert_eq!(draft["state"], "editing");
        assert_eq!(draft["to"], "ann@example.org");
        assert_eq!(typed.status_code, 204);
        assert_eq!(shown["body"], "**Noon?**");
        assert_eq!(preview["html"], "<p><strong>Noon?</strong></p>\n");
        assert_eq!(queued.status_code, 202);
        assert_eq!(json_body(queued), json!({"undo_ms": 10000}));
        assert_eq!(
            while_queued.status_code, 409,
            "a queued draft is not changed"
        );
        assert_eq!(undone.status_code, 200);
        assert_eq!(json_body(undone)["state"], "editing");
        assert!(!job_left, "undo takes the send job back");
        assert_eq!(discarded.status_code, 204);
        assert_eq!(gone.status_code, 404);

        let reply = send(
            &state,
            "POST",
            "/api/drafts",
            Some(json!({"account": account_id, "kind": "reply", "message": message})),
        );
        assert_eq!(reply.status_code, 201);
        let reply = json_body(reply);
        let reply_url = format!("/api/drafts/{}", reply["id"]);
        let closed = send(
            &state,
            "POST",
            &format!("{reply_url}/close"),
            Some(json!({"subject": "Re: Newsletter", "body": "Thanks"})),
        );
        let after_close = json_body(send(&state, "GET", &reply_url, None));
        let nobody = send(&state, "POST", &format!("{reply_url}/send"), None);
        let stranger = send_as(&state, "eve", "GET", &reply_url, None);

        assert_eq!(reply["subject"], "Re: Newsletter");
        assert_eq!(closed.status_code, 204);
        assert_eq!(
            after_close["body"], "Thanks",
            "closing saves the last edits"
        );
        assert_eq!(after_close["to"], "");
        assert_eq!(
            nobody.status_code, 400,
            "a draft without recipients is not sent"
        );
        assert_eq!(stranger.status_code, 404);
    }

    #[test]
    fn files_attach_to_drafts_under_a_safe_name() {
        let state = state();
        let account = synced_account(&state);
        let draft = json_body(send(
            &state,
            "POST",
            "/api/drafts",
            Some(json!({"account": i64::from(account)})),
        ));
        let url = format!("/api/drafts/{}", draft["id"]);
        let files_url = format!("{url}/files");

        let named = send_file(
            &state,
            &files_url,
            Some("..%2Fplans%2FQ1%20report.pdf"),
            "application/pdf",
            b"%PDF-1",
        );
        let unnamed = send_file(&state, &files_url, None, "not a type", b"data");
        let listed = json_body(send(&state, "GET", &url, None));
        let named = json_body(named);
        let removed = send(
            &state,
            "DELETE",
            &format!("{files_url}/{}", named["id"]),
            None,
        );
        let after = json_body(send(&state, "GET", &url, None));

        assert_eq!(named["filename"], "Q1 report.pdf");
        assert_eq!(named["mime_type"], "application/pdf");
        assert_eq!(named["size"], 6);
        assert_eq!(unnamed.status_code, 201);
        let unnamed = json_body(unnamed);
        assert_eq!(unnamed["filename"], "attachment");
        assert_eq!(unnamed["mime_type"], "application/octet-stream");
        assert_eq!(listed["files"].as_array().map(Vec::len), Some(2));
        assert_eq!(removed.status_code, 204);
        assert_eq!(after["files"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn upload_names_lose_their_folders_and_control_characters() {
        assert_eq!(
            upload_name(Some("C%3A%5Cfakepath%5Cnotes.txt")),
            "notes.txt"
        );
        assert_eq!(upload_name(Some("a%0Ab.txt")), "ab.txt");
        assert_eq!(upload_name(Some("%2F")), "attachment");
        assert_eq!(upload_name(None), "attachment");
    }

    #[test]
    fn contacts_come_from_the_users_mail() {
        let state = state();
        synced_account(&state);

        let contacts = send(&state, "GET", "/api/contacts", None);

        assert_eq!(contacts.status_code, 200);
        assert!(json_body(contacts).is_array());
    }
}
