//! The error type of HTTP handlers and its conversion into an HTTP response.

use rouille::Response;
use rouille::input::json::JsonError;
use serde::Serialize;
use thiserror::Error;

use crate::accounts::AccountError;
use crate::compose::ComposeError;
use crate::drafts::DraftError;
use crate::folders::Refusal;
use crate::notifications::NotificationError;
use crate::rules::RuleError;
use crate::settings::SettingsError;

/// Why a request failed. Every handler returns `Result<Response, AppError>`, and this one
/// conversion turns the error into a status code and a JSON body.
#[derive(Debug, Error)]
pub enum AppError {
    /// No user identity was supplied by the proxy.
    #[error("not signed in")]
    Unauthorized,
    /// The request did not come through the trusted proxy, or failed the Origin check.
    #[error("forbidden")]
    Forbidden,
    /// No such route, or the resource belongs to another user.
    #[error("not found")]
    NotFound,
    /// The request was malformed; the message is shown to the user.
    #[error("{0}")]
    BadRequest(String),
    /// The request clashes with the resource's state (a draft being sent); the message is
    /// shown to the user.
    #[error("{0}")]
    Conflict(String),
    /// A server-side failure. Logged in full; the browser sees a generic message.
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<Refusal> for AppError {
    fn from(refusal: Refusal) -> Self {
        Self::BadRequest(refusal.to_string())
    }
}

impl From<rusqlite::Error> for AppError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Internal(error.into())
    }
}

impl From<r2d2::Error> for AppError {
    fn from(error: r2d2::Error) -> Self {
        Self::Internal(error.into())
    }
}

impl From<JsonError> for AppError {
    fn from(error: JsonError) -> Self {
        Self::BadRequest(format!("invalid request body: {error}"))
    }
}

impl From<SettingsError> for AppError {
    fn from(error: SettingsError) -> Self {
        match error {
            SettingsError::Invalid(message) => Self::BadRequest(message.to_owned()),
            SettingsError::Database(error) => error.into(),
        }
    }
}

impl From<NotificationError> for AppError {
    fn from(error: NotificationError) -> Self {
        match error {
            NotificationError::Invalid(message) => Self::BadRequest(message.to_owned()),
            NotificationError::Database(error) => error.into(),
            NotificationError::Crypto(error) => Self::Internal(error.into()),
        }
    }
}

impl From<AccountError> for AppError {
    fn from(error: AccountError) -> Self {
        match error {
            AccountError::Invalid(message) => Self::BadRequest(message.to_owned()),
            AccountError::NotFound => Self::NotFound,
            AccountError::Database(error) => error.into(),
            AccountError::Crypto(error) => Self::Internal(error.into()),
        }
    }
}

impl From<DraftError> for AppError {
    fn from(error: DraftError) -> Self {
        match error {
            DraftError::NotFound => Self::NotFound,
            DraftError::Conflict(message) => Self::Conflict(message.to_owned()),
            DraftError::Compose(
                error @ (ComposeError::BadAddress(_) | ComposeError::NoRecipients),
            ) => Self::BadRequest(error.to_string()),
            DraftError::Compose(error) => Self::Internal(error.into()),
            DraftError::Database(error) => error.into(),
        }
    }
}

impl From<RuleError> for AppError {
    fn from(error: RuleError) -> Self {
        match error {
            RuleError::Invalid(message) => Self::BadRequest(message.to_owned()),
            RuleError::NotFound => Self::NotFound,
            RuleError::Database(error) => error.into(),
            RuleError::Json(error) => Self::Internal(error.into()),
        }
    }
}

/// JSON body of an error response: `{"error": "..."}`.
#[derive(Serialize)]
struct ErrorBody<'a> {
    error: &'a str,
}

impl From<AppError> for Response {
    fn from(error: AppError) -> Self {
        let status = match &error {
            AppError::Unauthorized => 401,
            AppError::Forbidden => 403,
            AppError::NotFound => 404,
            AppError::BadRequest(_) => 400,
            AppError::Conflict(_) => 409,
            AppError::Internal(cause) => {
                // `{:#}` prints the whole anyhow context chain on one line.
                tracing::error!("request failed: {cause:#}");
                500
            }
        };
        let message = match &error {
            AppError::Internal(_) => "internal server error".to_owned(),
            other => other.to_string(),
        };
        Response::json(&ErrorBody { error: &message }).with_status_code(status)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    fn body_of(response: Response) -> String {
        let (mut reader, _) = response.data.into_reader_and_size();
        let mut body = String::new();
        reader.read_to_string(&mut body).expect("body readable");
        body
    }

    #[test]
    fn client_errors_keep_their_message() {
        let response = Response::from(AppError::BadRequest("Enter the IMAP server.".into()));

        assert_eq!(response.status_code, 400);
        assert_eq!(body_of(response), r#"{"error":"Enter the IMAP server."}"#);
    }

    #[test]
    fn internal_errors_hide_details() {
        let response = Response::from(AppError::Internal(anyhow::anyhow!("disk on fire")));

        assert_eq!(response.status_code, 500);
        assert_eq!(body_of(response), r#"{"error":"internal server error"}"#);
    }

    #[test]
    fn account_errors_map_to_statuses() {
        assert!(matches!(
            AppError::from(AccountError::Invalid("bad")),
            AppError::BadRequest(message) if message == "bad"
        ));
        assert!(matches!(
            AppError::from(AccountError::NotFound),
            AppError::NotFound
        ));
    }
}
