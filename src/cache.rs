//! Downloaded message parts (attachments the user opened, and images the HTML shows),
//! kept as files next to the database.
//!
//! A file is named by the SHA-256 of its content, so a part sent with several messages is
//! stored once and a name always means the same bytes. The `attachments` rows record which
//! part is in which file and when it was last used. When the files outgrow the size limit,
//! the least recently used are forgotten, and files no row refers to are deleted.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::db::{AccountId, MessageId, UserId};

/// A file nothing refers to is kept this long after it was written or reused, because a
/// worker may have stored it and not yet recorded it.
const SWEEP_GRACE: Duration = Duration::from_mins(10);
/// Ending of a file still being written.
const PARTIAL: &str = ".partial";

/// Numbers files being written, so two workers storing the same content do not share one.
static NEXT_PARTIAL: AtomicU64 = AtomicU64::new(0);

/// Whether `key` is a file name the cache gives out: 64 lower-case hex digits. Anything
/// else (such as `../x`) is refused before it reaches the file system.
fn valid_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The directory of downloaded parts and its size limit.
#[derive(Debug)]
pub struct PartCache {
    dir: PathBuf,
    limit: u64,
    /// Tests only: the temporary directory, deleted with the cache.
    #[cfg(test)]
    _temporary: Option<tempfile::TempDir>,
}

impl PartCache {
    /// Opens the cache in `dir`, creating the directory if needed.
    ///
    /// # Arguments
    ///
    /// * `dir` - Where the files go
    /// * `limit` - Most bytes to keep; the least recently used parts go first
    ///
    /// # Errors
    ///
    /// Returns the error if the directory cannot be created.
    pub fn new(dir: PathBuf, limit: u64) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            limit,
            #[cfg(test)]
            _temporary: None,
        })
    }

    /// A cache in a new temporary directory, deleted when the cache is dropped.
    #[cfg(test)]
    pub fn temporary(limit: u64) -> Self {
        let temporary = tempfile::tempdir().expect("temporary directory");
        Self {
            dir: temporary.path().to_path_buf(),
            limit,
            _temporary: Some(temporary),
        }
    }

    /// Most bytes the cache keeps.
    pub fn limit(&self) -> u64 {
        self.limit
    }

    fn path(&self, key: &str) -> Option<PathBuf> {
        valid_key(key).then(|| self.dir.join(key))
    }

    /// Stores `content`, unless a file with the same content is already there.
    ///
    /// # Returns
    ///
    /// The key to read it back with.
    ///
    /// # Errors
    ///
    /// Returns the file system error.
    pub fn put(&self, content: &[u8]) -> io::Result<String> {
        let mut key = String::with_capacity(64);
        for byte in Sha256::digest(content) {
            // Writing to a `String` cannot fail.
            let _ = write!(key, "{byte:02x}");
        }
        let path = self.dir.join(&key);
        if path.exists() {
            // Reused: a sweep must not take it before the caller records it.
            File::options()
                .append(true)
                .open(&path)?
                .set_modified(SystemTime::now())?;
            return Ok(key);
        }
        // Written under another name, then renamed: a reader never sees half a file.
        let number = NEXT_PARTIAL.fetch_add(1, Ordering::Relaxed);
        let partial = self.dir.join(format!("{key}.{number}{PARTIAL}"));
        let mut file = File::create(&partial)?;
        file.write_all(content)?;
        file.sync_all()?;
        fs::rename(&partial, &path)?;
        Ok(key)
    }

    /// Whether the file for `key` is there.
    pub fn has(&self, key: &str) -> bool {
        self.path(key).is_some_and(|path| path.is_file())
    }

    /// Opens the file for `key`.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` for a missing file or a malformed key.
    pub fn open(&self, key: &str) -> io::Result<File> {
        let path = self.path(key).ok_or(io::ErrorKind::NotFound)?;
        File::open(path)
    }

    /// Reads the file for `key`.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` for a missing file or a malformed key.
    pub fn read(&self, key: &str) -> io::Result<Vec<u8>> {
        let path = self.path(key).ok_or(io::ErrorKind::NotFound)?;
        fs::read(path)
    }

    /// Deletes the files no attachment or draft file refers to: those of deleted messages,
    /// of parts forgotten to stay under the limit, of discarded drafts, and writes cut short.
    ///
    /// # Returns
    ///
    /// How many files were deleted.
    ///
    /// # Errors
    ///
    /// Returns the database or file system error.
    pub fn sweep(&self, conn: &Connection) -> anyhow::Result<usize> {
        // Files of stored messages, and files attached to drafts (uploads).
        let kept: HashSet<String> = conn
            .prepare_cached(
                "SELECT cache_key FROM attachments WHERE cache_key IS NOT NULL \
                 UNION SELECT cache_key FROM draft_files WHERE cache_key IS NOT NULL",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let now = SystemTime::now();
        let mut deleted: usize = 0;
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let ours = valid_key(&name) || name.ends_with(PARTIAL);
            if !ours || kept.contains(name.as_ref()) {
                continue;
            }
            let age = entry
                .metadata()?
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .unwrap_or_default();
            if age >= SWEEP_GRACE {
                fs::remove_file(entry.path())?;
                deleted = deleted.saturating_add(1);
            }
        }
        Ok(deleted)
    }
}

/// A part of one of the user's messages, as the download endpoint needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPart {
    /// The message's account, whose worker downloads it.
    pub account: AccountId,
    /// The decoded file name.
    pub filename: Option<String>,
    /// Lower-case MIME type.
    pub mime_type: String,
    /// The cache file, once downloaded.
    pub key: Option<String>,
}

/// Looks up a part of one of `user`'s messages.
///
/// # Returns
///
/// `None` if the user has no such message, or it has no such part.
///
/// # Errors
///
/// Returns the database error.
pub fn part(
    conn: &Connection,
    user: UserId,
    message: MessageId,
    section: &str,
) -> rusqlite::Result<Option<StoredPart>> {
    conn.prepare_cached(
        "SELECT m.account_id, p.filename, p.mime_type, p.cache_key FROM attachments p \
         JOIN messages m ON m.id = p.message_id JOIN accounts a ON a.id = m.account_id \
         WHERE p.message_id = ?1 AND p.section = ?2 AND a.user_id = ?3",
    )?
    .query_row(params![message, section, user], |row| {
        Ok(StoredPart {
            account: row.get(0)?,
            filename: row.get(1)?,
            mime_type: row.get(2)?,
            key: row.get(3)?,
        })
    })
    .optional()
}

/// The cache file a part was downloaded into, if it was.
///
/// # Errors
///
/// Returns the database error.
pub fn stored_key(
    conn: &Connection,
    message: MessageId,
    section: &str,
) -> rusqlite::Result<Option<String>> {
    Ok(conn
        .prepare_cached("SELECT cache_key FROM attachments WHERE message_id = ?1 AND section = ?2")?
        .query_row(params![message, section], |row| row.get(0))
        .optional()?
        .flatten())
}

/// An image a message's HTML shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineImage {
    /// Its Content-ID, as [`crate::mime::content_id`] gives it.
    pub content_id: String,
    /// Its IMAP section.
    pub section: String,
    /// Lower-case MIME type.
    pub mime_type: String,
    /// The cache file, once downloaded.
    pub key: Option<String>,
}

/// The images a message's HTML shows, in section order.
///
/// # Errors
///
/// Returns the database error.
pub fn inline_images(conn: &Connection, message: MessageId) -> rusqlite::Result<Vec<InlineImage>> {
    conn.prepare_cached(
        "SELECT content_id, section, mime_type, cache_key FROM attachments \
         WHERE message_id = ?1 AND inline AND content_id IS NOT NULL ORDER BY section",
    )?
    .query_map([message], |row| {
        Ok(InlineImage {
            content_id: row.get(0)?,
            section: row.get(1)?,
            mime_type: row.get(2)?,
            key: row.get(3)?,
        })
    })?
    .collect()
}

/// Records that a part was downloaded into the file `key`.
///
/// # Arguments
///
/// * `conn` - Database connection
/// * `message` - The message
/// * `section` - The part's IMAP section
/// * `key` - Its cache file
/// * `size` - Its decoded size in bytes
/// * `now` - Unix time, for least-recently-used eviction
///
/// # Errors
///
/// Returns the database error.
pub fn record(
    conn: &Connection,
    message: MessageId,
    section: &str,
    key: &str,
    size: u64,
    now: i64,
) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "UPDATE attachments SET cache_key = ?3, cache_size = ?4, used_at = ?5 \
         WHERE message_id = ?1 AND section = ?2",
    )?
    .execute(params![
        message,
        section,
        key,
        i64::try_from(size).unwrap_or(i64::MAX),
        now
    ])?;
    Ok(())
}

/// Notes that the file `key` was just used, so it is evicted last.
///
/// # Errors
///
/// Returns the database error.
pub fn touch(conn: &Connection, key: &str, now: i64) -> rusqlite::Result<()> {
    conn.prepare_cached("UPDATE attachments SET used_at = ?2 WHERE cache_key = ?1")?
        .execute(params![key, now])?;
    Ok(())
}

/// Forgets the file `key` (it went missing), so its parts are downloaded again.
///
/// # Errors
///
/// Returns the database error.
pub fn forget(conn: &Connection, key: &str) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "UPDATE attachments SET cache_key = NULL, cache_size = NULL, used_at = NULL \
         WHERE cache_key = ?1",
    )?
    .execute([key])?;
    Ok(())
}

/// Forgets the least recently used files until the rest fit in `limit` bytes. The files
/// themselves go at the next [`PartCache::sweep`].
///
/// # Returns
///
/// How many files were forgotten.
///
/// # Errors
///
/// Returns the database error.
pub fn evict(conn: &Connection, limit: u64) -> rusqlite::Result<usize> {
    // One row per file, most recently used first: a file shared by several parts counts
    // once, as recently as its latest use.
    let files: Vec<(String, i64)> = conn
        .prepare_cached(
            "SELECT cache_key, max(cache_size) FROM attachments WHERE cache_key IS NOT NULL \
             GROUP BY cache_key ORDER BY max(used_at) DESC, cache_key",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut total: u64 = 0;
    let mut forgotten: usize = 0;
    for (key, size) in files {
        total = total.saturating_add(u64::try_from(size).unwrap_or(0));
        if total > limit {
            forget(conn, &key)?;
            forgotten = forgotten.saturating_add(1);
        }
    }
    Ok(forgotten)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_pool;

    fn message_with_parts(conn: &Connection, parts: &[(&str, Option<&str>, bool)]) -> MessageId {
        conn.execute(
            "INSERT OR IGNORE INTO users (id, username) VALUES (1, 'joe')",
            [],
        )
        .expect("user");
        conn.execute(
            "INSERT OR IGNORE INTO accounts (id, user_id, label, email, display_name, login, \
             password_enc, imap_host, imap_port, smtp_host, smtp_port) \
             VALUES (1, 1, 'Mail', 'joe@x', 'Joe', 'joe@x', X'', 'imap.x', 993, 'smtp.x', 465)",
            [],
        )
        .expect("account");
        let message: MessageId = conn
            .query_row(
                "INSERT INTO messages (account_id, date, subject, from_name, from_addr, to_addrs, \
                 cc_addrs, snippet, has_attachments, size) \
                 VALUES (1, 0, 's', '', '', '', '', '', 1, 0) RETURNING id",
                [],
                |row| row.get(0),
            )
            .expect("message");
        for (section, content_id, inline) in parts {
            conn.execute(
                "INSERT INTO attachments (message_id, section, mime_type, size, content_id, inline) \
                 VALUES (?1, ?2, 'image/png', 10, ?3, ?4)",
                params![message, section, content_id, inline],
            )
            .expect("part");
        }
        message
    }

    #[test]
    fn content_is_stored_once_under_its_hash() {
        let dir = tempfile::tempdir().expect("temp dir");
        let cache = PartCache::new(dir.path().join("parts"), 1000).expect("cache");

        let key = cache.put(b"hello").expect("stored");
        let again = cache.put(b"hello").expect("stored again");

        assert_eq!(
            key,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(again, key);
        assert_eq!(cache.read(&key).expect("readable"), b"hello");
        assert!(cache.has(&key));
        assert!(!cache.has("../rsmail.db"));
        assert_eq!(
            cache.open("../rsmail.db").expect_err("refused").kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            fs::read_dir(dir.path().join("parts"))
                .expect("listed")
                .count(),
            1
        );
    }

    #[test]
    fn eviction_forgets_the_least_recently_used_and_sweep_deletes_their_files() {
        let pool = test_pool();
        let conn = pool.get().expect("connection");
        let dir = tempfile::tempdir().expect("temp dir");
        let cache = PartCache::new(dir.path().to_path_buf(), 10).expect("cache");
        let message = message_with_parts(
            &conn,
            &[("1", None, false), ("2", None, false), ("3", None, false)],
        );
        let old = cache.put(b"old--").expect("stored");
        let mid = cache.put(b"mid--").expect("stored");
        let new = cache.put(b"new--").expect("stored");
        record(&conn, message, "1", &old, 5, 100).expect("recorded");
        record(&conn, message, "2", &mid, 5, 200).expect("recorded");
        record(&conn, message, "3", &new, 5, 300).expect("recorded");

        assert_eq!(evict(&conn, 10).expect("evicted"), 1);

        let keys: Vec<Option<String>> = conn
            .prepare("SELECT cache_key FROM attachments ORDER BY section")
            .expect("query")
            .query_map([], |row| row.get(0))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("keys");
        assert_eq!(keys, [None, Some(mid.clone()), Some(new.clone())]);
        // Fresh files are spared; old ones that nothing refers to go.
        assert_eq!(cache.sweep(&conn).expect("swept"), 0);
        let long_ago = SystemTime::now() - SWEEP_GRACE * 2;
        for key in [&old, &mid] {
            File::options()
                .append(true)
                .open(dir.path().join(key))
                .expect("open")
                .set_modified(long_ago)
                .expect("dated");
        }
        assert_eq!(cache.sweep(&conn).expect("swept"), 1);
        assert!(!cache.has(&old) && cache.has(&mid) && cache.has(&new));
    }

    #[test]
    fn inline_images_are_listed_by_content_id() {
        let pool = test_pool();
        let conn = pool.get().expect("connection");
        let message = message_with_parts(
            &conn,
            &[
                ("2", Some("logo@x"), true),
                ("3", Some("photo@x"), false),
                ("4", None, false),
            ],
        );

        let images = inline_images(&conn, message).expect("listed");

        assert_eq!(images.len(), 1);
        assert_eq!(images[0].content_id, "logo@x");
        assert_eq!(images[0].section, "2");
        assert_eq!(images[0].key, None);
    }
}
