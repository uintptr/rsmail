# rsmail design

rsmail is a self-hosted webmail client written in Rust. It replaces SnappyMail and keeps
what works there: multiple accounts, stored on the server, with a quick account switcher.
It fixes three things:

1. **Slow UI.** The browser never waits on IMAP. Every view is served from a local SQLite
   copy of the mail.
2. **No spell check.** The compose box is a plain `<textarea spellcheck="true">`, so the
   browser's own spell checker works.
3. **Mail arrives late.** The server syncs every account in the background all the time,
   using IMAP IDLE where the server supports it. New mail is pushed to open tabs, to
   browser notifications and to ntfy.

Code rules are in `CLAUDE_RUST.md`: synchronous code only, `rouille`, `rusqlite`, `imap`,
`lettre`, `ureq`, and Pico CSS with vanilla JS.

## Decisions

| Topic | Decision |
|---|---|
| Providers | Gmail with an app password, plus other hosted IMAP such as Hushmail. No OAuth2 in v1. |
| Sign-in | Authelia forward auth. rsmail trusts the `Remote-User` header from the proxy. |
| Users | Mail accounts belong to an Authelia username, so each person sees only their own. |
| Mail passwords | Encrypted with a key from `.env`, so background sync runs even after a restart. |
| Compose | Markdown, sent as `multipart/alternative` (plain text plus HTML made by `pulldown-cmark`). |
| Spell check | The browser's built-in spell checker on the compose textarea. |
| New-mail alerts | Live update in the open tab, browser notifications, and ntfy push. |
| Local copy | All headers and all message text. Attachments are downloaded when opened. |
| Account UI | One account at a time, with a SnappyMail-style switcher. No unified inbox in v1. |
| Not in v1 | Unified inbox, conversation threads, send-as aliases, address autocomplete, OAuth2. |

## Architecture

There is one process and one SQLite file. Request threads only read SQLite and add jobs to
a queue. All network I/O happens on background threads.

```
browser --HTTPS--> reverse proxy + Authelia --HTTP--> rouille request threads
                                                          |  read SQLite, enqueue jobs,
                                                          |  hold WebSockets
                                                          v
          +-------------------- SQLite (WAL) --------------------+
          ^                         ^                             |
   sync worker (per account)   action worker (per account)   event bus
   1 IMAP connection:          1 IMAP connection, opened      |-> WebSockets
   initial sync, IDLE/poll     on demand: flags, move,        |-> ntfy notifier thread
                               delete, attachments, SMTP send
```

### Threads

- **Request threads** (rouille). Handlers return `Result<Response, AppError>`. They never
  talk to IMAP, SMTP or ntfy.
- **Sync worker**, one per account, with its own IMAP connection:
  1. Log in, read `CAPABILITY`, and `LIST` the folders using SPECIAL-USE flags.
  2. Sync each folder, INBOX first and newest mail first, so recent mail is usable while
     older mail is still filling in.
  3. Stay in IDLE on INBOX and start IDLE again every 25 minutes. Each wake-up syncs INBOX
     incrementally.
  4. Every 5 minutes, leave IDLE and send `STATUS` to the other folders. Only folders that
     changed get synced.
  5. If the server lacks IDLE (some hosted providers), poll INBOX every 60 seconds instead.
  6. If the connection breaks, reconnect with backoff (1 s up to 5 min).
- **Action worker**, one per account. It opens a second IMAP connection when a job arrives
  and closes it after 5 minutes without work. It processes the durable `jobs` table: set
  flags, move (`UID MOVE` if the server has MOVE, otherwise COPY, STORE `\Deleted`,
  `UID EXPUNGE`), delete (move to Trash), fetch an attachment, send, save a draft, and
  test the connection.
- **Notifier**. It reads new-mail events and posts to each user's ntfy topic with `ureq`.

Each account uses at most 2 IMAP connections, which keeps it under provider limits
(Gmail allows 15 per account).

### Sync rules

- Folders are tracked by `UIDVALIDITY`. If it changes, the local copy of that folder is
  dropped and synced again.
- New messages: `UID FETCH <last_uid+1>:*` gets `FLAGS INTERNALDATE RFC822.SIZE
  BODYSTRUCTURE` and the header. Then only the text parts are fetched, each with its own
  MIME header (`BODY.PEEK[n.MIME]` + `BODY.PEEK[n]`). Joined together, these form a small
  valid message that `mail-parser` decodes (transfer encoding and charset). Attachments
  are never downloaded during sync.
- Flag changes made on other devices: with CONDSTORE, `FETCH (FLAGS) (CHANGEDSINCE
  <modseq>)`. Without it, all flags of the folder are fetched again on the 5-minute
  cycle.
- Deletions made elsewhere: compare `UID SEARCH ALL` with the local UIDs on the same cycle.
- Gmail (`X-GM-EXT-1`): every label appears as a folder and All Mail holds everything,
  so one message shows up in several folders. Message bodies are keyed by `X-GM-MSGID` and
  stored once; folder membership is stored separately. Mail sent through Gmail's SMTP is
  saved to Sent automatically, so rsmail does not APPEND it again.
- Local changes are optimistic. SQLite is updated and a live event is sent at once, then
  the job runs. If the job fails, the change is reverted and the browser gets an error
  event.

### Data model (SQLite, WAL mode)

```
users           (id, username UNIQUE)                         -- from Remote-User
user_settings   (user_id, ntfy_url, ntfy_token_enc, ntfy_detail, theme)
accounts        (id, user_id, label, email, display_name, sort_order,
                 imap_host, imap_port, smtp_host, smtp_port, login, password_enc,
                 capabilities, last_error)
folders         (id, account_id, name, delimiter, special_use, uidvalidity, uidnext,
                 highest_modseq, total, unread)
bodies          (id, account_id, gm_msgid NULL, message_id_hdr, subject, from_addr,
                 to_addrs, cc_addrs, date, snippet, text_body, html_body_clean,
                 has_attachments, size)
folder_messages (folder_id, uid, body_id, flags)              -- PK (folder_id, uid)
attachments     (body_id, part_id, filename, mime_type, size, cache_path NULL)
bodies_fts      FTS5 over (subject, from_addr, to_addrs, text_body), external content
jobs            (id, account_id, payload)    -- deleted once run; results go to their rows
drafts          (id, account_id, payload_json, updated_at)
```

- Message lists use keyset pagination on `(date, body_id)`, 100 rows per page, with an
  index on `folder_messages(folder_id, ...)` joined to `bodies(date)`.
- HTML is cleaned once, when the message is stored (`ammonia`), and served many times.
- Downloaded attachments live in `/data/attachments/<sha256>` with a size cap. When the
  cap is reached, the least recently used files are pruned.
- The schema version is tracked with `PRAGMA user_version`, and migrations run at startup.

## Security

- **Forward auth.** Every request must carry `Remote-User`. Requests from outside
  `RSMAIL_TRUSTED_PROXIES` (CIDR list) get 403, because anyone who can reach the port
  directly could forge the header. The container publishes no ports; it only joins the
  proxy's Docker network.
- **CSRF.** Any request other than GET must have an `Origin` header equal to
  `RSMAIL_PUBLIC_URL`.
- **Secrets.** Mail passwords and ntfy tokens are encrypted with XChaCha20-Poly1305 using
  `RSMAIL_SECRET_KEY` from `.env`. Each value gets a random nonce, and the row id is
  used as associated data, so a ciphertext copied to another row won't decrypt. In
  memory they are held in `secrecy` types and never logged.
- **Showing mail.** Message HTML is served from its own endpoint into an
  `<iframe sandbox>` (no scripts, no same-origin). A Content-Security-Policy header blocks
  remote images by default (`img-src 'self' data:`). The "load images" button reloads the
  frame with `img-src https:`. Inline `cid:` images are rewritten to rsmail's own
  attachment URLs.
- **ntfy privacy.** Each user picks what a push shows: the sender and subject, or only
  "N new messages in <account>".

## Web UI

The page is one HTML file with Pico CSS, our own stylesheet and vanilla JS, all embedded
in the binary. Theme light/dark follows the OS, with a toggle. Fonts come from Google
Fonts and are chosen in the UI milestone.

- **Header.** App name on the left and a search box in the middle. On the right is the
  account switcher, modelled on SnappyMail. The button shows the active account's label.
  Its menu lists every account (a check on the active one, and an unread count on each,
  which SnappyMail can't show because it doesn't sync in the background), then
  *Add account* and *Settings*, then *Log out* (`RSMAIL_LOGOUT_URL`, Authelia's logout).
  Switching accounts is instant because everything is local.
- **Body.** Three panes: folders with unread counts, the message list, and the reader. On
  narrow screens only one pane shows at a time.
- **Compose.** To/Cc/Bcc, Subject, and a Markdown textarea with `spellcheck="true"`. A
  preview is rendered by Rust (`POST /api/markdown`, debounced). Replies quote the
  original's text as a Markdown blockquote. Attachments are uploaded one at a time as raw
  bodies (`POST /api/uploads`, filename in a header), so no multipart parsing is needed.
  Drafts autosave locally and to the account's Drafts folder.
- **Live updates.** `GET /api/live` is a WebSocket carrying JSON events: `account_status`
  (milestone 1), later `new_mail`, `counts`, `message_changed`, `attachment_ready`,
  `job_failed`, `sync_progress`. When the tab is hidden, `new_mail` also shows a browser
  notification. A ping every 30 s keeps idle proxies from closing it.
- **Attachments.** Clicking one queues a fetch job (`202 Accepted`). The
  `attachment_ready` event then triggers the download from the local cache.

It is a WebSocket rather than Server-Sent Events because rouille's HTTP layer buffers
streamed bodies in 8 KB chunks, which would delay events. WebSocket frames are flushed
as soon as they are sent. On nginx the proxy needs the usual `Upgrade` headers (Caddy and
Traefik need no change). Each open tab holds one thread, which is fine at this scale.

## Configuration (`.env`)

| Variable | Purpose |
|---|---|
| `RSMAIL_SECRET_KEY` | 32-byte key, base64. Encrypts mail passwords and ntfy tokens. |
| `RSMAIL_DB_PATH` | SQLite file, default `/data/rsmail.db`. |
| `RSMAIL_BIND` | Listen address, default `0.0.0.0:8080`. |
| `RSMAIL_TRUSTED_PROXIES` | CIDRs allowed to send `Remote-User`, such as the proxy network. |
| `RSMAIL_PUBLIC_URL` | External URL. Used for the Origin check and in ntfy click links. |
| `RSMAIL_LOGOUT_URL` | Authelia logout URL. |
| `RSMAIL_DEV_USER` | Debug builds only: user assumed when `Remote-User` is absent, for local trials. |

Per-user settings (ntfy URL, topic, token and detail level) are stored in the database and
edited on the Settings page.

## Crates

`rouille` (HTTP and WebSockets), `rusqlite` with `bundled` (SQLite and FTS5),
`r2d2_sqlite` (connection pool), `imap` without its TLS features, `rustls` with
`aws-lc-rs` and `webpki-roots` (one TLS stack for IMAP and SMTP, with post-quantum key
exchange), `mail-parser` (MIME), `lettre` with the sync SMTP transport, `ammonia` (HTML
cleaning), `pulldown-cmark` (Markdown), `chacha20poly1305` (secrets), `secrecy`, `ureq`
(ntfy), `ipnet` (proxy CIDRs), `serde`/`serde_json`, `thiserror`/`anyhow`, `tracing`,
`dotenvy`. The event bus uses std `mpsc` channels.

`imap` is still a prerelease (`3.0.0-alpha.15`), and a prerelease must be pinned exactly,
which is an exception to the no-patch-version rule. All IMAP use goes through our own
`MailServer` trait. That keeps a later swap small and lets tests use an in-memory mock
server.

## Deployment

A multi-stage Dockerfile builds one binary into a slim runtime image. Data lives on one
volume (`/data`: the database plus the attachment cache). There are no published ports;
the container joins the reverse proxy's network, and the proxy applies Authelia forward
auth to every route.

## Milestones

1. **Foundation (done).** Config, schema and migrations, forward auth with proxy and Origin
   checks, secret encryption, account create/edit/delete with a connection test, and the
   UI shell with the account switcher.
2. **Read.** Initial sync of folders, headers and text bodies; the FTS index; the message
   list; the reader with cleaned HTML and the image toggle.
3. **Live.** IDLE and polling loops, unread counts, browser notifications, ntfy.
4. **Actions.** Job queue, read/unread and flags, move, delete, attachment download.
5. **Write.** Compose with Markdown preview, reply/forward, attachment upload, SMTP send,
   Sent handling, drafts.
6. **Ship.** Search UI, Dockerfile, a sample compose file with Authelia labels.

## Risks

- **`imap` crate maturity.** It is an alpha release and lacks QRESYNC. The trait boundary
  limits the damage, and raw commands can fill gaps.
- **First sync.** A large mailbox takes a while to sync for the first time. Syncing newest
  first makes it usable early, and fetching only text keeps it well under Gmail's daily
  IMAP download cap.
- **Provider quirks.** IDLE and CONDSTORE support vary (Hushmail is unverified), so every
  extension is optional and has a fallback.
