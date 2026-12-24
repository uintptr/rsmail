//! Per-user settings, shared by all of a user's accounts: display and reading preferences, and
//! senders whose images always load. Notifications are set per account (`notifications`).

use std::collections::BTreeSet;
use std::ops::RangeInclusive;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::db::UserId;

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

// `macro_rules!` macros are visible only below their definition in the same file; this makes
// it importable by path, like a function (`notifications` uses it too).
pub(crate) use choice;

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

/// The settings as the browser sees them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingsView {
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
            "SELECT time_format, layout, list_density, min_font_px, mark_read_delay, \
             body_format, remote_images, quote_levels FROM user_settings WHERE user_id = ?1",
        )?
        .query_row([user], |row| {
            Ok(SettingsView {
                time_format: TimeFormat::parse(&row.get::<_, String>(0)?),
                layout: Layout::parse(&row.get::<_, String>(1)?),
                list_density: Density::parse(&row.get::<_, String>(2)?),
                min_font_px: row.get(3)?,
                mark_read_delay: row.get(4)?,
                body_format: BodyFormat::parse(&row.get::<_, String>(5)?),
                remote_images: RemoteImages::parse(&row.get::<_, String>(6)?),
                quote_levels: row.get(7)?,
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
/// Returns `SettingsError::Invalid` for a bad number or trusted sender, and database errors.
pub fn save(
    conn: &Connection,
    user: UserId,
    input: &SettingsInput,
) -> Result<SettingsView, SettingsError> {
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
    // `unchecked_transaction` works on a shared `&Connection`; it is safe here because
    // nothing else uses this connection meanwhile.
    let tx = conn.unchecked_transaction()?;
    tx.prepare_cached(
        "INSERT INTO user_settings (user_id, time_format, layout, min_font_px, \
         mark_read_delay, body_format, remote_images, quote_levels) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
         ON CONFLICT (user_id) DO UPDATE SET \
         time_format = excluded.time_format, \
         layout = excluded.layout, min_font_px = excluded.min_font_px, \
         mark_read_delay = excluded.mark_read_delay, body_format = excluded.body_format, \
         remote_images = excluded.remote_images, quote_levels = excluded.quote_levels",
    )?
    .execute(params![
        user,
        input.time_format.as_str(),
        input.layout.as_str(),
        input.min_font_px,
        input.mark_read_delay,
        input.body_format.as_str(),
        input.remote_images.as_str(),
        input.quote_levels,
    ])?;
    tx.prepare_cached("DELETE FROM trusted_senders WHERE user_id = ?1")?
        .execute([user])?;
    for pattern in &trusted {
        tx.prepare_cached("INSERT INTO trusted_senders (user_id, pattern) VALUES (?1, ?2)")?
            .execute(params![user, pattern])?;
    }
    tx.commit()?;
    Ok(get(conn, user)?)
}

#[cfg(test)]
mod tests {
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
    fn reading_preferences_are_validated_and_stored() {
        let pool = test_pool();
        let conn = pool.get().expect("connection");
        let joe = user(&conn, "joe");

        let defaults = save(&conn, joe, &input(json!({}))).expect("saved");
        let saved = save(
            &conn,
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
        .map(|form| save(&conn, joe, &input(form)));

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
        let joe = user(&conn, "joe");
        let ann = user(&conn, "ann");

        let default = get(&conn, joe).expect("read").list_density;
        // Joe has no settings row yet; Ann has one, made before she chose a density.
        set_density(&conn, joe, Density::Comfortable).expect("saved");
        save(&conn, ann, &input(json!({"layout": "below"}))).expect("saved");
        let stored_default = get(&conn, ann).expect("read").list_density;
        set_density(&conn, ann, Density::Comfortable).expect("saved");
        let form = save(
            &conn,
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
