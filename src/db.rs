//! SQLite connection pool, schema migrations and typed row ids.

use std::fs;
use std::num::ParseIntError;
use std::path::Path;
use std::str::FromStr;

use anyhow::Context;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::Connection;
use rusqlite::types::{FromSql, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use serde::{Deserialize, Serialize};

/// Pool of SQLite connections shared by request threads and workers.
pub type Pool = r2d2::Pool<SqliteConnectionManager>;

/// Schema migrations, applied in order. `PRAGMA user_version` stores how many have run, so a
/// released migration must never be edited: append a new one instead.
const MIGRATIONS: &[&str] = &[
    r"
CREATE TABLE users (
    id       INTEGER PRIMARY KEY,
    username TEXT NOT NULL UNIQUE
) STRICT;

CREATE TABLE accounts (
    id           INTEGER PRIMARY KEY,
    user_id      INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    label        TEXT NOT NULL,
    email        TEXT NOT NULL,
    display_name TEXT,
    login        TEXT NOT NULL,
    password_enc BLOB NOT NULL,
    imap_host    TEXT NOT NULL,
    imap_port    INTEGER NOT NULL,
    smtp_host    TEXT NOT NULL,
    smtp_port    INTEGER NOT NULL,
    -- Unix time of the last finished connection check; NULL while a check is pending.
    checked_at   INTEGER,
    last_error   TEXT
) STRICT;
CREATE INDEX accounts_by_user ON accounts (user_id);

-- Pending background work. A row is deleted once its job has run.
CREATE TABLE jobs (
    id         INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    payload    TEXT NOT NULL
) STRICT;
CREATE INDEX jobs_by_account ON jobs (account_id, id);
",
    r#"
-- IMAP folders as last seen on the server.
CREATE TABLE folders (
    id           INTEGER PRIMARY KEY,
    account_id   INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    -- Name as the server spells it (modified UTF-7), used in IMAP commands.
    name         TEXT NOT NULL,
    display_name TEXT NOT NULL,
    depth        INTEGER NOT NULL,
    -- Display order: special folders first, then the others as a tree.
    position     INTEGER NOT NULL,
    -- inbox, drafts, sent, archive, all, flagged, junk or trash; NULL for other folders.
    role         TEXT,
    uid_validity INTEGER,
    -- Every message with a UID up to this one has been stored.
    synced_uid   INTEGER NOT NULL DEFAULT 0,
    total        INTEGER NOT NULL DEFAULT 0,
    unread       INTEGER NOT NULL DEFAULT 0,
    UNIQUE (account_id, name)
) STRICT;

-- One row per distinct message of an account. A message in several folders (Gmail labels,
-- copies) is stored once, matched by its Message-ID header.
CREATE TABLE messages (
    id              INTEGER PRIMARY KEY,
    account_id      INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    message_id      TEXT,
    date            INTEGER NOT NULL,
    subject         TEXT NOT NULL,
    from_name       TEXT NOT NULL,
    from_addr       TEXT NOT NULL,
    to_addrs        TEXT NOT NULL,
    cc_addrs        TEXT NOT NULL,
    snippet         TEXT NOT NULL,
    text_body       TEXT,
    -- Already cleaned by ammonia.
    html_body       TEXT,
    has_attachments INTEGER NOT NULL,
    size            INTEGER NOT NULL
) STRICT;
CREATE INDEX messages_by_message_id ON messages (account_id, message_id);

-- Which messages each folder holds, under which UID, with which flags.
CREATE TABLE folder_messages (
    folder_id  INTEGER NOT NULL REFERENCES folders (id) ON DELETE CASCADE,
    uid        INTEGER NOT NULL,
    message_id INTEGER NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    -- Copy of messages.date so the list index alone gives the sort order.
    date       INTEGER NOT NULL,
    -- Bit set: 1 seen, 2 flagged, 4 answered, 8 draft.
    flags      INTEGER NOT NULL,
    PRIMARY KEY (folder_id, uid)
) STRICT, WITHOUT ROWID;
CREATE INDEX folder_messages_by_date ON folder_messages (folder_id, date DESC, message_id DESC);
CREATE INDEX folder_messages_by_message ON folder_messages (message_id);

-- Attachment metadata; the content is downloaded on demand.
CREATE TABLE attachments (
    message_id INTEGER NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    -- IMAP section of the part, e.g. "2" or "1.3", or "TEXT" for a single-part message.
    section    TEXT NOT NULL,
    filename   TEXT,
    mime_type  TEXT NOT NULL,
    size       INTEGER NOT NULL,
    PRIMARY KEY (message_id, section)
) STRICT, WITHOUT ROWID;

-- Full-text index. Contentless: it stores only the index, not a second copy of the text.
CREATE VIRTUAL TABLE messages_fts USING fts5 (
    subject, sender, recipients, body,
    content = '', contentless_delete = 1
);
CREATE TRIGGER messages_fts_insert AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts (rowid, subject, sender, recipients, body)
    VALUES (new.id, new.subject, new.from_name || ' ' || new.from_addr,
            new.to_addrs || ' ' || new.cc_addrs, coalesce(new.text_body, ''));
END;
CREATE TRIGGER messages_fts_delete AFTER DELETE ON messages BEGIN
    DELETE FROM messages_fts WHERE rowid = old.id;
END;
"#,
    r"
-- The server's HIGHESTMODSEQ after the last sync (CONDSTORE servers only): flags that
-- changed since then can be fetched alone.
ALTER TABLE folders ADD COLUMN highest_modseq INTEGER;
-- The server's STATUS answer before the last complete sync. While STATUS still gives the
-- same answer the folder is skipped.
ALTER TABLE folders ADD COLUMN server_status TEXT;
-- When every stored message's flags were last compared with the server (Unix seconds).
-- Without CONDSTORE, STATUS cannot reveal a starred or answered message, so an
-- unchanged folder is still rechecked now and then.
ALTER TABLE folders ADD COLUMN flags_checked_at INTEGER NOT NULL DEFAULT 0;

CREATE TABLE user_settings (
    user_id        INTEGER PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    ntfy_url       TEXT,
    ntfy_topic     TEXT,
    -- Access token, encrypted like account passwords.
    ntfy_token_enc BLOB,
    -- 'full' shows sender and subject in the push; 'count' only how many arrived.
    ntfy_detail    TEXT NOT NULL DEFAULT 'full' CHECK (ntfy_detail IN ('full', 'count'))
) STRICT;
",
    r"
-- Display and reading preferences, shared by all of a user's accounts. A user without a
-- row gets the same defaults from the code.
-- Times: 'auto' follows the browser's locale.
ALTER TABLE user_settings ADD COLUMN time_format TEXT NOT NULL DEFAULT 'auto'
    CHECK (time_format IN ('auto', '12', '24'));
-- Where the reader sits: beside the list, below it, or instead of it.
ALTER TABLE user_settings ADD COLUMN layout TEXT NOT NULL DEFAULT 'right'
    CHECK (layout IN ('right', 'below', 'off'));
-- Smallest text size in message bodies, in CSS pixels; NULL keeps the sender's sizes.
ALTER TABLE user_settings ADD COLUMN min_font_px INTEGER;
-- Seconds a message stays open before it is marked read; NULL never marks it.
ALTER TABLE user_settings ADD COLUMN mark_read_delay INTEGER DEFAULT 1;
-- Which part to show when a message has both.
ALTER TABLE user_settings ADD COLUMN body_format TEXT NOT NULL DEFAULT 'html'
    CHECK (body_format IN ('html', 'text'));
-- 'ask' blocks remote images until asked, except from trusted senders.
ALTER TABLE user_settings ADD COLUMN remote_images TEXT NOT NULL DEFAULT 'ask'
    CHECK (remote_images IN ('ask', 'always'));
-- Quotes nested deeper than this are collapsed; NULL shows every level.
ALTER TABLE user_settings ADD COLUMN quote_levels INTEGER;

-- Senders whose remote images always load: an address, or a domain (which also covers
-- its subdomains). Stored lowercase.
CREATE TABLE trusted_senders (
    user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    pattern TEXT NOT NULL,
    PRIMARY KEY (user_id, pattern)
) STRICT, WITHOUT ROWID;
",
    r"
-- Images sent with a message and shown by its HTML (cid: URLs) are embedded in the body,
-- not listed as files. content_id is the part's Content-ID as mime::content_id gives it.
ALTER TABLE attachments ADD COLUMN content_id TEXT;
ALTER TABLE attachments ADD COLUMN inline INTEGER NOT NULL DEFAULT 0;
-- A downloaded part: its file in the cache (named by the SHA-256 of its content), its
-- decoded size, and when it was last used, so the least recently used go first.
ALTER TABLE attachments ADD COLUMN cache_key TEXT;
ALTER TABLE attachments ADD COLUMN cache_size INTEGER;
ALTER TABLE attachments ADD COLUMN used_at INTEGER;
CREATE INDEX attachments_by_cache_key ON attachments (cache_key) WHERE cache_key IS NOT NULL;
-- Messages stored before Content-IDs were kept, whose HTML may show images sent with them,
-- are read again from the server when opened.
ALTER TABLE messages ADD COLUMN refresh INTEGER NOT NULL DEFAULT 0;
UPDATE messages SET refresh = 1 WHERE html_body IS NOT NULL AND has_attachments = 1;
CREATE TRIGGER messages_fts_update AFTER UPDATE OF subject, from_name, from_addr, to_addrs,
    cc_addrs, text_body ON messages BEGIN
    DELETE FROM messages_fts WHERE rowid = old.id;
    INSERT INTO messages_fts (rowid, subject, sender, recipients, body)
    VALUES (new.id, new.subject, new.from_name || ' ' || new.from_addr,
            new.to_addrs || ' ' || new.cc_addrs, coalesce(new.text_body, ''));
END;
",
    r#"
-- Added to new messages and replies, in Markdown.
ALTER TABLE accounts ADD COLUMN signature TEXT NOT NULL DEFAULT '';
-- A message's Reply-To ("Name <address>, ...") and References ("<id> <id>") headers, for
-- replies. NULL for messages stored before they were kept.
ALTER TABLE messages ADD COLUMN reply_to TEXT;
ALTER TABLE messages ADD COLUMN refs TEXT;
-- When a job may run (Unix seconds); 0 is at once. A send waits out its undo window.
ALTER TABLE jobs ADD COLUMN run_at INTEGER NOT NULL DEFAULT 0;

-- Mail being written. A draft is copied to the account's Drafts folder now and then, and
-- deleted once sent or discarded.
CREATE TABLE drafts (
    id           INTEGER PRIMARY KEY,
    account_id   INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    -- Recipients as typed: "Name <address>, address, ...".
    to_addrs     TEXT NOT NULL DEFAULT '',
    cc_addrs     TEXT NOT NULL DEFAULT '',
    bcc_addrs    TEXT NOT NULL DEFAULT '',
    subject      TEXT NOT NULL DEFAULT '',
    -- Markdown.
    body         TEXT NOT NULL DEFAULT '',
    -- The message this replies to, while it is stored: it is marked answered once sent.
    answering    INTEGER REFERENCES messages (id) ON DELETE SET NULL,
    -- Its In-Reply-To and References headers, kept even if that message goes.
    in_reply_to  TEXT,
    refs         TEXT,
    -- Message-ID (without brackets) of the draft's copy in the Drafts folder, if any.
    saved_id     TEXT,
    -- Counts the changes; saved_version is the one the copy holds (NULL: no copy yet).
    version       INTEGER NOT NULL DEFAULT 0,
    saved_version INTEGER,
    -- Unix times: created, and last copied to the Drafts folder. A draft being written is
    -- copied about once a minute, and when it is closed.
    created_at   INTEGER NOT NULL,
    saved_at     INTEGER,
    -- 'queued': waiting out the undo window; 'sending': being sent.
    state        TEXT NOT NULL DEFAULT 'editing'
                 CHECK (state IN ('editing', 'queued', 'sending')),
    -- Why the last attempt to send failed.
    error        TEXT
) STRICT;
CREATE INDEX drafts_by_account ON drafts (account_id, saved_id);

-- Files attached to a draft: uploaded (in the attachment cache), or forwarded from a stored
-- message (downloaded when sent, if not cached by then).
CREATE TABLE draft_files (
    id         INTEGER PRIMARY KEY,
    draft_id   INTEGER NOT NULL REFERENCES drafts (id) ON DELETE CASCADE,
    filename   TEXT NOT NULL,
    mime_type  TEXT NOT NULL,
    size       INTEGER NOT NULL,
    cache_key  TEXT,
    source_id  INTEGER REFERENCES messages (id) ON DELETE SET NULL,
    section    TEXT
) STRICT;
CREATE INDEX draft_files_by_draft ON draft_files (draft_id);
"#,
    r"
-- What tapping a push opens: 'rsmail' (the web app), 'mail' (Apple Mail, at the message
-- when the push is about one), or 'gmail' (the Gmail app).
ALTER TABLE user_settings ADD COLUMN ntfy_open TEXT NOT NULL DEFAULT 'rsmail'
    CHECK (ntfy_open IN ('rsmail', 'mail', 'gmail'));
",
    r"
-- How tall the message list's rows are: 'compact' (sender, date and subject) or
-- 'comfortable' (also a preview, the start of the message).
ALTER TABLE user_settings ADD COLUMN list_density TEXT NOT NULL DEFAULT 'compact'
    CHECK (list_density IN ('compact', 'comfortable'));
",
    r"
-- A message's whole header block, as the server sent it. Downloaded when the user asks to
-- see it, so NULL until then.
ALTER TABLE messages ADD COLUMN headers BLOB;
",
    r"
-- Search moves to a tantivy index next to the database (search.rs), so SQLite's own
-- full-text index goes.
DROP TRIGGER messages_fts_insert;
DROP TRIGGER messages_fts_update;
DROP TRIGGER messages_fts_delete;
DROP TABLE messages_fts;
-- Messages whose entry in the search index is out of date. Triggers add a row whenever
-- something searchable changes, whatever code made the change; the indexer thread reads
-- the message again and deletes the rows it has handled (up to the highest seq it read,
-- so rows added meanwhile stay). No foreign key: a deleted message must stay queued, so
-- its entry gets removed.
CREATE TABLE search_queue (
    seq        INTEGER PRIMARY KEY,
    message_id INTEGER NOT NULL
) STRICT;
CREATE TRIGGER search_message_insert AFTER INSERT ON messages BEGIN
    INSERT INTO search_queue (message_id) VALUES (new.id);
END;
CREATE TRIGGER search_message_update AFTER UPDATE OF date, subject, from_name, from_addr,
    to_addrs, cc_addrs, text_body ON messages BEGIN
    INSERT INTO search_queue (message_id) VALUES (new.id);
END;
CREATE TRIGGER search_message_delete AFTER DELETE ON messages BEGIN
    INSERT INTO search_queue (message_id) VALUES (old.id);
END;
-- Folder membership is searched too (a search covers some folders), but flags are not:
-- reading or starring mail queues nothing.
CREATE TRIGGER search_folder_insert AFTER INSERT ON folder_messages BEGIN
    INSERT INTO search_queue (message_id) VALUES (new.message_id);
END;
CREATE TRIGGER search_folder_delete AFTER DELETE ON folder_messages BEGIN
    INSERT INTO search_queue (message_id) VALUES (old.message_id);
END;
-- Attachment names are searched.
CREATE TRIGGER search_attachment_insert AFTER INSERT ON attachments BEGIN
    INSERT INTO search_queue (message_id) VALUES (new.message_id);
END;
",
    r"
-- The text inside an attachment (a PDF, a calendar invitation...), read in the background
-- for search; NULL when the attachment had none or could not be read.
ALTER TABLE attachments ADD COLUMN text TEXT;
-- When the attachment was downloaded to read its text: NULL until then. The last day's
-- sizes are the account's daily download allowance spent.
ALTER TABLE attachments ADD COLUMN text_read_at INTEGER;
CREATE INDEX attachments_text_unread ON attachments (message_id) WHERE text_read_at IS NULL;
CREATE INDEX attachments_text_read ON attachments (text_read_at) WHERE text_read_at IS NOT NULL;
CREATE TRIGGER search_attachment_text AFTER UPDATE OF text ON attachments
    WHEN new.text IS NOT NULL BEGIN
    INSERT INTO search_queue (message_id) VALUES (new.message_id);
END;
",
    r"
-- How full the mailbox is, in bytes, as its IMAP server last reported it (QUOTA). Both
-- NULL when the server reports no storage limit, or has not been asked yet.
ALTER TABLE accounts ADD COLUMN quota_used INTEGER;
ALTER TABLE accounts ADD COLUMN quota_limit INTEGER;
",
    r"
-- A message's List-Unsubscribe header (RFC 2369), unfolded: '' when it has none, NULL for a
-- message stored before the header was kept (it is read when the header block is next
-- downloaded, as opening the message does).
ALTER TABLE messages ADD COLUMN list_unsubscribe TEXT;
-- Whether its List-Unsubscribe-Post header offers one-click unsubscribing (RFC 8058).
ALTER TABLE messages ADD COLUMN one_click INTEGER NOT NULL DEFAULT 0;
-- Senders an account asked to stop sending it mail, with when it last asked. `sender` is
-- the From address in lower case.
CREATE TABLE unsubscribes (
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    sender     TEXT NOT NULL,
    asked_at   INTEGER NOT NULL,
    PRIMARY KEY (account_id, sender)
) STRICT;
",
    r#"
-- Rules that file new mail as it arrives in an account's inbox. They are checked in order
-- of position, and the first that matches is used.
CREATE TABLE rules (
    id           INTEGER PRIMARY KEY,
    account_id   INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    position     INTEGER NOT NULL,
    -- JSON, [{"field": "from", "how": "contains", "text": "..."}, ...]: all must match.
    conditions   TEXT NOT NULL,
    -- Where matching mail goes: the folder's name as the server spells it, and as it was
    -- shown. Not a foreign key: deleting the folder pauses the rule instead of deleting or
    -- emptying it, and the rule works again if the folder comes back.
    folder       TEXT NOT NULL,
    folder_label TEXT NOT NULL,
    mark_read    INTEGER NOT NULL,
    notify       INTEGER NOT NULL,
    enabled      INTEGER NOT NULL DEFAULT 1
) STRICT;
CREATE INDEX rules_by_account ON rules (account_id, position);
"#,
    r"
-- An account's notification settings: where its new mail is pushed with ntfy. They were the
-- user's before, for all accounts at once: every account starts with a copy. An account
-- without a row has pushes off.
CREATE TABLE notifications (
    account_id     INTEGER PRIMARY KEY REFERENCES accounts (id) ON DELETE CASCADE,
    push           INTEGER NOT NULL,
    -- Both may be empty while pushes are off.
    ntfy_url       TEXT NOT NULL,
    ntfy_topic     TEXT NOT NULL,
    -- Access token, encrypted like account passwords, for its owner (not for the account).
    ntfy_token_enc BLOB,
    -- 'full' shows sender and subject in the push; 'count' only how many arrived.
    ntfy_detail    TEXT NOT NULL CHECK (ntfy_detail IN ('full', 'count')),
    -- What tapping a push opens: rsmail, Apple Mail or the Gmail app.
    ntfy_open      TEXT NOT NULL CHECK (ntfy_open IN ('rsmail', 'mail', 'gmail'))
) STRICT;
INSERT INTO notifications (account_id, push, ntfy_url, ntfy_topic, ntfy_token_enc, ntfy_detail,
    ntfy_open)
    SELECT a.id, s.ntfy_url IS NOT NULL AND s.ntfy_topic IS NOT NULL, coalesce(s.ntfy_url, ''),
        coalesce(s.ntfy_topic, ''), s.ntfy_token_enc, s.ntfy_detail, s.ntfy_open
    FROM accounts a JOIN user_settings s ON s.user_id = a.user_id;
-- Dropped rather than left behind: forgetting an account's token must not leave a copy here.
ALTER TABLE user_settings DROP COLUMN ntfy_url;
ALTER TABLE user_settings DROP COLUMN ntfy_topic;
ALTER TABLE user_settings DROP COLUMN ntfy_token_enc;
ALTER TABLE user_settings DROP COLUMN ntfy_detail;
ALTER TABLE user_settings DROP COLUMN ntfy_open;
",
    r"
-- The highest id a folder ever had. SQLite would give the newest folder's id, once it is
-- deleted, to the next one, and a tab or a queued job that still means the old folder would
-- then act on the new one.
CREATE TABLE folder_ids (last INTEGER NOT NULL) STRICT;
INSERT INTO folder_ids (last) SELECT coalesce(max(id), 0) FROM folders;
CREATE TRIGGER folder_id_given AFTER INSERT ON folders BEGIN
    UPDATE folder_ids SET last = new.id WHERE last < new.id;
END;
-- The folder it is in, as shown to the user, where the sidebar does not show it there: one
-- the server does not list, or the inbox. Filled in by the next sync.
ALTER TABLE folders ADD COLUMN within TEXT;
",
    r"
-- Whether a push is removed from the phone once its messages are read.
ALTER TABLE notifications ADD COLUMN ntfy_clear INTEGER NOT NULL DEFAULT 1;
-- The pushes about new mail that may still show on a phone.
CREATE TABLE pushes (
    -- What ntfy calls it (its sequence ID): random, since others may use the topic too.
    id         TEXT PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    -- Where it went.
    ntfy_url   TEXT NOT NULL,
    ntfy_topic TEXT NOT NULL,
    -- Unix seconds.
    made_at    INTEGER NOT NULL
) STRICT;
CREATE INDEX pushes_by_account ON pushes (account_id);
-- The messages each push is about.
CREATE TABLE push_messages (
    push_id    TEXT NOT NULL REFERENCES pushes (id) ON DELETE CASCADE,
    -- NULL once that row is gone. `header`, its Message-ID, then finds the message again if
    -- it was downloaded anew, after a move or because the server renumbered the folder.
    message_id INTEGER REFERENCES messages (id) ON DELETE SET NULL,
    header     TEXT,
    -- Where it is news as long as it is unread: the inbox, or where a rule filed it. NULL
    -- while it is on its way there.
    folder_id  INTEGER REFERENCES folders (id) ON DELETE SET NULL,
    UNIQUE (push_id, message_id)
) STRICT;
CREATE INDEX push_messages_by_message ON push_messages (message_id);
",
    r"
-- The color the user gave the folder (mailbox::FolderColor). The mail server does not know it.
ALTER TABLE folders ADD COLUMN color TEXT NOT NULL DEFAULT 'none';
",
];

/// Defines an `i64` row-id newtype. Separate types stop a `UserId` from being passed where an
/// `AccountId` is expected, which a bare `i64` would allow.
macro_rules! row_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        // Serialized as the bare number, not as a one-field struct.
        #[serde(transparent)]
        pub struct $name(i64);

        // Lets the router parse the id straight out of a URL path segment.
        impl FromStr for $name {
            type Err = ParseIntError;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                text.parse().map(Self)
            }
        }

        impl From<$name> for i64 {
            fn from(id: $name) -> i64 {
                id.0
            }
        }

        // Tests make ids out of thin air; production code only gets them from the database.
        #[cfg(test)]
        impl From<i64> for $name {
            fn from(id: i64) -> Self {
                Self(id)
            }
        }

        // ToSql / FromSql let the id be bound as a query parameter and read from a column.
        impl ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                Ok(ToSqlOutput::from(self.0))
            }
        }

        impl FromSql for $name {
            fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                i64::column_result(value).map(Self)
            }
        }
    };
}

row_id!(
    /// Row id of an rsmail user. There is one user per Authelia user name.
    UserId
);
row_id!(
    /// Row id of a mail account.
    AccountId
);
row_id!(
    /// Row id of a folder.
    FolderId
);
row_id!(
    /// Row id of a stored message (shared by every folder that holds it).
    MessageId
);
row_id!(
    /// Row id of a draft.
    DraftId
);
row_id!(
    /// Row id of a file attached to a draft.
    FileId
);
row_id!(
    /// Row id of a mail rule.
    RuleId
);

/// Per-connection settings. Every pooled connection runs this when it is opened.
fn configure(conn: &mut Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA synchronous = NORMAL;",
    )
}

/// Applies every migration that has not run yet, each in its own transaction.
///
/// # Errors
///
/// Returns the SQLite error of the first migration that fails; earlier ones stay applied.
pub fn migrate(conn: &mut Connection) -> rusqlite::Result<()> {
    migrate_with(conn, MIGRATIONS)
}

/// Applies those of `migrations` that have not run yet. Tests pass the first few to get a
/// database as an older version left it.
fn migrate_with(conn: &mut Connection, migrations: &[&str]) -> rusqlite::Result<()> {
    let applied: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    // Migration N (counting from 1) brings the schema to version N.
    for (version, sql) in (1u32..)
        .zip(migrations)
        .filter(|(version, _)| *version > applied)
    {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", version)?;
        tx.commit()?;
    }
    Ok(())
}

/// Opens (creating if needed) the database at `path`, switches it to WAL mode and migrates it.
///
/// # Arguments
///
/// * `path` - Location of the SQLite file. Missing parent directories are created.
///
/// # Returns
///
/// A connection pool ready for use by request threads and workers.
///
/// # Errors
///
/// Fails if the directory or file cannot be created or a migration fails.
pub fn open<P>(path: P) -> anyhow::Result<Pool>
where
    P: AsRef<Path>,
{
    let path = path.as_ref();
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let manager = SqliteConnectionManager::file(path).with_init(configure);
    let pool =
        r2d2::Pool::new(manager).with_context(|| format!("opening database {}", path.display()))?;
    let mut conn = pool.get()?;
    // WAL lets request threads read while a worker writes. The mode is stored in the file,
    // so setting it once here covers every connection.
    let mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    anyhow::ensure!(
        mode.eq_ignore_ascii_case("wal"),
        "SQLite refused WAL mode ({mode})"
    );
    migrate(&mut conn).context("migrating database")?;
    Ok(pool)
}

/// A migrated in-memory pool for tests. It has one connection, so tests never hit SQLite's
/// shared-cache table locks.
#[cfg(test)]
pub fn test_pool() -> Pool {
    let manager = SqliteConnectionManager::memory().with_init(configure);
    let pool = r2d2::Pool::builder()
        .max_size(1)
        .build(manager)
        .expect("in-memory pool opens");
    migrate(&mut pool.get().expect("pool has a connection")).expect("migrations apply");
    pool
}

/// A migrated in-memory connection for tests.
#[cfg(test)]
pub fn test_connection() -> Connection {
    let mut conn = Connection::open_in_memory().expect("in-memory database opens");
    configure(&mut conn).expect("pragmas apply");
    migrate(&mut conn).expect("migrations apply");
    conn
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_records_version_and_is_idempotent() {
        let mut conn = test_connection();

        migrate(&mut conn).expect("second run is a no-op");

        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("version readable");
        assert_eq!(usize::try_from(version).ok(), Some(MIGRATIONS.len()));
    }

    #[test]
    fn every_account_keeps_the_notification_settings_its_owner_had() {
        let mut conn = Connection::open_in_memory().expect("in-memory database opens");
        configure(&mut conn).expect("pragmas apply");
        migrate_with(&mut conn, &MIGRATIONS[..14]).expect("schema 14");
        conn.execute_batch(
            "INSERT INTO users (id, username) VALUES (1, 'joe'), (2, 'ann'), (3, 'cy');
             INSERT INTO user_settings (user_id, ntfy_url, ntfy_topic, ntfy_token_enc,
                 ntfy_detail, ntfy_open, layout)
                 VALUES (1, 'https://ntfy.example.com', 'joe', X'01', 'count', 'mail', 'below');
             INSERT INTO user_settings (user_id, ntfy_detail) VALUES (2, 'count');
             INSERT INTO accounts (id, user_id, label, email, login, password_enc, imap_host,
                 imap_port, smtp_host, smtp_port)
                 SELECT value, CASE value WHEN 12 THEN 2 WHEN 13 THEN 3 ELSE 1 END,
                     'x', 'x@example.com', 'x', X'', 'h', 1, 'h', 1
                 FROM json_each('[10, 11, 12, 13]');",
        )
        .expect("rows of an older version");

        migrate(&mut conn).expect("migrates");

        let copied: Vec<String> = conn
            .prepare(
                "SELECT concat_ws(' ', account_id, push, ntfy_url, ntfy_topic,
                     hex(ntfy_token_enc), ntfy_detail, ntfy_open, ntfy_clear)
                 FROM notifications ORDER BY account_id",
            )
            .expect("query prepares")
            .query_map([], |row| row.get(0))
            .expect("query runs")
            .collect::<Result<_, _>>()
            .expect("rows read");
        let layout: String = conn
            .query_row(
                "SELECT layout FROM user_settings WHERE user_id = 1",
                [],
                |row| row.get(0),
            )
            .expect("the other settings stay");
        assert_eq!(
            copied,
            [
                "10 1 https://ntfy.example.com joe 01 count mail 1",
                "11 1 https://ntfy.example.com joe 01 count mail 1",
                "12 0    count rsmail 1",
            ]
        );
        assert_eq!(layout, "below");
    }

    #[test]
    fn folder_ids_go_on_from_the_highest_an_older_version_gave() {
        let mut conn = Connection::open_in_memory().expect("in-memory database opens");
        configure(&mut conn).expect("pragmas apply");
        migrate_with(&mut conn, &MIGRATIONS[..15]).expect("schema 15");
        let folder = "INSERT INTO folders (id, account_id, name, display_name, depth, position)";
        conn.execute_batch(&format!(
            "INSERT INTO users (id, username) VALUES (1, 'joe');
             INSERT INTO accounts (id, user_id, label, email, login, password_enc, imap_host,
                 imap_port, smtp_host, smtp_port)
                 VALUES (1, 1, 'x', 'x@example.com', 'x', X'', 'h', 1, 'h', 1);
             {folder} VALUES (41, 1, 'a', 'a', 0, 0);"
        ))
        .expect("rows of an older version");
        let last = |conn: &Connection| -> i64 {
            conn.query_row("SELECT last FROM folder_ids", [], |row| row.get(0))
                .expect("one row")
        };

        migrate(&mut conn).expect("migrates");
        let before = last(&conn);
        conn.execute_batch(&format!(
            "{folder} VALUES (42, 1, 'b', 'b', 0, 0); DELETE FROM folders;"
        ))
        .expect("added and deleted");

        assert_eq!((before, last(&conn)), (41, 42));
    }

    #[test]
    fn foreign_keys_are_enforced() {
        let conn = test_connection();

        let result = conn.execute(
            "INSERT INTO jobs (account_id, payload) VALUES (999, '{}')",
            [],
        );

        assert!(result.is_err());
    }

    #[test]
    fn row_ids_parse_and_round_trip_through_sqlite() {
        let conn = test_connection();
        let id: AccountId = "42".parse().expect("numeric id parses");

        let back: AccountId = conn
            .query_row("SELECT ?1", [id], |row| row.get(0))
            .expect("round trip");

        assert_eq!(back, id);
        assert_eq!(i64::from(back), 42);
        assert!("abc".parse::<AccountId>().is_err());
    }

    #[test]
    fn open_creates_parent_directory_and_enables_wal() {
        let dir = std::env::temp_dir().join(format!("rsmail-db-test-{}", std::process::id()));
        let path = dir.join("nested").join("test.db");

        let pool = open(&path).expect("database opens");
        let mode: String = pool
            .get()
            .expect("connection")
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .expect("mode readable");

        assert_eq!(mode, "wal");
        drop(pool);
        fs::remove_dir_all(&dir).expect("cleanup");
    }
}
