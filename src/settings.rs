//! Per-user settings, shared by all of a user's accounts: display and reading preferences,
//! senders whose images always load, and where new-mail pushes go.

use std::collections::BTreeSet;
use std::ops::RangeInclusive;

use rusqlite::{Connection, OptionalExtension, params};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::crypto::{CryptoError, SecretCipher};
use crate::db::UserId;

/// Longest accepted ntfy server URL.
const MAX_URL_LEN: usize = 512;
/// Longest accepted ntfy topic (ntfy's own limit).
const MAX_TOPIC_LEN: usize = 64;
/// Accepted minimum text sizes, in CSS pixels.
const FONT_PX: RangeInclusive<u32> = 8..=32;
/// Longest accepted delay before an open message is marked read, in seconds.
const MAX_MARK_READ_DELAY: u32 = 300;
/// Deepest quote level that can be kept visible.
const MAX_QUOTE_LEVELS: u32 = 20;
/// Most trusted senders a user can keep.
const MAX_TRUSTED: usize = 500;
/// Longest address or domain (the SMTP limit for an address).
const MAX_PATTERN_LEN: usize = 254;
/// Seconds before an open message is marked read, unless the user chose otherwise.
const DEFAULT_MARK_READ_DELAY: Option<u32> = Some(1);

/// A settings problem.
#[derive(Debug, Error)]
pub enum SettingsError {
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

/// Defines a setting with a fixed set of choices, stored and sent as text. The first
/// choice is the default; unknown stored text also reads as the default.
macro_rules! choice {
    (
        $(#[$meta:meta])* $name:ident {
            $( $(#[$variant_meta:meta])* $variant:ident = $text:literal ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        pub enum $name {
            $( $(#[$variant_meta])* #[serde(rename = $text)] $variant ),+
        }

        impl $name {
            fn as_str(self) -> &'static str {
                match self {
                    $( Self::$variant => $text ),+
                }
            }

            fn parse(value: &str) -> Self {
                match value {
                    $( $text => Self::$variant, )+
                    _ => Self::default(),
                }
            }
        }

        impl Default for $name {
            fn default() -> Self {
                // The first choice listed. `[..][0]` picks it out of the macro's repetition.
                [$( Self::$variant ),+][0]
            }
        }
    };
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

choice! {
    /// How times are written.
    TimeFormat {
        /// As the browser's locale writes them.
        Auto = "auto",
        /// 12-hour clock.
        Hours12 = "12",
        /// 24-hour clock.
        Hours24 = "24",
    }
}

choice! {
    /// Where the reader sits.
    Layout {
        /// Beside the message list.
        Right = "right",
        /// Below the message list.
        Below = "below",
        /// In place of the list, which comes back with a Back button.
        Off = "off",
    }
}

choice! {
    /// How tall the message list's rows are.
    Density {
        /// Sender and date, then subject, with little padding: nearly twice as many rows
        /// fit as with previews.
        Compact = "compact",
        /// Sender and date, subject, and a preview: the start of the message.
        Comfortable = "comfortable",
    }
}

choice! {
    /// Which part to show when a message has both.
    BodyFormat {
        /// The HTML part.
        Html = "html",
        /// The plain-text part.
        Text = "text",
    }
}

choice! {
    /// When remote images in a message load.
    RemoteImages {
        /// Only when asked, or from a trusted sender.
        Ask = "ask",
        /// Always.
        Always = "always",
    }
}

/// The settings as the browser sees them. The ntfy token itself is never sent back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingsView {
    /// ntfy server, e.g. `https://ntfy.sh`; empty when pushes are off.
    pub ntfy_url: String,
    /// ntfy topic.
    pub ntfy_topic: String,
    /// Whether an access token is stored.
    pub ntfy_has_token: bool,
    /// What a push shows.
    pub ntfy_detail: Detail,
    /// What tapping a push opens.
    pub ntfy_open: TapOpens,
    /// How times are written.
    pub time_format: TimeFormat,
    /// Where the reader sits.
    pub layout: Layout,
    /// How tall the message list's rows are.
    pub list_density: Density,
    /// Smallest text size in message bodies, in pixels; `None` keeps the sender's sizes.
    pub min_font_px: Option<u32>,
    /// Seconds before an open message is marked read; `None` never marks it.
    pub mark_read_delay: Option<u32>,
    /// Which part to show when a message has both.
    pub body_format: BodyFormat,
    /// When remote images load.
    pub remote_images: RemoteImages,
    /// Quote levels shown before the rest is collapsed; `None` shows them all.
    pub quote_levels: Option<u32>,
    /// Addresses and domains whose remote images always load, sorted.
    pub trusted_senders: Vec<String>,
}

impl Default for SettingsView {
    fn default() -> Self {
        Self {
            ntfy_url: String::new(),
            ntfy_topic: String::new(),
            ntfy_has_token: false,
            ntfy_detail: Detail::default(),
            ntfy_open: TapOpens::default(),
            time_format: TimeFormat::default(),
            layout: Layout::default(),
            list_density: Density::default(),
            min_font_px: None,
            mark_read_delay: DEFAULT_MARK_READ_DELAY,
            body_format: BodyFormat::default(),
            remote_images: RemoteImages::default(),
            quote_levels: None,
            trusted_senders: Vec::new(),
        }
    }
}

// serde's `default = "..."` takes a function path, not a value.
fn default_mark_read_delay() -> Option<u32> {
    DEFAULT_MARK_READ_DELAY
}

/// The settings form as submitted by the browser. A missing field takes its default.
/// The list density is not part of it: it has its own call (`set_density`), and saving the
/// form leaves it as it is.
#[derive(Debug, Deserialize)]
pub struct SettingsInput {
    /// Empty turns pushes off.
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
    #[serde(default)]
    time_format: TimeFormat,
    #[serde(default)]
    layout: Layout,
    #[serde(default)]
    min_font_px: Option<u32>,
    /// `null` never marks messages read; a missing field takes the default delay.
    #[serde(default = "default_mark_read_delay")]
    mark_read_delay: Option<u32>,
    #[serde(default)]
    body_format: BodyFormat,
    #[serde(default)]
    remote_images: RemoteImages,
    #[serde(default)]
    quote_levels: Option<u32>,
    #[serde(default)]
    trusted_senders: Vec<String>,
}

/// What the server needs to prepare a message body for one user.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reading {
    /// Smallest text size, in pixels.
    pub min_font_px: Option<u32>,
    /// Quote levels shown before the rest is collapsed.
    pub quote_levels: Option<u32>,
    /// When remote images load.
    pub remote_images: RemoteImages,
}

/// Where and how to push one user's notifications.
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

/// Normalizes a trusted sender: an address (`ann@example.com`) or a domain (`example.com`,
/// also written `@example.com`), lowercase.
///
/// # Returns
///
/// `None` if it is neither.
fn sender_pattern(raw: &str) -> Option<String> {
    let pattern = raw.trim().trim_start_matches('@').to_lowercase();
    let domain = match pattern.split_once('@') {
        Some((local, domain)) if !local.is_empty() && !domain.contains('@') => domain,
        Some(_) => return None,
        None => pattern.as_str(),
    };
    let domain_ok = domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && domain
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '.');
    let ok = domain_ok
        && pattern.len() <= MAX_PATTERN_LEN
        && !pattern.contains(|c: char| c.is_whitespace() || "<>,;\"".contains(c));
    ok.then_some(pattern)
}

/// Checks a number against its allowed range, with the message to show if it is outside.
fn check_range(
    value: Option<u32>,
    range: RangeInclusive<u32>,
    message: &'static str,
) -> Result<(), SettingsError> {
    match value {
        Some(value) if !range.contains(&value) => Err(SettingsError::Invalid(message)),
        _ => Ok(()),
    }
}

/// Validates and normalizes the trusted senders: sorted, without duplicates.
fn trusted_list(raw: &[String]) -> Result<BTreeSet<String>, SettingsError> {
    let mut patterns = BTreeSet::new();
    for entry in raw.iter().filter(|entry| !entry.trim().is_empty()) {
        let pattern = sender_pattern(entry).ok_or(SettingsError::Invalid(
            "Each trusted sender must be an address (ann@example.com) or a domain (example.com).",
        ))?;
        patterns.insert(pattern);
    }
    if patterns.len() > MAX_TRUSTED {
        return Err(SettingsError::Invalid("At most 500 trusted senders."));
    }
    Ok(patterns)
}

fn trusted_senders(conn: &Connection, user: UserId) -> rusqlite::Result<Vec<String>> {
    conn.prepare_cached("SELECT pattern FROM trusted_senders WHERE user_id = ?1 ORDER BY pattern")?
        .query_map([user], |row| row.get(0))?
        .collect()
}

/// Reads a user's settings; defaults if none are stored.
///
/// # Errors
///
/// Returns the database error.
pub fn get(conn: &Connection, user: UserId) -> rusqlite::Result<SettingsView> {
    let stored = conn
        .prepare_cached(
            "SELECT ntfy_url, ntfy_topic, ntfy_token_enc IS NOT NULL, ntfy_detail, \
             time_format, layout, min_font_px, mark_read_delay, body_format, remote_images, \
             quote_levels, ntfy_open, list_density FROM user_settings WHERE user_id = ?1",
        )?
        .query_row([user], |row| {
            Ok(SettingsView {
                ntfy_url: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                ntfy_topic: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                ntfy_has_token: row.get(2)?,
                ntfy_detail: Detail::parse(&row.get::<_, String>(3)?),
                ntfy_open: TapOpens::parse(&row.get::<_, String>(11)?),
                time_format: TimeFormat::parse(&row.get::<_, String>(4)?),
                layout: Layout::parse(&row.get::<_, String>(5)?),
                list_density: Density::parse(&row.get::<_, String>(12)?),
                min_font_px: row.get(6)?,
                mark_read_delay: row.get(7)?,
                body_format: BodyFormat::parse(&row.get::<_, String>(8)?),
                remote_images: RemoteImages::parse(&row.get::<_, String>(9)?),
                quote_levels: row.get(10)?,
                trusted_senders: Vec::new(),
            })
        })
        .optional()?;
    let mut settings = stored.unwrap_or_default();
    settings.trusted_senders = trusted_senders(conn, user)?;
    Ok(settings)
}

/// Reads what preparing a message body for `user` depends on.
///
/// # Errors
///
/// Returns the database error.
pub fn reading(conn: &Connection, user: UserId) -> rusqlite::Result<Reading> {
    let stored = conn
        .prepare_cached(
            "SELECT min_font_px, quote_levels, remote_images FROM user_settings \
             WHERE user_id = ?1",
        )?
        .query_row([user], |row| {
            Ok(Reading {
                min_font_px: row.get(0)?,
                quote_levels: row.get(1)?,
                remote_images: RemoteImages::parse(&row.get::<_, String>(2)?),
            })
        })
        .optional()?;
    Ok(stored.unwrap_or_default())
}

/// Whether `user` trusts the sender `address`: it is on their list, or its domain or a
/// parent domain is.
///
/// # Errors
///
/// Returns the database error.
pub fn trusts(conn: &Connection, user: UserId, address: &str) -> rusqlite::Result<bool> {
    let address = address.trim().to_lowercase();
    let Some((_, domain)) = address.rsplit_once('@') else {
        return Ok(false);
    };
    Ok(trusted_senders(conn, user)?.iter().any(|pattern| {
        *pattern == address
            || pattern == domain
            || domain
                .strip_suffix(pattern.as_str())
                .is_some_and(|parent| parent.ends_with('.'))
    }))
}

/// Adds one sender to the user's trusted list (the reader's "always show images from this
/// sender").
///
/// # Errors
///
/// Returns `SettingsError::Invalid` if `raw` is neither an address nor a domain, or the
/// list is full, and database errors.
pub fn trust_sender(conn: &Connection, user: UserId, raw: &str) -> Result<(), SettingsError> {
    let pattern = sender_pattern(raw).ok_or(SettingsError::Invalid(
        "A trusted sender must be an address or a domain.",
    ))?;
    let count: i64 = conn
        .prepare_cached("SELECT count(*) FROM trusted_senders WHERE user_id = ?1")?
        .query_row([user], |row| row.get(0))?;
    if usize::try_from(count).unwrap_or(usize::MAX) >= MAX_TRUSTED {
        return Err(SettingsError::Invalid("At most 500 trusted senders."));
    }
    conn.prepare_cached(
        "INSERT OR IGNORE INTO trusted_senders (user_id, pattern) VALUES (?1, ?2)",
    )?
    .execute(params![user, pattern])?;
    Ok(())
}

/// Stores how tall the message list's rows are. The list's header switches it with one
/// click, so it is saved on its own: sending the whole settings form from there would also
/// write back whatever that browser loaded earlier, undoing changes made elsewhere since.
///
/// # Errors
///
/// Returns the database error.
pub fn set_density(conn: &Connection, user: UserId, density: Density) -> rusqlite::Result<()> {
    // A user who never saved settings has no row yet; the other columns take their defaults.
    conn.prepare_cached(
        "INSERT INTO user_settings (user_id, list_density) VALUES (?1, ?2) \
         ON CONFLICT (user_id) DO UPDATE SET list_density = excluded.list_density",
    )?
    .execute(params![user, density.as_str()])?;
    Ok(())
}

/// Validates and stores a user's settings.
///
/// # Returns
///
/// The settings as now stored.
///
/// # Errors
///
/// Returns `SettingsError::Invalid` for a bad URL, topic, number or trusted sender, and
/// database or encryption
/// failures.
pub fn save(
    conn: &Connection,
    cipher: &SecretCipher,
    user: UserId,
    input: &SettingsInput,
) -> Result<SettingsView, SettingsError> {
    let url = input.ntfy_url.trim().trim_end_matches('/');
    let topic = input.ntfy_topic.trim();
    if !url.is_empty() {
        if !valid_url(url) {
            return Err(SettingsError::Invalid(
                "The ntfy server must be an http:// or https:// address.",
            ));
        }
        if !valid_topic(topic) {
            return Err(SettingsError::Invalid(
                "The topic may only use letters, digits, - and _ (at most 64).",
            ));
        }
    }
    check_range(
        input.min_font_px,
        FONT_PX,
        "The minimum text size must be between 8 and 32 pixels.",
    )?;
    check_range(
        input.mark_read_delay,
        0..=MAX_MARK_READ_DELAY,
        "Mark messages read after at most 300 seconds.",
    )?;
    check_range(
        input.quote_levels,
        0..=MAX_QUOTE_LEVELS,
        "Keep at most 20 quote levels visible.",
    )?;
    let trusted = trusted_list(&input.trusted_senders)?;
    let (url, topic) = if url.is_empty() {
        (None, None)
    } else {
        (Some(url), Some(topic))
    };
    // `unchecked_transaction` works on a shared `&Connection`; it is safe here because
    // nothing else uses this connection meanwhile.
    let tx = conn.unchecked_transaction()?;
    tx.prepare_cached(
        "INSERT INTO user_settings (user_id, ntfy_url, ntfy_topic, ntfy_detail, time_format, \
         layout, min_font_px, mark_read_delay, body_format, remote_images, quote_levels, \
         ntfy_open) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
         ON CONFLICT (user_id) DO UPDATE SET \
         ntfy_url = excluded.ntfy_url, ntfy_topic = excluded.ntfy_topic, \
         ntfy_detail = excluded.ntfy_detail, ntfy_open = excluded.ntfy_open, \
         time_format = excluded.time_format, \
         layout = excluded.layout, min_font_px = excluded.min_font_px, \
         mark_read_delay = excluded.mark_read_delay, body_format = excluded.body_format, \
         remote_images = excluded.remote_images, quote_levels = excluded.quote_levels",
    )?
    .execute(params![
        user,
        url,
        topic,
        input.ntfy_detail.as_str(),
        input.time_format.as_str(),
        input.layout.as_str(),
        input.min_font_px,
        input.mark_read_delay,
        input.body_format.as_str(),
        input.remote_images.as_str(),
        input.quote_levels,
        input.ntfy_open.as_str(),
    ])?;
    tx.prepare_cached("DELETE FROM trusted_senders WHERE user_id = ?1")?
        .execute([user])?;
    for pattern in &trusted {
        tx.prepare_cached("INSERT INTO trusted_senders (user_id, pattern) VALUES (?1, ?2)")?
            .execute(params![user, pattern])?;
    }
    if let Some(token) = &input.ntfy_token {
        let token = token.expose_secret().trim();
        let sealed = if token.is_empty() {
            None
        } else {
            Some(cipher.encrypt(token.as_bytes(), &token_context(user))?)
        };
        tx.prepare_cached("UPDATE user_settings SET ntfy_token_enc = ?2 WHERE user_id = ?1")?
            .execute(params![user, sealed])?;
    }
    tx.commit()?;
    Ok(get(conn, user)?)
}

/// Where to push a user's notifications.
///
/// # Returns
///
/// `None` when the user has not set up ntfy.
///
/// # Errors
///
/// Returns database errors, and `SettingsError::Crypto` if the token no longer decrypts.
pub fn ntfy_target(
    conn: &Connection,
    cipher: &SecretCipher,
    user: UserId,
) -> Result<Option<NtfyTarget>, SettingsError> {
    let stored = conn
        .prepare_cached(
            "SELECT ntfy_url, ntfy_topic, ntfy_token_enc, ntfy_detail, ntfy_open \
             FROM user_settings \
             WHERE user_id = ?1 AND ntfy_url IS NOT NULL AND ntfy_topic IS NOT NULL",
        )?
        .query_row([user], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<Vec<u8>>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .optional()?;
    let Some((url, topic, sealed, detail, open)) = stored else {
        return Ok(None);
    };
    let token = sealed
        .map(|sealed| cipher.decrypt(&sealed, &token_context(user)))
        // `transpose` turns `Option<Result<T, E>>` into `Result<Option<T>, E>`, so `?`
        // can apply.
        .transpose()?;
    Ok(Some(NtfyTarget {
        url,
        topic,
        token,
        detail: Detail::parse(&detail),
        open: TapOpens::parse(&open),
    }))
}

#[cfg(test)]
mod tests {
    use secrecy::SecretBox;
    use serde_json::json;

    use super::*;
    use crate::db::test_pool;

    fn user(conn: &Connection, name: &str) -> UserId {
        conn.query_row(
            "INSERT INTO users (username) VALUES (?1) RETURNING id",
            [name],
            |row| row.get(0),
        )
        .expect("user inserted")
    }

    fn input(value: serde_json::Value) -> SettingsInput {
        serde_json::from_value(value).expect("form deserializes")
    }

    #[test]
    fn settings_round_trip_without_revealing_the_token() {
        let pool = test_pool();
        let conn = pool.get().expect("connection");
        let cipher = SecretCipher::new(&SecretBox::new(Box::new([3; 32])));
        let joe = user(&conn, "joe");

        assert_eq!(get(&conn, joe).expect("read"), SettingsView::default());
        let saved = save(
            &conn,
            &cipher,
            joe,
            &input(json!({
                "ntfy_url": " https://ntfy.example.com/ ", "ntfy_topic": "mail_joe",
                "ntfy_token": "tk_secret", "ntfy_detail": "count"
            })),
        )
        .expect("saved");
        let kept = save(
            &conn,
            &cipher,
            joe,
            &input(json!({
                "ntfy_url": "https://ntfy.example.com", "ntfy_topic": "mail_joe",
                "ntfy_detail": "count", "ntfy_open": "mail"
            })),
        )
        .expect("saved again");
        let target = ntfy_target(&conn, &cipher, joe)
            .expect("read")
            .expect("set up");

        assert_eq!(saved.ntfy_url, "https://ntfy.example.com");
        assert!(saved.ntfy_has_token && kept.ntfy_has_token);
        assert!(!serde_json::to_string(&kept).expect("json").contains("tk_"));
        assert_eq!(target.detail, Detail::Count);
        assert_eq!(saved.ntfy_open, TapOpens::Rsmail);
        assert_eq!(
            (kept.ntfy_open, target.open),
            (TapOpens::Mail, TapOpens::Mail)
        );
        assert_eq!(
            target.token.as_ref().map(|token| token.expose_secret()),
            Some("tk_secret")
        );
    }

    #[test]
    fn an_empty_url_turns_pushes_off_and_bad_values_are_refused() {
        let pool = test_pool();
        let conn = pool.get().expect("connection");
        let cipher = SecretCipher::new(&SecretBox::new(Box::new([3; 32])));
        let joe = user(&conn, "joe");

        let off = save(&conn, &cipher, joe, &input(json!({"ntfy_topic": "x"}))).expect("saved");
        let bad_topic = save(
            &conn,
            &cipher,
            joe,
            &input(json!({"ntfy_url": "https://ntfy.sh", "ntfy_topic": "a/b"})),
        );
        let bad_url = save(
            &conn,
            &cipher,
            joe,
            &input(json!({"ntfy_url": "ftp://ntfy.sh", "ntfy_topic": "ok"})),
        );

        assert_eq!(off.ntfy_url, "");
        assert!(ntfy_target(&conn, &cipher, joe).expect("read").is_none());
        assert!(matches!(bad_topic, Err(SettingsError::Invalid(_))));
        assert!(matches!(bad_url, Err(SettingsError::Invalid(_))));
    }

    #[test]
    fn reading_preferences_are_validated_and_stored() {
        let pool = test_pool();
        let conn = pool.get().expect("connection");
        let cipher = SecretCipher::new(&SecretBox::new(Box::new([3; 32])));
        let joe = user(&conn, "joe");

        let defaults = save(&conn, &cipher, joe, &input(json!({}))).expect("saved");
        let saved = save(
            &conn,
            &cipher,
            joe,
            &input(json!({
                "time_format": "24", "layout": "below", "min_font_px": 14,
                "mark_read_delay": null, "body_format": "text", "quote_levels": 2,
                "trusted_senders": [" Ann@Example.com ", "@news.example.org", "news.example.org", ""]
            })),
        )
        .expect("saved");
        let refused = [
            json!({"min_font_px": 4}),
            json!({"mark_read_delay": 301}),
            json!({"quote_levels": 21}),
            json!({"trusted_senders": ["not a sender"]}),
            json!({"trusted_senders": ["a@b@example.com"]}),
        ]
        .map(|form| save(&conn, &cipher, joe, &input(form)));

        assert_eq!(defaults.mark_read_delay, Some(1));
        assert_eq!(defaults.layout, Layout::Right);
        assert_eq!(saved.time_format, TimeFormat::Hours24);
        assert_eq!(saved.mark_read_delay, None);
        assert_eq!(
            saved.trusted_senders,
            ["ann@example.com", "news.example.org"]
        );
        assert_eq!(
            reading(&conn, joe).expect("read"),
            Reading {
                min_font_px: Some(14),
                quote_levels: Some(2),
                remote_images: RemoteImages::Ask
            }
        );
        assert!(
            refused
                .iter()
                .all(|result| matches!(result, Err(SettingsError::Invalid(_))))
        );
        assert_eq!(get(&conn, joe).expect("read"), saved);
    }

    #[test]
    fn the_list_density_is_saved_on_its_own_and_the_form_keeps_it() {
        let pool = test_pool();
        let conn = pool.get().expect("connection");
        let cipher = SecretCipher::new(&SecretBox::new(Box::new([3; 32])));
        let joe = user(&conn, "joe");
        let ann = user(&conn, "ann");

        let default = get(&conn, joe).expect("read").list_density;
        // Joe has no settings row yet; Ann has one, made before she chose a density.
        set_density(&conn, joe, Density::Comfortable).expect("saved");
        save(&conn, &cipher, ann, &input(json!({"layout": "below"}))).expect("saved");
        let stored_default = get(&conn, ann).expect("read").list_density;
        set_density(&conn, ann, Density::Comfortable).expect("saved");
        let form = save(
            &conn,
            &cipher,
            ann,
            &input(json!({"layout": "off", "list_density": "compact"})),
        )
        .expect("saved again");

        assert_eq!(
            (default, stored_default),
            (Density::Compact, Density::Compact)
        );
        assert_eq!(
            get(&conn, joe).expect("read").list_density,
            Density::Comfortable
        );
        assert_eq!(get(&conn, joe).expect("read").layout, Layout::Right);
        assert_eq!(
            (form.layout, form.list_density),
            (Layout::Off, Density::Comfortable)
        );
    }

    #[test]
    fn trusted_senders_match_addresses_and_domains() {
        let pool = test_pool();
        let conn = pool.get().expect("connection");
        let joe = user(&conn, "joe");

        trust_sender(&conn, joe, "Ann@Example.com").expect("trusted");
        trust_sender(&conn, joe, "@news.example.org").expect("trusted");
        trust_sender(&conn, joe, "news.example.org").expect("already trusted");
        let refused = trust_sender(&conn, joe, "nobody");
        let trusts = |address| trusts(&conn, joe, address).expect("read");

        assert!(matches!(refused, Err(SettingsError::Invalid(_))));
        assert_eq!(
            get(&conn, joe).expect("read").trusted_senders,
            ["ann@example.com", "news.example.org"]
        );
        assert!(trusts("ANN@example.com"));
        assert!(trusts("x@news.example.org"));
        assert!(trusts("x@mail.news.example.org"));
        assert!(!trusts("x@badnews.example.org"));
        assert!(!trusts("bob@example.com"));
        assert!(!trusts("not an address"));
    }
}
