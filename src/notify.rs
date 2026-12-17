//! New-mail pushes through ntfy. One background thread sends them, so a slow or
//! unreachable ntfy server never holds up a sync.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

use secrecy::ExposeSecret;
use serde::Serialize;
use thiserror::Error;

use crate::db::UserId;
use crate::events::Event;
use crate::mailbox::Arrival;
use crate::services::Services;
use crate::settings::{self, Detail, NtfyTarget, SettingsError};

/// Longest time one push may take, connection included.
const PUSH_TIMEOUT: Duration = Duration::from_secs(10);
/// Messages named one by one in a push about several; the rest are counted.
const LISTED: usize = 5;
/// Longest sender or subject in a push, in characters. ntfy caps a message at 4 KiB.
const MAX_FIELD: usize = 120;

/// Something to push to a user's phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// Unread mail arrived in an inbox.
    NewMail {
        /// The account's owner.
        user: UserId,
        /// The account's name in the switcher.
        account: String,
        /// The new messages, newest first.
        arrivals: Vec<Arrival>,
    },
    /// The user asked for a test push from the settings dialog.
    Test {
        /// Who asked.
        user: UserId,
    },
}

impl Notice {
    fn user(&self) -> UserId {
        match self {
            Self::NewMail { user, .. } | Self::Test { user } => *user,
        }
    }
}

/// Hands notices to the notifier thread. Sending never blocks.
pub struct Notifier {
    sender: Sender<Notice>,
}

impl Notifier {
    /// Creates the channel between the sync workers and the notifier thread.
    ///
    /// # Returns
    ///
    /// The sending side, and the receiving side for [`spawn`].
    pub fn new() -> (Self, Receiver<Notice>) {
        let (sender, receiver) = mpsc::channel();
        (Self { sender }, receiver)
    }

    /// Queues a notice for the notifier thread.
    pub fn send(&self, notice: Notice) {
        if self.sender.send(notice).is_err() {
            tracing::warn!("the notifier thread is gone; a push was dropped");
        }
    }
}

/// Why a push failed. The message is shown to the user after a test push.
#[derive(Debug, Error)]
enum PushError {
    #[error("pushes are not set up: enter an ntfy server and topic, then save")]
    NotSetUp,
    #[error("ntfy: {0}")]
    Http(#[from] ureq::Error),
    #[error("reading settings: {0}")]
    Settings(#[from] SettingsError),
    #[error("database pool: {0}")]
    Pool(#[from] r2d2::Error),
    #[error("encoding the push: {0}")]
    Json(#[from] serde_json::Error),
}

/// The JSON body ntfy accepts at its root URL.
#[derive(Debug, Serialize)]
struct Push<'a> {
    topic: &'a str,
    title: String,
    message: String,
    /// Opened when the notification is tapped.
    #[serde(skip_serializing_if = "str::is_empty")]
    click: &'a str,
}

/// Shortens text to `MAX_FIELD` characters, marking the cut.
fn clip(text: &str) -> String {
    // `char_indices().nth(n)` finds the byte offset of the n-th character, so the cut
    // never splits a multi-byte UTF-8 sequence (which would panic).
    match text.char_indices().nth(MAX_FIELD) {
        Some((cut, _)) => format!("{}...", &text[..cut]),
        None => text.to_owned(),
    }
}

fn subject_or_placeholder(subject: &str) -> String {
    if subject.trim().is_empty() {
        "(no subject)".to_owned()
    } else {
        clip(subject)
    }
}

fn messages_word(count: usize) -> &'static str {
    if count == 1 { "message" } else { "messages" }
}

/// The title and text of a push.
fn compose(notice: &Notice, detail: Detail) -> (String, String) {
    let (account, arrivals) = match notice {
        Notice::Test { .. } => {
            return (
                "rsmail".to_owned(),
                "Test push: new-mail notifications will arrive here.".to_owned(),
            );
        }
        Notice::NewMail {
            account, arrivals, ..
        } => (account, arrivals),
    };
    let count = arrivals.len();
    match (detail, arrivals.as_slice()) {
        (Detail::Full, [only]) => (clip(&only.from), subject_or_placeholder(&only.subject)),
        (Detail::Full, _) => {
            let mut lines: Vec<String> = arrivals
                .iter()
                .take(LISTED)
                .map(|arrival| {
                    format!(
                        "{}: {}",
                        clip(&arrival.from),
                        subject_or_placeholder(&arrival.subject)
                    )
                })
                .collect();
            if count > LISTED {
                lines.push(format!("and {} more", count - LISTED));
            }
            (
                format!("{count} new messages in {}", clip(account)),
                lines.join("\n"),
            )
        }
        (Detail::Count, _) => (
            "New mail".to_owned(),
            format!("{count} new {} in {}", messages_word(count), clip(account)),
        ),
    }
}

fn post(agent: &ureq::Agent, target: &NtfyTarget, push: &Push<'_>) -> Result<(), PushError> {
    let body = serde_json::to_string(push)?;
    let mut request = agent
        .post(format!("{}/", target.url))
        .header("Content-Type", "application/json");
    if let Some(token) = &target.token {
        request = request.header("Authorization", format!("Bearer {}", token.expose_secret()));
    }
    // An error status (401, 403, 429, ...) comes back as `Err`.
    request.send(body)?;
    Ok(())
}

fn deliver(
    services: &Services,
    agent: &ureq::Agent,
    public_origin: &str,
    notice: &Notice,
) -> Result<(), PushError> {
    let target = settings::ntfy_target(&*services.pool.get()?, &services.cipher, notice.user())?;
    let Some(target) = target else {
        return match notice {
            Notice::Test { .. } => Err(PushError::NotSetUp),
            // Pushes are off for this user.
            Notice::NewMail { .. } => Ok(()),
        };
    };
    let (title, message) = compose(notice, target.detail);
    let push = Push {
        topic: &target.topic,
        title,
        message,
        click: public_origin,
    };
    post(agent, &target, &push)
}

fn run(services: &Services, public_origin: &str, notices: &Receiver<Notice>) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(PUSH_TIMEOUT))
        .build()
        .into();
    // `iter` ends when every sender is gone, i.e. never while the server runs.
    for notice in notices {
        let outcome = deliver(services, &agent, public_origin, &notice);
        if let Notice::Test { user } = notice {
            let error = outcome.as_ref().err().map(ToString::to_string);
            services.events.publish(
                user,
                &Event::NtfyResult {
                    error: error.as_deref(),
                },
            );
        } else if let Err(error) = outcome {
            tracing::warn!(user = ?notice.user(), "push failed: {error}");
        }
    }
}

/// Starts the notifier thread.
///
/// # Arguments
///
/// * `services` - Shared handles (settings are read from the database per push)
/// * `public_origin` - Opened when a push is tapped
/// * `notices` - The receiving side from [`Notifier::new`]
///
/// # Errors
///
/// Returns an error if the thread cannot be started.
pub fn spawn(
    services: Arc<Services>,
    public_origin: String,
    notices: Receiver<Notice>,
) -> std::io::Result<()> {
    thread::Builder::new()
        .name("notifier".to_owned())
        .spawn(move || run(&services, &public_origin, &notices))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    use secrecy::SecretString;

    use super::*;
    use crate::db::MessageId;

    fn arrival(id: i64, from: &str, subject: &str) -> Arrival {
        Arrival {
            id: MessageId::from(id),
            from: from.to_owned(),
            subject: subject.to_owned(),
        }
    }

    fn new_mail(arrivals: Vec<Arrival>) -> Notice {
        Notice::NewMail {
            user: UserId::from(1),
            account: "Work".to_owned(),
            arrivals,
        }
    }

    #[test]
    fn one_message_shows_sender_and_subject() {
        let notice = new_mail(vec![arrival(1, "Ann", "")]);

        assert_eq!(
            compose(&notice, Detail::Full),
            ("Ann".to_owned(), "(no subject)".to_owned())
        );
        assert_eq!(
            compose(&notice, Detail::Count),
            ("New mail".to_owned(), "1 new message in Work".to_owned())
        );
    }

    #[test]
    fn many_messages_are_listed_then_counted() {
        let arrivals = (1..=7)
            .map(|n| arrival(n, &format!("Sender {n}"), &"x".repeat(200)))
            .collect();

        let (title, message) = compose(&new_mail(arrivals), Detail::Full);

        assert_eq!(title, "7 new messages in Work");
        let lines: Vec<&str> = message.lines().collect();
        assert_eq!(lines.len(), 6);
        assert!(lines[0].starts_with("Sender 1: xxx") && lines[0].ends_with("..."));
        assert_eq!(lines[5], "and 2 more");
    }

    #[test]
    fn clipping_respects_character_boundaries() {
        let text = "é".repeat(MAX_FIELD + 1);

        let clipped = clip(&text);

        assert_eq!(clipped.chars().count(), MAX_FIELD + 3);
    }

    /// Accepts one HTTP request and answers 200.
    ///
    /// # Returns
    ///
    /// The server's URL, and a thread that yields the request's head and body.
    fn one_shot_server() -> (String, thread::JoinHandle<(String, String)>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener binds");
        let url = format!("http://{}", listener.local_addr().expect("bound address"));
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("request arrives");
            let mut reader = BufReader::new(stream);
            let mut head = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("header line");
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().expect("length");
                }
                if line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).expect("body");
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .expect("response sent");
            (head, String::from_utf8(body).expect("UTF-8 body"))
        });
        (url, server)
    }

    #[test]
    fn a_push_is_posted_as_json_with_the_token() {
        let (url, server) = one_shot_server();
        let target = NtfyTarget {
            url,
            topic: "mail".to_owned(),
            token: Some(SecretString::from("tk_abc")),
            detail: Detail::Full,
        };
        let push = Push {
            topic: &target.topic,
            title: "Ann".to_owned(),
            message: "Lunch?".to_owned(),
            click: "https://mail.example.com",
        };
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(PUSH_TIMEOUT))
            .build()
            .into();

        post(&agent, &target, &push).expect("pushed");

        let (head, body) = server.join().expect("server thread finishes");
        // Header names are case-insensitive; HTTP libraries differ in how they send them.
        let head = head.to_ascii_lowercase();
        assert!(head.starts_with("post / http/1.1"), "{head}");
        assert!(head.contains("authorization: bearer tk_abc"), "{head}");
        let json: serde_json::Value = serde_json::from_str(&body).expect("JSON body");
        assert_eq!(
            json,
            serde_json::json!({
                "topic": "mail", "title": "Ann", "message": "Lunch?",
                "click": "https://mail.example.com"
            })
        );
    }
}
