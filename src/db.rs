//! SQLite connection pool, schema migrations and typed row ids.

use std::fs;
use std::num::ParseIntError;
use std::path::Path;
use std::str::FromStr;

use anyhow::Context;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::Connection;
use rusqlite::types::{FromSql, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use serde::Serialize;

/// Pool of SQLite connections shared by request threads and workers.
pub type Pool = r2d2::Pool<SqliteConnectionManager>;

/// Schema migrations, applied in order. `PRAGMA user_version` stores how many have run, so a
/// released migration must never be edited: append a new one instead.
const MIGRATIONS: &[&str] = &[r#"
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
"#];

/// Defines an `i64` row-id newtype. Separate types stop a `UserId` from being passed where an
/// `AccountId` is expected, which a bare `i64` would allow.
macro_rules! row_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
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
    let applied: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    // Migration N (counting from 1) brings the schema to version N.
    for (version, sql) in (1u32..)
        .zip(MIGRATIONS)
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
