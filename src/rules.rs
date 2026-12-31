//! Mail rules: which folder new mail goes to as it arrives in an account's inbox.
//!
//! rsmail applies the rules itself, so they work with any IMAP server. The sync hands
//! [`file_arrivals`] the messages that just arrived, in the transaction that stores them:
//! the first rule that matches a message takes it out of the inbox here and queues its move
//! on the server. The message never shows in the inbox, and raises no notification unless
//! the rule asks for one.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::compose;
use crate::db::{AccountId, FolderId, MessageId, RuleId, UserId};
use crate::jobs::{self, Filing};
use crate::mailbox;

/// Most rules an account can have.
const MAX_RULES: usize = 100;
/// Most conditions a rule can have.
const MAX_CONDITIONS: usize = 10;
/// Longest text a condition can look for, in characters.
const MAX_TEXT_CHARS: usize = 200;

/// Columns read into a [`RuleView`], in the order `view_from_row` expects, and the tables
/// they come from. A rule whose folder is gone (or became the inbox) has no `f` row. Mail
/// filed in Trash is always marked read, as mail the user deletes is. A macro rather than a
/// `const` so `concat!` can build each SQL string at compile time.
macro_rules! select_views {
    () => {
        "SELECT r.id, r.account_id, r.conditions, f.id, coalesce(f.display_name, r.folder_label), \
         r.mark_read OR f.role IS 'trash', r.notify, r.enabled FROM rules r LEFT JOIN folders f \
         ON f.account_id = r.account_id AND f.name = r.folder AND f.role IS NOT 'inbox' "
    };
}

/// Columns read into a [`Texts`]: the sender as "Name <address>", every recipient (To, then
/// Cc) in the same form, and the subject.
macro_rules! text_columns {
    () => {
        "CASE WHEN m.from_name = '' THEN m.from_addr WHEN m.from_addr = '' THEN m.from_name \
         ELSE m.from_name || ' <' || m.from_addr || '>' END, \
         concat_ws(', ', nullif(m.to_addrs, ''), nullif(m.cc_addrs, '')), m.subject"
    };
}

/// Why a change to the rules failed.
#[derive(Debug, Error)]
pub enum RuleError {
    /// The form is incomplete or invalid; the message is shown to the user.
    #[error("{0}")]
    Invalid(&'static str),
    /// No such rule for this user.
    #[error("rule not found")]
    NotFound,
    /// A database error.
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    /// The conditions could not be written as JSON.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// The part of a message a condition looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    /// The sender's name and address.
    From,
    /// The recipients' names and addresses, copies (Cc) included.
    To,
    /// The subject.
    Subject,
}

/// How a condition compares that part with its text. Neither minds upper or lower case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Comparison {
    /// The text is somewhere in it.
    Contains,
    /// It is the text: for people, one's name or address is.
    Is,
}

/// Something a message must have for a rule to match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Condition {
    field: Field,
    how: Comparison,
    text: String,
}

/// The parts of a message that conditions look at, in lower case.
struct Texts {
    from: String,
    to: String,
    subject: String,
}

impl Texts {
    /// Reads the columns of `text_columns!`, the first of which is number `first`.
    fn from_row(row: &Row<'_>, first: usize) -> rusqlite::Result<Self> {
        let lower = |offset: usize| -> rusqlite::Result<String> {
            let text: String = row.get(first.saturating_add(offset))?;
            Ok(text.to_lowercase())
        };
        Ok(Self {
            from: lower(0)?,
            to: lower(1)?,
            subject: lower(2)?,
        })
    }
}

impl Condition {
    /// Whether `message` meets the condition, whose text must be in lower case too.
    fn matches(&self, message: &Texts) -> bool {
        let value = match self.field {
            Field::From => &message.from,
            Field::To => &message.to,
            Field::Subject => &message.subject,
        };
        match self.how {
            Comparison::Contains => value.contains(&self.text),
            Comparison::Is if *value == self.text => true,
            Comparison::Is if self.field == Field::Subject => false,
            Comparison::Is => compose::recipients(value)
                .iter()
                .any(|person| person.address == self.text || person.name == self.text),
        }
    }
}

/// A rule's conditions, their texts in lower case so they compare with [`Texts`].
struct Matcher(Vec<Condition>);

impl Matcher {
    fn new(conditions: Vec<Condition>) -> Self {
        Self(
            conditions
                .into_iter()
                .map(|condition| Condition {
                    text: condition.text.to_lowercase(),
                    ..condition
                })
                .collect(),
        )
    }

    /// Whether `message` meets every condition. Without any (conditions that could not be
    /// read) nothing matches, rather than everything.
    fn matches(&self, message: &Texts) -> bool {
        !self.0.is_empty() && self.0.iter().all(|condition| condition.matches(message))
    }
}

/// A rule as the browser shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuleView {
    id: RuleId,
    account_id: AccountId,
    conditions: Vec<Condition>,
    /// Where matching mail goes; `None` once that folder is gone, which pauses the rule.
    folder_id: Option<FolderId>,
    /// That folder's name, also when it is gone.
    folder: String,
    mark_read: bool,
    notify: bool,
    enabled: bool,
}

impl RuleView {
    /// The account the rule belongs to.
    pub fn account(&self) -> AccountId {
        self.account_id
    }
}

/// Reads stored conditions. Ones a newer version wrote, which this one does not know, read
/// as none: such a rule matches nothing, and the others go on working.
fn read_conditions(json: &str) -> Vec<Condition> {
    serde_json::from_str(json).unwrap_or_default()
}

fn view_from_row(row: &Row<'_>) -> rusqlite::Result<RuleView> {
    Ok(RuleView {
        id: row.get(0)?,
        account_id: row.get(1)?,
        conditions: read_conditions(&row.get::<_, String>(2)?),
        folder_id: row.get(3)?,
        folder: row.get(4)?,
        mark_read: row.get(5)?,
        notify: row.get(6)?,
        enabled: row.get(7)?,
    })
}

/// The rule form as submitted by the browser.
#[derive(Debug, Deserialize)]
pub struct RuleInput {
    conditions: Vec<Condition>,
    /// Where matching mail goes.
    folder_id: FolderId,
    #[serde(default)]
    mark_read: bool,
    #[serde(default)]
    notify: bool,
    /// Also move the matching messages that are in the inbox already.
    #[serde(default)]
    apply: bool,
}

impl RuleInput {
    /// Whether the matching messages already in the inbox should move too.
    pub fn applies_now(&self) -> bool {
        self.apply
    }
}

/// Checks the conditions of a form, and trims their texts.
fn valid_conditions(conditions: &[Condition]) -> Result<Vec<Condition>, RuleError> {
    if conditions.is_empty() {
        return Err(RuleError::Invalid("Add a condition."));
    }
    if conditions.len() > MAX_CONDITIONS {
        return Err(RuleError::Invalid("A rule can have up to 10 conditions."));
    }
    conditions
        .iter()
        .map(|condition| {
            let text = condition.text.trim();
            if text.is_empty() {
                return Err(RuleError::Invalid("Enter the text to look for."));
            }
            if text.chars().count() > MAX_TEXT_CHARS {
                return Err(RuleError::Invalid(
                    "The text to look for can have up to 200 characters.",
                ));
            }
            Ok(Condition {
                text: text.to_owned(),
                ..*condition
            })
        })
        .collect()
}

/// The name of the folder a rule files mail in, as the server spells it and as it is shown.
fn target(
    conn: &Connection,
    account: AccountId,
    folder: FolderId,
) -> Result<(String, String), RuleError> {
    conn.prepare_cached(
        "SELECT name, display_name FROM folders \
         WHERE id = ?1 AND account_id = ?2 AND role IS NOT 'inbox'",
    )?
    .query_row(params![folder, account], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })
    .optional()?
    .ok_or(RuleError::Invalid("Choose a folder other than the inbox."))
}

/// Lists an account's rules in the order they are checked.
///
/// # Errors
///
/// Returns the database error.
pub fn list(conn: &Connection, account: AccountId) -> rusqlite::Result<Vec<RuleView>> {
    conn.prepare_cached(concat!(
        select_views!(),
        "WHERE r.account_id = ?1 ORDER BY r.position"
    ))?
    .query_map([account], view_from_row)?
    .collect()
}

/// Loads one of `user`'s rules.
fn get(conn: &Connection, user: UserId, id: RuleId) -> Result<RuleView, RuleError> {
    conn.prepare_cached(concat!(
        select_views!(),
        "JOIN accounts a ON a.id = r.account_id WHERE r.id = ?1 AND a.user_id = ?2"
    ))?
    .query_row(params![id, user], view_from_row)
    .optional()?
    .ok_or(RuleError::NotFound)
}

/// Adds a rule to one of `user`'s accounts, after the ones it has.
///
/// # Errors
///
/// Returns `RuleError::Invalid` for an incomplete form or too many rules,
/// `RuleError::NotFound` if the user has no such account, and database errors.
pub fn create(
    conn: &Connection,
    user: UserId,
    account: AccountId,
    input: &RuleInput,
) -> Result<RuleView, RuleError> {
    let conditions = serde_json::to_string(&valid_conditions(&input.conditions)?)?;
    let (folder, label) = target(conn, account, input.folder_id)?;
    if list(conn, account)?.len() >= MAX_RULES {
        return Err(RuleError::Invalid("An account can have up to 100 rules."));
    }
    let id: RuleId = conn
        .prepare_cached(
            "INSERT INTO rules (account_id, position, conditions, folder, folder_label, \
             mark_read, notify) VALUES (?1, \
             (SELECT coalesce(max(position), 0) + 1 FROM rules WHERE account_id = ?1), \
             ?2, ?3, ?4, ?5, ?6) RETURNING id",
        )?
        .query_row(
            params![
                account,
                conditions,
                folder,
                label,
                input.mark_read,
                input.notify
            ],
            |row| row.get(0),
        )?;
    get(conn, user, id)
}

/// Changes what one of `user`'s rules looks for and does. Its place in the order and
/// whether it is on stay.
///
/// # Errors
///
/// Returns `RuleError::NotFound` if the user has no such rule, `RuleError::Invalid` for an
/// incomplete form, and database errors.
pub fn update(
    conn: &Connection,
    user: UserId,
    id: RuleId,
    input: &RuleInput,
) -> Result<RuleView, RuleError> {
    let account = get(conn, user, id)?.account_id;
    let conditions = serde_json::to_string(&valid_conditions(&input.conditions)?)?;
    let (folder, label) = target(conn, account, input.folder_id)?;
    conn.prepare_cached(
        "UPDATE rules SET conditions = ?2, folder = ?3, folder_label = ?4, mark_read = ?5, \
         notify = ?6 WHERE id = ?1",
    )?
    .execute(params![
        id,
        conditions,
        folder,
        label,
        input.mark_read,
        input.notify
    ])?;
    get(conn, user, id)
}

/// Has the rules that file mail in a folder follow it to its new name. Run it once the
/// folder is stored under that name.
///
/// # Arguments
///
/// * `conn` - Connection or transaction to write with
/// * `account` - The folder's account
/// * `from` - The folder's old name, as the server spelled it
/// * `to` - Its new name, spelled the same way
///
/// # Errors
///
/// Returns the database error.
pub fn follow_folder(
    conn: &Connection,
    account: AccountId,
    from: &str,
    to: &str,
) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "UPDATE rules SET folder = ?3, folder_label = coalesce((SELECT display_name \
         FROM folders WHERE account_id = ?1 AND name = ?3), folder_label) \
         WHERE account_id = ?1 AND folder = ?2",
    )?
    .execute(params![account, from, to])?;
    Ok(())
}

/// Switches one of `user`'s rules on or off.
///
/// # Errors
///
/// Returns `RuleError::NotFound` if the user has no such rule, or the database error.
pub fn set_enabled(
    conn: &Connection,
    user: UserId,
    id: RuleId,
    enabled: bool,
) -> Result<(), RuleError> {
    get(conn, user, id)?;
    conn.prepare_cached("UPDATE rules SET enabled = ?2 WHERE id = ?1")?
        .execute(params![id, enabled])?;
    Ok(())
}

/// Deletes one of `user`'s rules. Mail it filed stays where it is.
///
/// # Errors
///
/// Returns `RuleError::NotFound` if the user has no such rule, or the database error.
pub fn delete(conn: &Connection, user: UserId, id: RuleId) -> Result<(), RuleError> {
    get(conn, user, id)?;
    conn.prepare_cached("DELETE FROM rules WHERE id = ?1")?
        .execute([id])?;
    Ok(())
}

/// Which way a rule moves in the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// Checked sooner.
    Up,
    /// Checked later.
    Down,
}

/// Swaps one of `user`'s rules with the one before or after it; the first and last stay
/// where they are. Run it in a transaction.
///
/// # Returns
///
/// The account's rules in their new order.
///
/// # Errors
///
/// Returns `RuleError::NotFound` if the user has no such rule, or the database error.
pub fn shift(
    conn: &Connection,
    user: UserId,
    id: RuleId,
    direction: Direction,
) -> Result<Vec<RuleView>, RuleError> {
    let account = get(conn, user, id)?.account_id;
    let mut rules = list(conn, account)?;
    let from = rules.iter().position(|rule| rule.id == id);
    let to = from.and_then(|index| match direction {
        Direction::Up => index.checked_sub(1),
        Direction::Down => index.checked_add(1).filter(|next| *next < rules.len()),
    });
    let (Some(from), Some(to)) = (from, to) else {
        return Ok(rules);
    };
    rules.swap(from, to);
    let mut place = conn.prepare_cached("UPDATE rules SET position = ?2 WHERE id = ?1")?;
    for (position, rule) in (1_i64..).zip(&rules) {
        place.execute(params![rule.id, position])?;
    }
    Ok(rules)
}

/// The messages of an inbox that meet a rule's conditions.
struct Matches {
    inbox: FolderId,
    /// Each with its UID there.
    messages: Vec<(MessageId, u32)>,
}

/// Finds the messages in the account's inbox that meet every condition; `None` without an
/// inbox.
fn inbox_matches(
    conn: &Connection,
    account: AccountId,
    conditions: Vec<Condition>,
) -> rusqlite::Result<Option<Matches>> {
    let Some((inbox, _)) = mailbox::folder_with_role(conn, account, "inbox")? else {
        return Ok(None);
    };
    let matcher = Matcher::new(conditions);
    let mut select = conn.prepare_cached(concat!(
        "SELECT m.id, fm.uid, ",
        text_columns!(),
        " FROM folder_messages fm JOIN messages m ON m.id = fm.message_id WHERE fm.folder_id = ?1"
    ))?;
    let mut rows = select.query([inbox])?;
    let mut messages = Vec::new();
    while let Some(row) = rows.next()? {
        if matcher.matches(&Texts::from_row(row, 2)?) {
            messages.push((row.get(0)?, row.get(1)?));
        }
    }
    Ok(Some(Matches { inbox, messages }))
}

/// Counts the messages in the account's inbox that meet every condition.
///
/// # Errors
///
/// Returns `RuleError::Invalid` for incomplete conditions, or the database error.
pub fn count_matches(
    conn: &Connection,
    account: AccountId,
    conditions: &[Condition],
) -> Result<usize, RuleError> {
    let found = inbox_matches(conn, account, valid_conditions(conditions)?)?;
    Ok(found.map_or(0, |found| found.messages.len()))
}

/// What applying a rule to the inbox took out of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// The inbox.
    pub inbox: FolderId,
    /// The messages taken out of it.
    pub messages: Vec<MessageId>,
}

/// Applies a rule to the mail already in the inbox: takes the matching messages out of it
/// here and queues their move on the server. Run it in a transaction.
///
/// # Returns
///
/// `None` without an inbox, or when the rule's folder is gone.
///
/// # Errors
///
/// Returns the database error.
pub fn apply(conn: &Connection, rule: &RuleView) -> anyhow::Result<Option<Applied>> {
    let Some(to) = rule.folder_id else {
        return Ok(None);
    };
    let found = inbox_matches(conn, rule.account_id, rule.conditions.clone())?;
    let Some(Matches { inbox, messages }) = found else {
        return Ok(None);
    };
    let filing = Filing {
        to,
        mark_read: rule.mark_read,
        // The user was told about these when they arrived.
        quiet: false,
    };
    mailbox::take_out(conn, inbox, &messages)?;
    jobs::enqueue_filing(conn, rule.account_id, inbox, filing, &messages)?;
    Ok(Some(Applied {
        inbox,
        messages: messages.into_iter().map(|(message, _)| message).collect(),
    }))
}

/// A rule in use, ready to be checked against new mail.
struct ActiveRule {
    matcher: Matcher,
    to: FolderId,
    mark_read: bool,
    notify: bool,
}

/// The account's rules that are on and whose folder exists, in the order they are checked.
fn active(conn: &Connection, account: AccountId) -> rusqlite::Result<Vec<ActiveRule>> {
    let rules = list(conn, account)?;
    Ok(rules
        .into_iter()
        .filter(|rule| rule.enabled)
        .filter_map(|rule| {
            Some(ActiveRule {
                to: rule.folder_id?,
                matcher: Matcher::new(rule.conditions),
                mark_read: rule.mark_read,
                notify: rule.notify,
            })
        })
        .collect())
}

/// A message that just arrived in the inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Incoming {
    /// The stored message.
    pub message: MessageId,
    /// Its UID in the inbox.
    pub uid: u32,
    /// Whether it was read before rsmail saw it.
    pub seen: bool,
}

/// What the rules did with a batch of new mail.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filed {
    /// How many messages they took out of the inbox.
    pub count: usize,
    /// The messages the user should not be notified about.
    pub quiet: HashSet<MessageId>,
    /// The messages the rules mark read.
    pub read: HashSet<MessageId>,
}

/// Runs the account's rules on mail that just arrived in its inbox. A message the first
/// matching rule files is taken out of the inbox here, and its move on the server queued.
/// Run it in the transaction that stores the messages: then none is ever stored without the
/// rules having seen it, nor filed here without the server being told.
///
/// # Arguments
///
/// * `conn` - The transaction
/// * `account` - The account
/// * `inbox` - Its inbox
/// * `arrivals` - The new messages, already in the inbox here
///
/// # Errors
///
/// Returns the database error.
pub fn file_arrivals(
    conn: &Connection,
    account: AccountId,
    inbox: FolderId,
    arrivals: &[Incoming],
) -> anyhow::Result<Filed> {
    let mut filed = Filed::default();
    if arrivals.is_empty() {
        return Ok(filed);
    }
    let rules = active(conn, account)?;
    if rules.is_empty() {
        return Ok(filed);
    }
    let mut select = conn.prepare_cached(concat!(
        "SELECT ",
        text_columns!(),
        " FROM messages m WHERE m.id = ?1"
    ))?;
    // Messages that go to the same folder in the same way move together.
    let mut batches: Vec<(Filing, Vec<(MessageId, u32)>)> = Vec::new();
    for arrival in arrivals {
        let texts = select.query_row([arrival.message], |row| Texts::from_row(row, 0))?;
        let Some(rule) = rules.iter().find(|rule| rule.matcher.matches(&texts)) else {
            continue;
        };
        let filing = Filing {
            to: rule.to,
            mark_read: rule.mark_read,
            // A message read elsewhere is no news with or without the rule.
            quiet: !rule.notify && !arrival.seen,
        };
        if filing.quiet {
            filed.quiet.insert(arrival.message);
        }
        if filing.mark_read {
            filed.read.insert(arrival.message);
        }
        filed.count = filed.count.saturating_add(1);
        let moved = (arrival.message, arrival.uid);
        match batches.iter_mut().find(|(other, _)| *other == filing) {
            Some((_, messages)) => messages.push(moved),
            None => batches.push((filing, vec![moved])),
        }
    }
    for (filing, messages) in batches {
        mailbox::take_out(conn, inbox, &messages)?;
        jobs::enqueue_filing(conn, account, inbox, filing, &messages)?;
    }
    Ok(filed)
}

#[cfg(test)]
pub(crate) mod tests {
    use r2d2_sqlite::SqliteConnectionManager;
    use serde_json::{Value, json};

    use super::*;
    use crate::db::test_pool;

    /// A user's account with an inbox, a Trash and two folders, by name.
    struct Fixture {
        conn: r2d2::PooledConnection<SqliteConnectionManager>,
        user: UserId,
        account: AccountId,
    }

    impl Fixture {
        fn new() -> Self {
            let conn = test_pool().get().expect("connection");
            let user: UserId = conn
                .query_row(
                    "INSERT INTO users (username) VALUES ('joe') RETURNING id",
                    [],
                    |row| row.get(0),
                )
                .expect("user");
            let account: AccountId = conn
                .query_row(
                    "INSERT INTO accounts (user_id, label, email, login, password_enc, \
                     imap_host, imap_port, smtp_host, smtp_port) VALUES (?1, 'joe', \
                     'joe@example.com', 'joe', X'', 'imap', 993, 'smtp', 465) RETURNING id",
                    [user],
                    |row| row.get(0),
                )
                .expect("account");
            let fixture = Self {
                conn,
                user,
                account,
            };
            fixture.folder("INBOX", "Inbox", Some("inbox"));
            fixture.folder("INBOX.Trash", "Trash", Some("trash"));
            fixture.folder("INBOX.News", "News", None);
            fixture.folder("INBOX.Club", "Club", None);
            fixture
        }

        fn conn(&self) -> &Connection {
            &self.conn
        }

        fn folder(&self, name: &str, label: &str, role: Option<&str>) {
            self.conn()
                .execute(
                    "INSERT INTO folders (account_id, name, display_name, depth, position, \
                     role) VALUES (?1, ?2, ?3, 0, 0, ?4)",
                    params![self.account, name, label, role],
                )
                .expect("folder");
        }

        fn folder_id(&self, name: &str) -> FolderId {
            folder_id(self.conn(), name)
        }

        /// Stores a message in the inbox under `uid`.
        fn message(&self, uid: u32, from: (&str, &str), to: &str, subject: &str) -> MessageId {
            let conn = self.conn();
            let id: MessageId = conn
                .query_row(
                    "INSERT INTO messages (account_id, message_id, date, subject, from_name, \
                     from_addr, to_addrs, cc_addrs, snippet, has_attachments, size) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '', '', 0, 1) \
                     RETURNING id",
                    params![
                        self.account,
                        format!("{uid}@x"),
                        uid,
                        subject,
                        from.0,
                        from.1,
                        to
                    ],
                    |row| row.get(0),
                )
                .expect("message");
            conn.execute(
                "INSERT INTO folder_messages (folder_id, uid, message_id, date, flags) \
                 VALUES (?1, ?2, ?3, 0, 0)",
                params![folder_id(conn, "INBOX"), uid, id],
            )
            .expect("linked");
            id
        }

        fn add(&self, folder: &str, conditions: &Value) -> RuleView {
            add_rule(
                self.conn(),
                self.account,
                folder,
                &json!({ "conditions": conditions }),
            )
        }

        fn create(&self, input: Value) -> Result<RuleView, RuleError> {
            let input = serde_json::from_value(input).expect("a rule form");
            create(self.conn(), self.user, self.account, &input)
        }

        fn arrive(&self, messages: &[(MessageId, u32)]) -> Filed {
            let arrivals: Vec<Incoming> = messages
                .iter()
                .map(|&(message, uid)| Incoming {
                    message,
                    uid,
                    seen: false,
                })
                .collect();
            let inbox = self.folder_id("INBOX");
            file_arrivals(self.conn(), self.account, inbox, &arrivals).expect("filed")
        }

        /// The queued moves: the UIDs, and the folder they go to.
        fn queued(&self) -> Vec<(Value, Value)> {
            self.conn()
                .prepare("SELECT payload FROM jobs ORDER BY id")
                .expect("query prepares")
                .query_map([], |row| row.get::<_, String>(0))
                .expect("query runs")
                .map(|payload| {
                    let job: Value =
                        serde_json::from_str(&payload.expect("row read")).expect("a job");
                    let uids = job["messages"]
                        .as_array()
                        .expect("messages")
                        .iter()
                        .map(|message| message[1].clone())
                        .collect();
                    (Value::Array(uids), job["to"].clone())
                })
                .collect()
        }

        /// The UIDs in the inbox.
        fn in_inbox(&self) -> Vec<u32> {
            self.conn()
                .prepare("SELECT uid FROM folder_messages WHERE folder_id = ?1 ORDER BY uid")
                .expect("query prepares")
                .query_map([self.folder_id("INBOX")], |row| row.get(0))
                .expect("query runs")
                .collect::<Result<_, _>>()
                .expect("rows read")
        }
    }

    fn folder_id(conn: &Connection, name: &str) -> FolderId {
        conn.query_row("SELECT id FROM folders WHERE name = ?1", [name], |row| {
            row.get(0)
        })
        .expect("folder exists")
    }

    /// Adds a rule filing mail in the folder named `folder`; `form` holds the rest of the
    /// form. Other modules' tests use it too.
    pub(crate) fn add_rule(
        conn: &Connection,
        account: AccountId,
        folder: &str,
        form: &Value,
    ) -> RuleView {
        let mut form = form.clone();
        form["folder_id"] = json!(folder_id(conn, folder));
        let input: RuleInput = serde_json::from_value(form).expect("a rule form");
        let user: UserId = conn
            .query_row(
                "SELECT user_id FROM accounts WHERE id = ?1",
                [account],
                |row| row.get(0),
            )
            .expect("owner");
        create(conn, user, account, &input).expect("rule added")
    }

    fn condition(field: &str, how: &str, text: &str) -> Value {
        json!({ "field": field, "how": how, "text": text })
    }

    /// Whether one condition matches a message from Ann Lee to Joe, with Bob in copy.
    fn matches(field: &str, how: &str, text: &str) -> bool {
        let message = Texts {
            from: "ann lee <ann@example.com>".to_owned(),
            to: "joe@example.com, \"stone, bob\" <bob@example.org>".to_owned(),
            subject: "weekly digest: été".to_owned(),
        };
        let condition = serde_json::from_value(condition(field, how, text)).expect("a condition");
        Matcher::new(vec![condition]).matches(&message)
    }

    #[test]
    fn conditions_compare_names_addresses_and_subjects_in_any_case() {
        assert!(matches("from", "contains", "ANN@"));
        assert!(matches("from", "contains", "@example.com"));
        assert!(matches("from", "is", "Ann@Example.com"));
        assert!(matches("from", "is", "Ann Lee"));
        assert!(!matches("from", "is", "ann"));
        assert!(!matches("from", "contains", "bob"));
        assert!(matches("to", "contains", "bob@"));
        assert!(matches("to", "is", "bob@example.org"));
        assert!(matches("to", "is", "Stone, Bob"));
        assert!(!matches("to", "is", "ob@example.org"));
        assert!(matches("subject", "contains", "Digest"));
        assert!(matches("subject", "is", "Weekly digest: ÉTÉ"));
        assert!(!matches("subject", "is", "weekly digest"));
    }

    #[test]
    fn a_rule_without_readable_conditions_matches_nothing() {
        let fixture = Fixture::new();
        let rule = fixture.add("INBOX.News", &json!([condition("from", "contains", "a")]));
        fixture
            .conn()
            .execute(
                "UPDATE rules SET conditions = '[{\"field\":\"size\",\"how\":\"over\"}]' \
                 WHERE id = ?1",
                [rule.id],
            )
            .expect("changed");
        let message = fixture.message(5, ("Ann", "ann@example.com"), "joe@example.com", "Hi");

        assert_eq!(fixture.arrive(&[(message, 5)]), Filed::default());
        assert_eq!(fixture.in_inbox(), [5]);
    }

    #[test]
    fn incomplete_forms_are_refused() {
        let fixture = Fixture::new();
        let news = fixture.folder_id("INBOX.News");
        let good = condition("from", "contains", "ann");
        let refusal = |conditions: Value, folder: Value| {
            fixture
                .create(json!({ "conditions": conditions, "folder_id": folder }))
                .expect_err("refused")
                .to_string()
        };

        assert_eq!(refusal(json!([]), json!(news)), "Add a condition.");
        assert_eq!(
            refusal(json!([condition("from", "is", "  ")]), json!(news)),
            "Enter the text to look for."
        );
        assert!(
            refusal(
                json!([condition("from", "is", &"é".repeat(201))]),
                json!(news)
            )
            .contains("200")
        );
        assert!(refusal(json!(vec![good.clone(); 11]), json!(news)).contains("10 conditions"));
        let inbox = fixture.folder_id("INBOX");
        assert!(refusal(json!([good.clone()]), json!(inbox)).contains("other than the inbox"));
        assert!(refusal(json!([good.clone()]), json!(999)).contains("Choose a folder"));
        assert!(
            fixture
                .create(json!({
                    "conditions": [condition("from", "is", &"é".repeat(200))], "folder_id": news
                }))
                .is_ok(),
            "200 characters, though 400 bytes"
        );
    }

    #[test]
    fn an_account_can_have_100_rules() {
        let fixture = Fixture::new();
        let form = json!({
            "conditions": [condition("from", "contains", "ann")],
            "folder_id": fixture.folder_id("INBOX.News")
        });
        for _ in 0..MAX_RULES {
            fixture.create(form.clone()).expect("added");
        }

        let refused = fixture.create(form).expect_err("one too many");

        assert!(refused.to_string().contains("100 rules"));
    }

    #[test]
    fn the_first_rule_that_matches_files_a_message() {
        let fixture = Fixture::new();
        let ann = json!([condition("from", "contains", "ann")]);
        let digest = json!([
            condition("from", "contains", "ann"),
            condition("subject", "contains", "digest")
        ]);
        fixture.add("INBOX.Club", &digest);
        fixture.add("INBOX.News", &ann);
        let from = ("Ann", "ann@example.com");
        let plain = fixture.message(5, from, "joe@example.com", "Lunch?");
        let weekly = fixture.message(6, from, "joe@example.com", "Weekly digest");
        let other = fixture.message(7, ("Bob", "bob@example.org"), "joe@example.com", "Digest");
        let another = fixture.message(8, from, "joe@example.com", "Dinner?");

        let filed = fixture.arrive(&[(plain, 5), (weekly, 6), (other, 7), (another, 8)]);

        let (news, club) = (
            json!(fixture.folder_id("INBOX.News")),
            json!(fixture.folder_id("INBOX.Club")),
        );
        assert_eq!(filed.count, 3);
        assert_eq!(filed.quiet, HashSet::from([plain, weekly, another]));
        assert_eq!(fixture.in_inbox(), [7]);
        assert_eq!(
            fixture.queued(),
            [(json!([5, 8]), news), (json!([6]), club)],
            "what goes the same way moves together"
        );
        let total: u32 = fixture
            .conn()
            .query_row(
                "SELECT total FROM folders WHERE name = 'INBOX'",
                [],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(total, 1);
    }

    #[test]
    fn a_rule_can_notify_and_mail_read_elsewhere_never_does() {
        let fixture = Fixture::new();
        let form = |text: &str, notify: bool| json!({ "conditions": [condition("subject", "contains", text)], "notify": notify });
        add_rule(
            fixture.conn(),
            fixture.account,
            "INBOX.News",
            &form("loud", true),
        );
        add_rule(
            fixture.conn(),
            fixture.account,
            "INBOX.News",
            &form("calm", false),
        );
        let from = ("Ann", "ann@example.com");
        let loud = fixture.message(5, from, "", "Loud");
        let calm = fixture.message(6, from, "", "Calm");
        let read = fixture.message(7, from, "", "Calm, read");

        let arrivals = [(loud, 5, false), (calm, 6, false), (read, 7, true)]
            .map(|(message, uid, seen)| Incoming { message, uid, seen });
        let inbox = fixture.folder_id("INBOX");
        let filed =
            file_arrivals(fixture.conn(), fixture.account, inbox, &arrivals).expect("filed");

        assert_eq!(filed.count, 3);
        assert_eq!(filed.quiet, HashSet::from([calm]));
    }

    #[test]
    fn rules_that_are_off_or_whose_folder_is_gone_are_passed_over() {
        let fixture = Fixture::new();
        let ann = json!([condition("from", "contains", "ann")]);
        let off = fixture.add("INBOX.News", &ann);
        fixture.add("INBOX.Club", &ann);
        set_enabled(fixture.conn(), fixture.user, off.id, false).expect("switched off");
        fixture
            .conn()
            .execute("DELETE FROM folders WHERE name = 'INBOX.Club'", [])
            .expect("folder deleted");
        let from = ("Ann", "ann@example.com");
        let message = fixture.message(5, from, "", "Hi");

        let while_gone = fixture.arrive(&[(message, 5)]);
        let paused = list(fixture.conn(), fixture.account).expect("listed");
        // Another app makes the folder again: it has a new id, but the same name.
        fixture.folder("INBOX.Club", "Club", None);
        let when_back = fixture.arrive(&[(message, 5)]);

        assert_eq!(while_gone.count, 0);
        assert!(!paused[0].enabled);
        assert_eq!(paused[1].folder_id, None);
        assert_eq!(
            paused[1].folder, "Club",
            "still named, to say which is gone"
        );
        assert_eq!(when_back.count, 1);
    }

    #[test]
    fn mail_filed_in_trash_is_marked_read() {
        let fixture = Fixture::new();

        let rule = fixture.add(
            "INBOX.Trash",
            &json!([condition("from", "contains", "ann")]),
        );
        let news = fixture.add("INBOX.News", &json!([condition("from", "contains", "a")]));

        assert!(rule.mark_read);
        assert!(!news.mark_read);
    }

    #[test]
    fn rules_are_changed_reordered_and_deleted_by_their_owner_only() {
        let fixture = Fixture::new();
        let stranger: UserId = fixture
            .conn()
            .query_row(
                "INSERT INTO users (username) VALUES ('eve') RETURNING id",
                [],
                |row| row.get(0),
            )
            .expect("user");
        let ids: Vec<RuleId> = ["a", "b", "c"]
            .iter()
            .map(|text| {
                fixture
                    .add("INBOX.News", &json!([condition("from", "contains", text)]))
                    .id
            })
            .collect();
        let conn = fixture.conn();
        let form = |text: &str| -> RuleInput {
            serde_json::from_value(json!({
                "conditions": [condition("subject", "is", text)],
                "folder_id": folder_id(conn, "INBOX.Club"), "notify": true
            }))
            .expect("a rule form")
        };
        let order =
            |rules: &[RuleView]| -> Vec<RuleId> { rules.iter().map(|rule| rule.id).collect() };

        let user = fixture.user;
        let up = shift(conn, user, ids[2], Direction::Up).expect("moved");
        let still_first = shift(conn, user, ids[0], Direction::Up).expect("stays");
        let down = shift(conn, user, ids[0], Direction::Down).expect("moved");
        set_enabled(conn, user, ids[2], false).expect("switched off");
        let changed = update(conn, user, ids[2], &form(" Dues ")).expect("changed");
        delete(conn, user, ids[1]).expect("deleted");
        let left = list(conn, fixture.account).expect("listed");

        assert_eq!(order(&up), [ids[0], ids[2], ids[1]]);
        assert_eq!(order(&still_first), order(&up));
        assert_eq!(order(&down), [ids[2], ids[0], ids[1]]);
        assert_eq!(changed.folder, "Club");
        assert_eq!(changed.conditions[0].text, "Dues");
        assert!(changed.notify && !changed.enabled, "a change leaves it off");
        assert_eq!(order(&left), [ids[2], ids[0]]);
        let refused = [
            update(conn, stranger, ids[0], &form("x")).map(drop),
            set_enabled(conn, stranger, ids[0], false),
            shift(conn, stranger, ids[0], Direction::Down).map(drop),
            delete(conn, stranger, ids[0]),
        ];
        assert!(
            refused
                .iter()
                .all(|outcome| matches!(outcome, Err(RuleError::NotFound)))
        );
        assert_eq!(list(conn, fixture.account).expect("listed"), left);
    }

    #[test]
    fn a_rule_can_be_applied_to_the_mail_already_in_the_inbox() {
        let fixture = Fixture::new();
        let ann = ("Ann", "ann@example.com");
        let first = fixture.message(5, ann, "", "One");
        fixture.message(6, ("Bob", "bob@example.org"), "", "Two");
        let third = fixture.message(7, ann, "", "Three");
        let conditions = json!([condition("from", "is", "ann@example.com")]);
        let parsed: Vec<Condition> =
            serde_json::from_value(conditions.clone()).expect("conditions");

        let count = count_matches(fixture.conn(), fixture.account, &parsed).expect("counted");
        let rule = fixture.add("INBOX.News", &conditions);
        let applied = apply(fixture.conn(), &rule)
            .expect("applied")
            .expect("an inbox and a folder");
        let after = count_matches(fixture.conn(), fixture.account, &parsed).expect("counted");

        assert_eq!(count, 2);
        assert_eq!(applied.inbox, fixture.folder_id("INBOX"));
        assert_eq!(
            applied.messages.into_iter().collect::<HashSet<_>>(),
            HashSet::from([first, third])
        );
        assert_eq!(after, 0);
        assert_eq!(fixture.in_inbox(), [6]);
        assert_eq!(fixture.queued().len(), 1);
    }
}
