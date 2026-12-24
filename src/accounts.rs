//! Mail accounts: validating the account form, storing accounts (with encrypted
//! passwords) and the view of an account sent to the browser.

use rusqlite::{Connection, OptionalExtension, Row, params};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::crypto::{CryptoError, SecretCipher};
use crate::db::{AccountId, UserId};
use crate::notifications;
use crate::remote::Quota;

/// Columns read into an [`AccountView`], in the order `view_from_row` expects. A macro rather
/// than a `const` so `concat!` can build each SQL string at compile time.
macro_rules! view_columns {
    () => {
        "id, label, email, display_name, login, imap_host, imap_port, smtp_host, smtp_port, \
         checked_at, last_error, \
         (SELECT coalesce(sum(unread), 0) FROM folders \
          WHERE folders.account_id = accounts.id AND folders.role = 'inbox'), signature, \
         quota_used, quota_limit"
    };
}

/// Why an account operation failed.
#[derive(Debug, Error)]
pub enum AccountError {
    /// The form is incomplete or invalid; the message is shown to the user.
    #[error("{0}")]
    Invalid(&'static str),
    /// No such account for this user.
    #[error("account not found")]
    NotFound,
    /// A database error.
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    /// The stored password could not be encrypted or decrypted.
    #[error(transparent)]
    Crypto(#[from] CryptoError),
}

/// The account form as submitted by the browser.
#[derive(Debug, Deserialize)]
pub struct AccountInput {
    /// Name shown in the account switcher; defaults to the email address.
    #[serde(default)]
    label: String,
    email: String,
    /// Name used in the From header.
    #[serde(default)]
    display_name: String,
    /// IMAP and SMTP user name; defaults to the email address.
    #[serde(default)]
    login: String,
    /// Required when creating. When editing, empty or absent keeps the stored password.
    #[serde(default)]
    password: Option<SecretString>,
    imap_host: String,
    imap_port: u16,
    smtp_host: String,
    smtp_port: u16,
    /// Added to new messages and replies, in Markdown.
    #[serde(default)]
    signature: String,
}

/// An [`AccountInput`] that passed validation, trimmed and with defaults filled in. It
/// borrows from the input, so validation copies nothing.
struct ValidInput<'a> {
    label: &'a str,
    email: &'a str,
    display_name: Option<&'a str>,
    login: &'a str,
    password: Option<&'a SecretString>,
    imap_host: &'a str,
    imap_port: u16,
    smtp_host: &'a str,
    smtp_port: u16,
    signature: &'a str,
}

fn non_empty(value: &str) -> Option<&str> {
    Some(value.trim()).filter(|value| !value.is_empty())
}

impl AccountInput {
    fn validate(&self) -> Result<ValidInput<'_>, AccountError> {
        let email = self.email.trim();
        if !email.contains('@') {
            return Err(AccountError::Invalid("Enter the account's email address."));
        }
        let imap_host =
            non_empty(&self.imap_host).ok_or(AccountError::Invalid("Enter the IMAP server."))?;
        let smtp_host =
            non_empty(&self.smtp_host).ok_or(AccountError::Invalid("Enter the SMTP server."))?;
        if self.imap_port == 0 || self.smtp_port == 0 {
            return Err(AccountError::Invalid("Ports must be between 1 and 65535."));
        }
        Ok(ValidInput {
            label: non_empty(&self.label).unwrap_or(email),
            email,
            display_name: non_empty(&self.display_name),
            login: non_empty(&self.login).unwrap_or(email),
            // Passwords are not trimmed: spaces can be part of them.
            password: self
                .password
                .as_ref()
                .filter(|password| !password.expose_secret().is_empty()),
            imap_host,
            imap_port: self.imap_port,
            smtp_host,
            smtp_port: self.smtp_port,
            // Leading blank lines are kept out; its own line breaks are its own.
            signature: self.signature.trim_matches(['\n', '\r']).trim_end(),
        })
    }
}

/// Whether rsmail can log in to an account, as of its last connection check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AccountStatus {
    /// A check is queued or running.
    Checking,
    /// The last check logged in to both IMAP and SMTP.
    Connected,
    /// The last check failed.
    Failed {
        /// What went wrong, for the user.
        message: String,
    },
}

impl AccountStatus {
    fn from_columns(checked_at: Option<i64>, last_error: Option<String>) -> Self {
        match (checked_at, last_error) {
            (_, Some(message)) => Self::Failed { message },
            (Some(_), None) => Self::Connected,
            (None, None) => Self::Checking,
        }
    }
}

/// An account as shown to its owner. It never includes the password.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccountView {
    id: AccountId,
    label: String,
    email: String,
    display_name: Option<String>,
    login: String,
    imap_host: String,
    imap_port: u16,
    smtp_host: String,
    smtp_port: u16,
    status: AccountStatus,
    /// Unread messages in the inbox, for the account switcher.
    unread: u32,
    /// Added to new messages and replies, in Markdown.
    signature: String,
    /// How full the mailbox is, when its server says.
    quota: Option<Quota>,
}

impl AccountView {
    /// The account's id.
    pub fn id(&self) -> AccountId {
        self.id
    }

    /// The account's current status.
    #[cfg(test)]
    pub fn status(&self) -> &AccountStatus {
        &self.status
    }
}

fn view_from_row(row: &Row<'_>) -> rusqlite::Result<AccountView> {
    Ok(AccountView {
        id: row.get(0)?,
        label: row.get(1)?,
        email: row.get(2)?,
        display_name: row.get(3)?,
        login: row.get(4)?,
        imap_host: row.get(5)?,
        imap_port: row.get(6)?,
        smtp_host: row.get(7)?,
        smtp_port: row.get(8)?,
        status: AccountStatus::from_columns(row.get(9)?, row.get(10)?),
        unread: row.get(11)?,
        signature: row.get(12)?,
        quota: quota_from_columns(row.get(13)?, row.get(14)?),
    })
}

/// A stored quota. The `?` on an `Option` returns `None` from the function, like `?` on a
/// `Result` returns the error: no quota unless both columns hold sensible numbers.
fn quota_from_columns(used: Option<i64>, limit: Option<i64>) -> Option<Quota> {
    let used = u64::try_from(used?).ok()?;
    let limit = u64::try_from(limit?).ok().filter(|limit| *limit > 0)?;
    Some(Quota { used, limit })
}

/// What a worker needs to log in to an account's servers.
#[derive(Debug)]
pub struct Credentials {
    /// The account they belong to.
    pub account: AccountId,
    /// IMAP and SMTP user name.
    pub login: String,
    /// Decrypted password; redacted in `Debug` output and zeroed when dropped.
    pub password: SecretString,
    /// IMAP server, reached over TLS.
    pub imap_host: String,
    /// IMAP port, usually 993.
    pub imap_port: u16,
    /// SMTP server.
    pub smtp_host: String,
    /// SMTP port: 465 means implicit TLS, anything else means STARTTLS.
    pub smtp_port: u16,
}

/// Encryption context of an account's password: a fixed label plus the row id. It is built
/// on the stack, so sealing allocates nothing extra.
fn password_context(id: AccountId) -> [u8; 24] {
    let mut context = [0; 24];
    let (label, number) = context.split_at_mut(16);
    label.copy_from_slice(b"account-password");
    number.copy_from_slice(&i64::from(id).to_le_bytes());
    context
}

fn store_password(
    conn: &Connection,
    cipher: &SecretCipher,
    id: AccountId,
    password: &SecretString,
) -> Result<(), AccountError> {
    let sealed = cipher.encrypt(password.expose_secret().as_bytes(), &password_context(id))?;
    conn.prepare_cached("UPDATE accounts SET password_enc = ?2 WHERE id = ?1")?
        .execute(params![id, sealed])?;
    Ok(())
}

/// Lists a user's accounts, oldest first.
///
/// # Errors
///
/// Returns the database error if the query fails.
pub fn list(conn: &Connection, user: UserId) -> rusqlite::Result<Vec<AccountView>> {
    conn.prepare_cached(concat!(
        "SELECT ",
        view_columns!(),
        " FROM accounts WHERE user_id = ?1 ORDER BY id"
    ))?
    .query_map([user], view_from_row)?
    .collect()
}

/// Creates an account with its password encrypted. Run it inside a transaction: the row is
/// inserted first because the password's encryption context needs the new row id. Its
/// notification settings start as a copy of the user's newest other account's.
///
/// # Arguments
///
/// * `conn` - Connection or transaction to write with
/// * `cipher` - Encrypts the password
/// * `user` - The owner
/// * `input` - The submitted form; a password is required
///
/// # Returns
///
/// The new account, in the `Checking` state.
///
/// # Errors
///
/// Returns `AccountError::Invalid` for an incomplete form, and database or crypto errors.
pub fn create(
    conn: &Connection,
    cipher: &SecretCipher,
    user: UserId,
    input: &AccountInput,
) -> Result<AccountView, AccountError> {
    let valid = input.validate()?;
    let password = valid
        .password
        .ok_or(AccountError::Invalid("Enter the account's password."))?;
    let account = conn
        .prepare_cached(concat!(
            "INSERT INTO accounts (user_id, label, email, display_name, login, password_enc, \
             imap_host, imap_port, smtp_host, smtp_port, signature) \
             VALUES (?1, ?2, ?3, ?4, ?5, X'', ?6, ?7, ?8, ?9, ?10) RETURNING ",
            view_columns!()
        ))?
        .query_row(
            params![
                user,
                valid.label,
                valid.email,
                valid.display_name,
                valid.login,
                valid.imap_host,
                valid.imap_port,
                valid.smtp_host,
                valid.smtp_port,
                valid.signature
            ],
            view_from_row,
        )?;
    store_password(conn, cipher, account.id, password)?;
    notifications::inherit(conn, user, account.id)?;
    Ok(account)
}

/// Updates an account and resets its status to `Checking`. A missing or empty password in
/// `input` keeps the stored one.
///
/// # Arguments
///
/// * `conn` - Connection or transaction to write with
/// * `cipher` - Encrypts a new password
/// * `user` - The owner; other users' accounts are not found
/// * `id` - The account to change
/// * `input` - The submitted form
///
/// # Returns
///
/// The updated account.
///
/// # Errors
///
/// Returns `AccountError::NotFound` if the user has no such account,
/// `AccountError::Invalid` for an invalid form, and database or crypto errors.
pub fn update(
    conn: &Connection,
    cipher: &SecretCipher,
    user: UserId,
    id: AccountId,
    input: &AccountInput,
) -> Result<AccountView, AccountError> {
    let valid = input.validate()?;
    let account = conn
        .prepare_cached(concat!(
            "UPDATE accounts SET label = ?3, email = ?4, display_name = ?5, login = ?6, \
             imap_host = ?7, imap_port = ?8, smtp_host = ?9, smtp_port = ?10, \
             signature = ?11, checked_at = NULL, last_error = NULL \
             WHERE id = ?1 AND user_id = ?2 RETURNING ",
            view_columns!()
        ))?
        .query_row(
            params![
                id,
                user,
                valid.label,
                valid.email,
                valid.display_name,
                valid.login,
                valid.imap_host,
                valid.imap_port,
                valid.smtp_host,
                valid.smtp_port,
                valid.signature
            ],
            view_from_row,
        )
        .optional()?
        .ok_or(AccountError::NotFound)?;
    if let Some(password) = valid.password {
        store_password(conn, cipher, id, password)?;
    }
    Ok(account)
}

/// Deletes an account and, through foreign keys, everything stored for it.
///
/// # Errors
///
/// Returns `AccountError::NotFound` if the user has no such account, or a database error.
pub fn delete(conn: &Connection, user: UserId, id: AccountId) -> Result<(), AccountError> {
    let deleted = conn
        .prepare_cached("DELETE FROM accounts WHERE id = ?1 AND user_id = ?2")?
        .execute(params![id, user])?;
    if deleted == 0 {
        return Err(AccountError::NotFound);
    }
    Ok(())
}

/// Whether `user` has the account `id`.
///
/// # Errors
///
/// Returns the database error if the query fails.
pub fn owns(conn: &Connection, user: UserId, id: AccountId) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT 1 FROM accounts WHERE id = ?1 AND user_id = ?2")?
        .exists(params![id, user])
}

/// The name an account has in the switcher.
///
/// # Returns
///
/// `None` if the account does not exist.
///
/// # Errors
///
/// Returns the database error if the query fails.
pub fn label(conn: &Connection, id: AccountId) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT label FROM accounts WHERE id = ?1")?
        .query_row([id], |row| row.get(0))
        .optional()
}

/// The owner of an account, or `None` if it was deleted.
///
/// # Errors
///
/// Returns the database error if the query fails.
pub fn owner(conn: &Connection, id: AccountId) -> rusqlite::Result<Option<UserId>> {
    conn.prepare_cached("SELECT user_id FROM accounts WHERE id = ?1")?
        .query_row([id], |row| row.get(0))
        .optional()
}

/// Loads an account's login details and decrypts its password, for a worker.
///
/// # Errors
///
/// Returns `AccountError::NotFound` if the account was deleted, `AccountError::Crypto` if
/// the password cannot be decrypted (for example after `RSMAIL_SECRET_KEY` changed), or a
/// database error.
pub fn credentials(
    conn: &Connection,
    cipher: &SecretCipher,
    id: AccountId,
) -> Result<Credentials, AccountError> {
    let (sealed, mut credentials) = conn
        .prepare_cached(
            "SELECT password_enc, login, imap_host, imap_port, smtp_host, smtp_port \
             FROM accounts WHERE id = ?1",
        )?
        .query_row([id], |row| {
            let sealed: Vec<u8> = row.get(0)?;
            let credentials = Credentials {
                account: id,
                login: row.get(1)?,
                password: SecretString::default(),
                imap_host: row.get(2)?,
                imap_port: row.get(3)?,
                smtp_host: row.get(4)?,
                smtp_port: row.get(5)?,
            };
            Ok((sealed, credentials))
        })
        .optional()?
        .ok_or(AccountError::NotFound)?;
    credentials.password = cipher.decrypt(&sealed, &password_context(id))?;
    Ok(credentials)
}

/// Saves the result of a connection check.
///
/// # Arguments
///
/// * `conn` - Connection to write with
/// * `id` - The checked account
/// * `error` - `None` if the check passed, otherwise the message to show
///
/// # Returns
///
/// The account's owner and new status, or `None` if the account was deleted meanwhile.
///
/// # Errors
///
/// Returns the database error if the update fails.
pub fn record_check(
    conn: &Connection,
    id: AccountId,
    error: Option<&str>,
) -> rusqlite::Result<Option<(UserId, AccountStatus)>> {
    let owner = conn
        .prepare_cached(
            "UPDATE accounts SET checked_at = unixepoch(), last_error = ?2 \
             WHERE id = ?1 RETURNING user_id",
        )?
        .query_row(params![id, error], |row| row.get(0))
        .optional()?;
    Ok(owner.map(|user| {
        let status = match error {
            Some(message) => AccountStatus::Failed {
                message: message.to_owned(),
            },
            None => AccountStatus::Connected,
        };
        (user, status)
    }))
}

/// Saves an account's quota as its server last reported it, `None` for no storage limit.
///
/// # Returns
///
/// Whether it differs from the one stored before; `false` for a deleted account.
///
/// # Errors
///
/// Returns the database error if the update fails.
pub fn record_quota(
    conn: &Connection,
    id: AccountId,
    quota: Option<Quota>,
) -> rusqlite::Result<bool> {
    // SQLite integers are signed. Past i64::MAX bytes (8 EiB) every mailbox is the same.
    let column = |bytes: u64| i64::try_from(bytes).unwrap_or(i64::MAX);
    let used = quota.map(|quota| column(quota.used));
    let limit = quota.map(|quota| column(quota.limit));
    // `IS NOT` compares NULLs as values, where `!=` would give NULL (not true).
    let changed = conn
        .prepare_cached(
            "UPDATE accounts SET quota_used = ?2, quota_limit = ?3 \
             WHERE id = ?1 AND (quota_used IS NOT ?2 OR quota_limit IS NOT ?3)",
        )?
        .execute(params![id, used, limit])?;
    Ok(changed > 0)
}

#[cfg(test)]
mod tests {
    use secrecy::SecretBox;
    use serde_json::json;

    use super::*;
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

    fn input(overrides: serde_json::Value) -> AccountInput {
        let mut form = json!({
            "label": "",
            "email": " joe@gmail.com ",
            "display_name": "Joe",
            "login": "",
            "password": "app pass word",
            "imap_host": "imap.gmail.com",
            "imap_port": 993,
            "smtp_host": "smtp.gmail.com",
            "smtp_port": 465
        });
        if let (Some(form), serde_json::Value::Object(overrides)) =
            (form.as_object_mut(), overrides)
        {
            form.extend(overrides);
        }
        serde_json::from_value(form).expect("form deserializes")
    }

    #[test]
    fn create_fills_defaults_and_encrypts_the_password() {
        let conn = test_connection();
        let owner = user(&conn, "joe");

        let account = create(&conn, &cipher(), owner, &input(json!({}))).expect("created");
        let stored: Vec<u8> = conn
            .query_row("SELECT password_enc FROM accounts", [], |row| row.get(0))
            .expect("row exists");
        let creds = credentials(&conn, &cipher(), account.id()).expect("decrypts");

        assert_eq!(account.label, "joe@gmail.com");
        assert_eq!(account.login, "joe@gmail.com");
        assert_eq!(account.status, AccountStatus::Checking);
        assert!(!stored.windows(4).any(|window| window == b"pass"));
        assert_eq!(creds.password.expose_secret(), "app pass word");
        assert_eq!((creds.imap_port, creds.smtp_port), (993, 465));
    }

    #[test]
    fn create_rejects_incomplete_forms() {
        let conn = test_connection();
        let owner = user(&conn, "joe");
        let cases = [
            json!({"email": "not-an-address"}),
            json!({"imap_host": "  "}),
            json!({"smtp_port": 0}),
            json!({"password": ""}),
        ];

        for case in cases {
            let result = create(&conn, &cipher(), owner, &input(case.clone()));
            assert!(matches!(result, Err(AccountError::Invalid(_))), "{case}");
        }
    }

    #[test]
    fn update_keeps_password_unless_a_new_one_is_given() {
        let conn = test_connection();
        let owner = user(&conn, "joe");
        let id = create(&conn, &cipher(), owner, &input(json!({})))
            .expect("created")
            .id();
        record_check(&conn, id, None).expect("checked");

        let renamed = update(
            &conn,
            &cipher(),
            owner,
            id,
            &input(json!({"label": "Personal", "password": null})),
        )
        .expect("updated");
        let kept = credentials(&conn, &cipher(), id).expect("decrypts");
        update(
            &conn,
            &cipher(),
            owner,
            id,
            &input(json!({"password": "new"})),
        )
        .expect("updated");
        let changed = credentials(&conn, &cipher(), id).expect("decrypts");

        assert_eq!(renamed.label, "Personal");
        assert_eq!(renamed.status, AccountStatus::Checking);
        assert_eq!(kept.password.expose_secret(), "app pass word");
        assert_eq!(changed.password.expose_secret(), "new");
    }

    #[test]
    fn users_cannot_see_or_change_each_others_accounts() {
        let conn = test_connection();
        let joe = user(&conn, "joe");
        let anna = user(&conn, "anna");
        let id = create(&conn, &cipher(), joe, &input(json!({})))
            .expect("created")
            .id();

        assert_eq!(list(&conn, anna).expect("listed").first(), None);
        assert!(matches!(
            update(&conn, &cipher(), anna, id, &input(json!({}))),
            Err(AccountError::NotFound)
        ));
        assert!(matches!(
            delete(&conn, anna, id),
            Err(AccountError::NotFound)
        ));
        assert_eq!(list(&conn, joe).expect("listed").len(), 1);
    }

    #[test]
    fn delete_removes_the_account() {
        let conn = test_connection();
        let owner = user(&conn, "joe");
        let id = create(&conn, &cipher(), owner, &input(json!({})))
            .expect("created")
            .id();

        delete(&conn, owner, id).expect("deleted");

        assert_eq!(list(&conn, owner).expect("listed").first(), None);
        assert!(matches!(
            credentials(&conn, &cipher(), id),
            Err(AccountError::NotFound)
        ));
    }

    #[test]
    fn record_check_sets_status_and_reports_owner() {
        let conn = test_connection();
        let owner = user(&conn, "joe");
        let id = create(&conn, &cipher(), owner, &input(json!({})))
            .expect("created")
            .id();

        let failed = record_check(&conn, id, Some("IMAP: bad password")).expect("recorded");
        let listed_failed = list(&conn, owner).expect("listed");
        let passed = record_check(&conn, id, None).expect("recorded");
        delete(&conn, owner, id).expect("deleted");
        let gone = record_check(&conn, id, None).expect("recorded");

        let expected_failure = AccountStatus::Failed {
            message: "IMAP: bad password".to_owned(),
        };
        assert_eq!(failed, Some((owner, expected_failure.clone())));
        assert_eq!(
            listed_failed.first().map(AccountView::status),
            Some(&expected_failure)
        );
        assert_eq!(passed, Some((owner, AccountStatus::Connected)));
        assert_eq!(gone, None);
    }

    #[test]
    fn a_quota_is_kept_and_reported_only_when_it_changes() {
        let conn = test_connection();
        let owner = user(&conn, "joe");
        let id = create(&conn, &cipher(), owner, &input(json!({})))
            .expect("created")
            .id();
        let quota = Quota {
            used: 6_000_000_000,
            limit: 16_000_000_000,
        };
        let listed = |conn: &Connection| {
            let accounts = list(conn, owner).expect("listed");
            serde_json::to_value(&accounts[0]).expect("serializes")["quota"].clone()
        };

        let unknown = listed(&conn);
        let first = record_quota(&conn, id, Some(quota)).expect("recorded");
        let again = record_quota(&conn, id, Some(quota)).expect("recorded");
        let shown = listed(&conn);
        let dropped = record_quota(&conn, id, None).expect("recorded");
        let gone_again = record_quota(&conn, id, None).expect("recorded");
        let hidden = listed(&conn);

        assert_eq!(unknown, json!(null));
        assert!(first);
        assert!(!again);
        assert_eq!(
            shown,
            json!({"used": 6_000_000_000_u64, "limit": 16_000_000_000_u64})
        );
        assert!(dropped);
        assert!(!gone_again);
        assert_eq!(hidden, json!(null));
    }

    #[test]
    fn status_serializes_with_a_state_tag() {
        let failed = AccountStatus::Failed {
            message: "nope".to_owned(),
        };

        assert_eq!(
            serde_json::to_value(&failed).expect("serializes"),
            json!({"state": "failed", "message": "nope"})
        );
        assert_eq!(
            serde_json::to_value(AccountStatus::Checking).expect("serializes"),
            json!({"state": "checking"})
        );
    }
}
