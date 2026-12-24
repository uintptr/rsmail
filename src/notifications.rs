//! An account's notification settings: whether its new mail is pushed to the owner's phone
//! with ntfy, where, and what a push shows. `notify` sends the pushes.
//!
//! Browser notifications are not here: they depend on the browser's own permission, so each
//! browser remembers which accounts it shows them for (`app.js`).

use rusqlite::{Connection, OptionalExtension, params};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::crypto::{CryptoError, SecretCipher};
use crate::db::{AccountId, UserId};
use crate::settings::choice;

/// Longest accepted ntfy server URL.
const MAX_URL_LEN: usize = 512;
/// Longest accepted ntfy topic (ntfy's own limit).
const MAX_TOPIC_LEN: usize = 64;

/// A problem with an account's notification settings.
#[derive(Debug, Error)]
pub enum NotificationError {
    /// The form is invalid; the message is shown to the user.
    #[error("{0}")]
    Invalid(&'static str),
    /// A database error.
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    /// The stored token could not be encrypted or decrypted.
    #[error(transparent)]
    Crypto(#[from] CryptoError),
}

choice! {
    /// How much a push tells about new mail. Pushes travel through the ntfy server, so a
    /// user may prefer that it never sees senders or subjects.
    Detail {
        /// Sender and subject.
        Full = "full",
        /// Only how many messages arrived.
        Count = "count",
    }
}

choice! {
    /// What tapping a push opens. The mail apps open through their link schemes, so they
    /// work where they are installed: Apple Mail on iPhone, iPad and Mac, Gmail on phones.
    TapOpens {
        /// rsmail, at its public URL.
        Rsmail = "rsmail",
        /// Apple Mail: at the message when the push is about one (if its account is set up
        /// there too), else the app.
        Mail = "mail",
        /// The Gmail app.
        Gmail = "gmail",
    }
}

/// An account's notification settings as the browser sees them. The ntfy token itself is
/// never sent back. The default is that of an account that never had any: no pushes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct NotificationsView {
    /// Whether new mail is pushed. The rest is kept while it is off.
    pub push: bool,
    /// ntfy server, e.g. `https://ntfy.sh`; may be empty while pushes are off.
    pub ntfy_url: String,
    /// ntfy topic; may be empty while pushes are off.
    pub ntfy_topic: String,
    /// Whether an access token is stored.
    pub ntfy_has_token: bool,
    /// What a push shows.
    pub ntfy_detail: Detail,
    /// What tapping a push opens.
    pub ntfy_open: TapOpens,
}

/// The notifications form as submitted by the browser. A missing field takes its default.
#[derive(Debug, Deserialize)]
pub struct NotificationsInput {
    #[serde(default)]
    push: bool,
    #[serde(default)]
    ntfy_url: String,
    #[serde(default)]
    ntfy_topic: String,
    /// Absent keeps the stored token; empty removes it.
    #[serde(default)]
    ntfy_token: Option<SecretString>,
    #[serde(default)]
    ntfy_detail: Detail,
    #[serde(default)]
    ntfy_open: TapOpens,
}

/// Where and how to push one account's new mail.
#[derive(Debug)]
pub struct NtfyTarget {
    /// Server URL without a trailing slash.
    pub url: String,
    /// Topic.
    pub topic: String,
    /// Access token, sent as a bearer token.
    pub token: Option<SecretString>,
    /// What a push shows.
    pub detail: Detail,
    /// What tapping a push opens.
    pub open: TapOpens,
}

/// Encryption context of an ntfy token: a fixed label plus the owner's id. The owner's and
/// not the account's, so that a new account can start with a copy of another's token.
fn token_context(user: UserId) -> [u8; 18] {
    let mut context = [0; 18];
    let (label, number) = context.split_at_mut(10);
    label.copy_from_slice(b"ntfy-token");
    number.copy_from_slice(&i64::from(user).to_le_bytes());
    context
}

/// A topic is a path segment of the ntfy URL, so only ntfy's own characters are allowed.
fn valid_topic(topic: &str) -> bool {
    (1..=MAX_TOPIC_LEN).contains(&topic.len())
        && topic
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn valid_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    url.len() <= MAX_URL_LEN
        && rest.is_some_and(|rest| {
            !rest.is_empty() && !rest.starts_with('/') && !rest.contains(char::is_whitespace)
        })
}

/// Reads an account's notification settings; no pushes if none are stored.
///
/// # Errors
///
/// Returns the database error.
pub fn get(conn: &Connection, account: AccountId) -> rusqlite::Result<NotificationsView> {
    let stored = conn
        .prepare_cached(
            "SELECT push, ntfy_url, ntfy_topic, ntfy_token_enc IS NOT NULL, ntfy_detail, \
             ntfy_open FROM notifications WHERE account_id = ?1",
        )?
        .query_row([account], |row| {
            Ok(NotificationsView {
                push: row.get(0)?,
                ntfy_url: row.get(1)?,
                ntfy_topic: row.get(2)?,
                ntfy_has_token: row.get(3)?,
                ntfy_detail: Detail::parse(&row.get::<_, String>(4)?),
                ntfy_open: TapOpens::parse(&row.get::<_, String>(5)?),
            })
        })
        .optional()?;
    Ok(stored.unwrap_or_default())
}

/// Validates and stores an account's notification settings. Run it inside a transaction: a
/// new token is written after the rest.
///
/// # Arguments
///
/// * `conn` - Transaction to write with
/// * `cipher` - Encrypts a new token
/// * `user` - The account's owner; the caller has checked that it is theirs
/// * `account` - The account
/// * `input` - The submitted form
///
/// # Returns
///
/// The settings as now stored.
///
/// # Errors
///
/// Returns `NotificationError::Invalid` for a bad server or topic, or a missing one while
/// pushes are on, and database or encryption failures.
pub fn save(
    conn: &Connection,
    cipher: &SecretCipher,
    user: UserId,
    account: AccountId,
    input: &NotificationsInput,
) -> Result<NotificationsView, NotificationError> {
    let url = input.ntfy_url.trim().trim_end_matches('/');
    let topic = input.ntfy_topic.trim();
    // While pushes are off both may be missing, but what is there must be usable.
    if (input.push || !url.is_empty()) && !valid_url(url) {
        return Err(NotificationError::Invalid(
            "The ntfy server must be an http:// or https:// address.",
        ));
    }
    if (input.push || !topic.is_empty()) && !valid_topic(topic) {
        return Err(NotificationError::Invalid(
            "The topic may only use letters, digits, - and _ (at most 64).",
        ));
    }
    conn.prepare_cached(
        "INSERT INTO notifications (account_id, push, ntfy_url, ntfy_topic, ntfy_detail, \
         ntfy_open) VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT (account_id) DO UPDATE SET push = excluded.push, \
         ntfy_url = excluded.ntfy_url, ntfy_topic = excluded.ntfy_topic, \
         ntfy_detail = excluded.ntfy_detail, ntfy_open = excluded.ntfy_open",
    )?
    .execute(params![
        account,
        input.push,
        url,
        topic,
        input.ntfy_detail.as_str(),
        input.ntfy_open.as_str(),
    ])?;
    if let Some(token) = &input.ntfy_token {
        let token = token.expose_secret().trim();
        let sealed = if token.is_empty() {
            None
        } else {
            Some(cipher.encrypt(token.as_bytes(), &token_context(user))?)
        };
        conn.prepare_cached("UPDATE notifications SET ntfy_token_enc = ?2 WHERE account_id = ?1")?
            .execute(params![account, sealed])?;
    }
    Ok(get(conn, account)?)
}

/// Gives a new account the notification settings of the user's newest other account, token
/// included, so that they are typed only once, and a user who keeps senders and subjects
/// from the ntfy server does not have to think of it again. A first account gets none.
///
/// # Errors
///
/// Returns the database error.
pub fn inherit(conn: &Connection, user: UserId, account: AccountId) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT INTO notifications (account_id, push, ntfy_url, ntfy_topic, ntfy_token_enc, \
         ntfy_detail, ntfy_open) \
         SELECT ?2, n.push, n.ntfy_url, n.ntfy_topic, n.ntfy_token_enc, n.ntfy_detail, \
         n.ntfy_open FROM notifications n JOIN accounts a ON a.id = n.account_id \
         WHERE a.user_id = ?1 AND a.id != ?2 ORDER BY a.id DESC LIMIT 1",
    )?
    .execute(params![user, account])?;
    Ok(())
}

/// Where to push an account's new mail.
///
/// # Returns
///
/// `None` when its pushes are off, or it was deleted.
///
/// # Errors
///
/// Returns database errors, and `NotificationError::Crypto` if the token no longer decrypts.
pub fn target(
    conn: &Connection,
    cipher: &SecretCipher,
    account: AccountId,
) -> Result<Option<NtfyTarget>, NotificationError> {
    let stored = conn
        .prepare_cached(
            "SELECT a.user_id, n.ntfy_token_enc, n.ntfy_url, n.ntfy_topic, n.ntfy_detail, \
             n.ntfy_open FROM notifications n JOIN accounts a ON a.id = n.account_id \
             WHERE n.account_id = ?1 AND n.push",
        )?
        .query_row([account], |row| {
            let user: UserId = row.get(0)?;
            let sealed: Option<Vec<u8>> = row.get(1)?;
            let target = NtfyTarget {
                url: row.get(2)?,
                topic: row.get(3)?,
                token: None,
                detail: Detail::parse(&row.get::<_, String>(4)?),
                open: TapOpens::parse(&row.get::<_, String>(5)?),
            };
            Ok((user, sealed, target))
        })
        .optional()?;
    let Some((user, sealed, mut target)) = stored else {
        return Ok(None);
    };
    target.token = sealed
        .map(|sealed| cipher.decrypt(&sealed, &token_context(user)))
        // `transpose` turns `Option<Result<T, E>>` into `Result<Option<T>, E>`, so `?`
        // can apply.
        .transpose()?;
    Ok(Some(target))
}

#[cfg(test)]
mod tests {
    use secrecy::SecretBox;
    use serde_json::{Value, json};

    use super::*;
    use crate::accounts::{self, AccountInput};
    use crate::db::test_connection;

    fn cipher() -> SecretCipher {
        SecretCipher::new(&SecretBox::new(Box::new([3; 32])))
    }

    fn user(conn: &Connection, name: &str) -> UserId {
        conn.query_row(
            "INSERT INTO users (username) VALUES (?1) RETURNING id",
            [name],
            |row| row.get(0),
        )
        .expect("user inserted")
    }

    /// Adds an account the way the form does.
    fn account(conn: &Connection, user: UserId, email: &str) -> AccountId {
        let input: AccountInput = serde_json::from_value(json!({
            "email": email, "password": "x",
            "imap_host": "imap.example.com", "imap_port": 993,
            "smtp_host": "smtp.example.com", "smtp_port": 465
        }))
        .expect("form deserializes");
        accounts::create(conn, &cipher(), user, &input)
            .expect("created")
            .id()
    }

    fn store(
        conn: &Connection,
        user: UserId,
        account: AccountId,
        form: Value,
    ) -> Result<NotificationsView, NotificationError> {
        let input = serde_json::from_value(form).expect("form deserializes");
        save(conn, &cipher(), user, account, &input)
    }

    fn token_of(conn: &Connection, account: AccountId) -> Option<String> {
        target(conn, &cipher(), account)
            .expect("read")
            .expect("pushes are on")
            .token
            .map(|token| token.expose_secret().to_owned())
    }

    #[test]
    fn settings_round_trip_without_revealing_the_token() {
        let conn = test_connection();
        let joe = user(&conn, "joe");
        let work = account(&conn, joe, "work@example.com");

        let before = get(&conn, work).expect("read");
        let saved = store(
            &conn,
            joe,
            work,
            json!({
                "push": true, "ntfy_url": " https://ntfy.example.com/ ",
                "ntfy_topic": "mail_joe", "ntfy_token": "tk_secret", "ntfy_detail": "count"
            }),
        )
        .expect("saved");
        let kept = store(
            &conn,
            joe,
            work,
            json!({
                "push": true, "ntfy_url": "https://ntfy.example.com",
                "ntfy_topic": "mail_joe", "ntfy_detail": "count", "ntfy_open": "mail"
            }),
        )
        .expect("saved again");
        let found = target(&conn, &cipher(), work)
            .expect("read")
            .expect("pushes are on");

        assert_eq!(before, NotificationsView::default());
        assert!(!before.push);
        assert_eq!(saved.ntfy_url, "https://ntfy.example.com");
        assert_eq!(saved.ntfy_open, TapOpens::Rsmail);
        assert!(saved.ntfy_has_token && kept.ntfy_has_token);
        assert!(!serde_json::to_string(&kept).expect("json").contains("tk_"));
        assert_eq!(
            (found.url.as_str(), found.topic.as_str()),
            ("https://ntfy.example.com", "mail_joe")
        );
        assert_eq!((found.detail, found.open), (Detail::Count, TapOpens::Mail));
        assert_eq!(token_of(&conn, work).as_deref(), Some("tk_secret"));
    }

    #[test]
    fn each_account_has_its_own_settings() {
        let conn = test_connection();
        let joe = user(&conn, "joe");
        let work = account(&conn, joe, "work@example.com");
        let home = account(&conn, joe, "home@example.com");
        let on = |topic: &str| json!({"push": true, "ntfy_url": "https://ntfy.example.com", "ntfy_topic": topic});

        store(&conn, joe, work, on("work")).expect("saved");
        store(&conn, joe, home, on("home")).expect("saved");
        let mut off = on("work");
        off["push"] = json!(false);
        let kept = store(&conn, joe, work, off).expect("saved");

        assert_eq!((kept.push, kept.ntfy_topic.as_str()), (false, "work"));
        assert!(target(&conn, &cipher(), work).expect("read").is_none());
        let home = target(&conn, &cipher(), home).expect("read").expect("on");
        assert_eq!(home.topic, "home");
    }

    #[test]
    fn a_push_needs_a_usable_server_and_topic() {
        let conn = test_connection();
        let joe = user(&conn, "joe");
        let work = account(&conn, joe, "work@example.com");
        let url = "https://ntfy.sh";

        let off = store(&conn, joe, work, json!({"ntfy_topic": "x"})).expect("saved");
        let refused = [
            json!({"push": true}),
            json!({"push": true, "ntfy_url": url}),
            json!({"push": true, "ntfy_topic": "x"}),
            json!({"push": true, "ntfy_url": url, "ntfy_topic": "a/b"}),
            json!({"push": true, "ntfy_url": "ftp://ntfy.sh", "ntfy_topic": "ok"}),
            json!({"push": false, "ntfy_url": "ftp://ntfy.sh"}),
            json!({"push": false, "ntfy_topic": "a/b"}),
        ]
        .map(|form| store(&conn, joe, work, form));

        assert_eq!((off.push, off.ntfy_topic.as_str()), (false, "x"));
        assert!(
            refused
                .iter()
                .all(|result| matches!(result, Err(NotificationError::Invalid(_)))),
            "{refused:?}"
        );
        assert_eq!(get(&conn, work).expect("read"), off);
    }

    #[test]
    fn a_new_account_starts_with_the_settings_of_the_users_newest() {
        let conn = test_connection();
        let joe = user(&conn, "joe");
        let ann = user(&conn, "ann");
        let form = |topic: &str, token: &str| {
            json!({
                "push": true, "ntfy_url": "https://ntfy.example.com", "ntfy_topic": topic,
                "ntfy_token": token, "ntfy_detail": "count"
            })
        };
        let first = account(&conn, joe, "a@example.com");
        store(&conn, joe, first, form("first", "tk_1")).expect("saved");
        let second = account(&conn, joe, "b@example.com");
        store(&conn, joe, second, form("second", "tk_2")).expect("saved");

        let third = account(&conn, joe, "c@example.com");
        let anns = account(&conn, ann, "ann@example.com");

        assert_eq!(
            get(&conn, third).expect("read"),
            get(&conn, second).expect("read")
        );
        assert_eq!(token_of(&conn, third).as_deref(), Some("tk_2"));
        assert_eq!(
            get(&conn, anns).expect("read"),
            NotificationsView::default(),
            "nothing comes from another user"
        );
    }

    #[test]
    fn an_empty_token_removes_it_and_deleting_the_account_its_settings() {
        let conn = test_connection();
        let joe = user(&conn, "joe");
        let work = account(&conn, joe, "work@example.com");
        let form = |token: &str| {
            json!({
                "push": true, "ntfy_url": "https://ntfy.example.com", "ntfy_topic": "x",
                "ntfy_token": token
            })
        };

        store(&conn, joe, work, form("tk_1")).expect("saved");
        let removed = store(&conn, joe, work, form("")).expect("saved");
        accounts::delete(&conn, joe, work).expect("deleted");
        let left: u32 = conn
            .query_row("SELECT count(*) FROM notifications", [], |row| row.get(0))
            .expect("counted");

        assert!(!removed.ntfy_has_token);
        assert_eq!(left, 0);
        assert!(target(&conn, &cipher(), work).expect("read").is_none());
    }
}
