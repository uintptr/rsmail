//! New-mail pushes through ntfy. One background thread sends them, so a slow or
//! unreachable ntfy server never holds up a sync.

use std::fmt::Write;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use secrecy::ExposeSecret;
use serde::Serialize;
use thiserror::Error;

use crate::db::{AccountId, UserId};
use crate::events::Event;
use crate::mailbox::Arrival;
use crate::notifications::{self, Detail, NotificationError, NtfyTarget, TapOpens};
use crate::services::Services;

/// Longest time one push may take, connection included.
const PUSH_TIMEOUT: Duration = Duration::from_secs(10);
/// The waits before each new try of a push that failed for a reason that may pass (ntfy
/// down, slow, overloaded or rate-limiting): short at first, then further apart. After the
/// last, the push is dropped: one about mail that came in a quarter of an hour ago is more
/// noise than news.
const RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_mins(2),
    Duration::from_mins(10),
];
/// Most pushes waiting for another try; a failure past this is dropped. Syncs send at most
/// one push per account and pass, so only a long ntfy outage gets near it.
const MAX_WAITING: usize = 100;
/// Messages named one by one in a push about several; the rest are counted.
const LISTED: usize = 5;
/// Longest sender or subject in a push, in characters. ntfy caps a message at 4 KiB.
const MAX_FIELD: usize = 120;
/// Opens Apple Mail (iPhone, iPad, Mac); `message://%3C<Message-ID>%3E` opens a message.
const APPLE_MAIL: &str = "message://";
/// Opens the Gmail app.
const GMAIL_APP: &str = "googlegmail://";

/// Something to push to a user's phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// Unread mail arrived in an inbox.
    NewMail {
        /// The account's owner.
        user: UserId,
        /// The account, whose settings say where the push goes.
        account: AccountId,
        /// The account's name in the switcher.
        label: String,
        /// The new messages, newest first.
        arrivals: Vec<Arrival>,
    },
    /// The user asked for a test push from an account's notifications dialog.
    Test {
        /// Who asked.
        user: UserId,
        /// The account.
        account: AccountId,
    },
}

impl Notice {
    fn user(&self) -> UserId {
        match self {
            Self::NewMail { user, .. } | Self::Test { user, .. } => *user,
        }
    }

    fn account(&self) -> AccountId {
        match self {
            Self::NewMail { account, .. } | Self::Test { account, .. } => *account,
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
    #[error("pushes are off for this account: turn them on, then save")]
    Off,
    #[error("ntfy: {0}")]
    Http(#[from] ureq::Error),
    #[error("reading settings: {0}")]
    Settings(#[from] NotificationError),
    #[error("database pool: {0}")]
    Pool(#[from] r2d2::Error),
    #[error("encoding the push: {0}")]
    Json(#[from] serde_json::Error),
}

impl PushError {
    /// Whether a later try may succeed. ntfy unreachable, slow, overloaded (5xx) or
    /// rate-limiting (429) may pass. A refused topic or token (another 4xx), a malformed
    /// address, or a token that no longer decrypts fails the same way every time.
    fn may_pass(&self) -> bool {
        match self {
            Self::Http(ureq::Error::StatusCode(status)) => *status == 429 || *status >= 500,
            Self::Http(
                ureq::Error::Io(_)
                | ureq::Error::Timeout(_)
                | ureq::Error::HostNotFound
                | ureq::Error::ConnectionFailed
                | ureq::Error::Protocol(_)
                | ureq::Error::BodyStalled,
            )
            | Self::Pool(_) => true,
            Self::Http(_) | Self::Off | Self::Settings(_) | Self::Json(_) => false,
        }
    }
}

/// The JSON body ntfy accepts at its root URL.
#[derive(Debug, Serialize)]
struct Push<'a> {
    topic: &'a str,
    title: String,
    message: String,
    /// Opened when the notification is tapped.
    #[serde(skip_serializing_if = "String::is_empty")]
    click: String,
}

/// The link a push opens when tapped. Apple Mail gets the message itself when the push is
/// about one message whose Message-ID is known; it finds it if the account is set up there
/// too, and otherwise just opens.
fn click_link(notice: &Notice, open: TapOpens, public_origin: &str) -> String {
    match (open, notice) {
        (TapOpens::Rsmail, _) => public_origin.to_owned(),
        (TapOpens::Gmail, _) => GMAIL_APP.to_owned(),
        (TapOpens::Mail, Notice::NewMail { arrivals, .. }) => match arrivals.as_slice() {
            [only] => only
                .message_id
                .as_deref()
                .map_or_else(|| APPLE_MAIL.to_owned(), message_link),
            _ => APPLE_MAIL.to_owned(),
        },
        (TapOpens::Mail, Notice::Test { .. }) => APPLE_MAIL.to_owned(),
    }
}

/// Apple Mail's link to a message: its Message-ID in angle brackets, percent-encoded. Only
/// letters, digits and `-._~@` are left as they are; `+`, `/`, `=` and the rest are encoded,
/// so no reader of the link can take them for something else.
fn message_link(message_id: &str) -> String {
    let mut link = String::from("message://%3C");
    for byte in message_id.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~@".contains(&byte) {
            link.push(char::from(byte));
        } else {
            // Writing to a `String` cannot fail.
            let _ = write!(link, "%{byte:02X}");
        }
    }
    link.push_str("%3E");
    link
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
    let (label, arrivals) = match notice {
        Notice::Test { .. } => {
            return (
                "rsmail".to_owned(),
                "Test push: new-mail notifications will arrive here.".to_owned(),
            );
        }
        Notice::NewMail {
            label, arrivals, ..
        } => (label, arrivals),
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
            let more = count.saturating_sub(LISTED);
            if more > 0 {
                lines.push(format!("and {more} more"));
            }
            (
                format!("{count} new messages in {}", clip(label)),
                lines.join("\n"),
            )
        }
        (Detail::Count, _) => (
            "New mail".to_owned(),
            format!("{count} new {} in {}", messages_word(count), clip(label)),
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

/// What became of a push that did not fail.
#[derive(Debug, PartialEq, Eq)]
enum Delivered {
    /// ntfy took it. The server is kept for the log; the topic is not logged, since
    /// anyone who knows it can read the pushes.
    Sent { server: String },
    /// Pushes are off for the account, so there was nothing to send.
    Off,
}

fn deliver(
    services: &Services,
    agent: &ureq::Agent,
    public_origin: &str,
    notice: &Notice,
) -> Result<Delivered, PushError> {
    let target = notifications::target(
        &*services.pool.get()?,
        &services.cipher,
        notice.user(),
        notice.account(),
    )?;
    let Some(target) = target else {
        return match notice {
            Notice::Test { .. } => Err(PushError::Off),
            Notice::NewMail { .. } => Ok(Delivered::Off),
        };
    };
    let (title, message) = compose(notice, target.detail);
    let push = Push {
        topic: &target.topic,
        title,
        message,
        click: click_link(notice, target.open, public_origin),
    };
    post(agent, &target, &push)?;
    Ok(Delivered::Sent { server: target.url })
}

/// A push waiting for another try.
struct Retry {
    notice: Notice,
    /// How many tries failed so far.
    failures: usize,
    /// When to try again.
    due: Instant,
}

/// The notifier thread's state: what it sends with, and the pushes waiting for another try.
struct Pusher<'a> {
    services: &'a Services,
    agent: ureq::Agent,
    public_origin: &'a str,
    /// The waits between tries: `RETRY_DELAYS`, or short ones in tests.
    delays: &'a [Duration],
    waiting: Vec<Retry>,
}

impl Pusher<'_> {
    /// When the next waiting push is due; `None` without one.
    fn next_due(&self) -> Option<Instant> {
        self.waiting.iter().map(|retry| retry.due).min()
    }

    /// The user's accounts that push through `server`.
    fn accounts_on(&self, user: UserId, server: &str) -> Result<Vec<AccountId>, PushError> {
        let conn = self.services.pool.get()?;
        let accounts = notifications::accounts_on_server(&conn, user, server)
            .map_err(NotificationError::from)?;
        Ok(accounts)
    }

    /// Makes the user's pushes that wait for `server` due now, whichever account they are
    /// for: it answers again. Those for another server keep their own time, since each has
    /// only so many tries.
    fn bring_forward(&mut self, user: UserId, server: &str) {
        if self.waiting.is_empty() {
            return;
        }
        let accounts = match self.accounts_on(user, server) {
            Ok(accounts) => accounts,
            Err(error) => {
                tracing::warn!(?user, "waiting pushes stay at their own time: {error}");
                return;
            }
        };
        let now = Instant::now();
        for retry in &mut self.waiting {
            if retry.notice.user() == user && accounts.contains(&retry.notice.account()) {
                retry.due = now;
            }
        }
    }

    /// Tries a push that failed `failures` times before. A test push reports to the
    /// notifications dialog and is never tried again: the user is waiting for the answer. A
    /// new-mail push that fails for a reason that may pass waits for its next try.
    fn attempt(&mut self, notice: Notice, failures: usize) {
        let outcome = deliver(self.services, &self.agent, self.public_origin, &notice);
        let (user, account) = (notice.user(), notice.account());
        let messages = match &notice {
            Notice::NewMail { arrivals, .. } => arrivals.len(),
            Notice::Test { .. } => 0,
        };
        if let Notice::Test { .. } = notice {
            match &outcome {
                Ok(Delivered::Sent { server }) => {
                    tracing::info!(?account, %server, "test push sent");
                }
                Ok(Delivered::Off) => {}
                Err(error) => tracing::warn!(?account, "test push failed: {error}"),
            }
            let error = outcome.as_ref().err().map(ToString::to_string);
            self.services.events.publish(
                user,
                &Event::NtfyResult {
                    account_id: account,
                    error: error.as_deref(),
                },
            );
            return;
        }
        match outcome {
            Ok(Delivered::Off) => {
                tracing::info!(
                    ?account,
                    messages,
                    "no push for new mail: pushes are off for this account"
                );
            }
            Ok(Delivered::Sent { server }) => {
                tracing::info!(?account, messages, %server, failures, "push sent for new mail");
                self.bring_forward(user, &server);
            }
            Err(error) if !error.may_pass() => {
                tracing::warn!(?account, "push failed, not retried: {error}");
            }
            Err(error) => match self.delays.get(failures) {
                Some(delay) if self.waiting.len() < MAX_WAITING => {
                    tracing::warn!(?account, "push failed, trying again in {delay:?}: {error}");
                    let now = Instant::now();
                    self.waiting.push(Retry {
                        notice,
                        failures: failures.saturating_add(1),
                        due: now.checked_add(*delay).unwrap_or(now),
                    });
                }
                Some(_) => {
                    tracing::warn!(
                        ?account,
                        "push failed with too many waiting, dropped: {error}"
                    );
                }
                None => {
                    let tries = failures.saturating_add(1);
                    tracing::warn!(?account, tries, "push failed every try, dropped: {error}");
                }
            },
        }
    }

    /// Tries again every waiting push that is due.
    fn retry_due(&mut self) {
        let now = Instant::now();
        let (due, later): (Vec<Retry>, Vec<Retry>) = std::mem::take(&mut self.waiting)
            .into_iter()
            .partition(|retry| retry.due <= now);
        self.waiting = later;
        for retry in due {
            self.attempt(retry.notice, retry.failures);
        }
    }
}

/// The notifier thread: sends each notice as it comes, and in between, the pushes whose
/// next try is due.
fn run(services: &Services, public_origin: &str, notices: &Receiver<Notice>, delays: &[Duration]) {
    let mut pusher = Pusher {
        services,
        agent: ureq::Agent::config_builder()
            .timeout_global(Some(PUSH_TIMEOUT))
            .build()
            .into(),
        public_origin,
        delays,
        waiting: Vec::new(),
    };
    loop {
        // A new notice, or a timeout once the next waiting push is due.
        let received = match pusher.next_due() {
            None => notices.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(due) => notices.recv_timeout(due.saturating_duration_since(Instant::now())),
        };
        match received {
            Ok(notice) => pusher.attempt(notice, 0),
            Err(RecvTimeoutError::Timeout) => {}
            // Every sender is gone, which happens only when the server stops.
            Err(RecvTimeoutError::Disconnected) => return,
        }
        pusher.retry_due();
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
        .spawn(move || run(&services, &public_origin, &notices, &RETRY_DELAYS))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    use secrecy::SecretString;
    use serde_json::{Value, json};

    use super::*;
    use crate::accounts::{self, AccountInput};
    use crate::db::MessageId;
    use crate::jobs::tests::{account_with_password, services};

    fn arrival(id: i64, from: &str, subject: &str) -> Arrival {
        Arrival {
            id: MessageId::from(id),
            from: from.to_owned(),
            subject: subject.to_owned(),
            message_id: Some(format!("m{id}+x/y=@example.com")),
        }
    }

    fn new_mail(arrivals: Vec<Arrival>) -> Notice {
        Notice::NewMail {
            user: UserId::from(1),
            account: AccountId::from(1),
            label: "Work".to_owned(),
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
    fn tapping_opens_rsmail_or_a_mail_app_at_the_message() {
        let origin = "https://mail.example.com";
        let one = new_mail(vec![arrival(1, "Ann", "Lunch?")]);
        let two = new_mail(vec![arrival(1, "Ann", ""), arrival(2, "Bob", "")]);
        let mut unknown = arrival(3, "Cy", "");
        unknown.message_id = None;
        let without_id = new_mail(vec![unknown]);

        assert_eq!(click_link(&one, TapOpens::Rsmail, origin), origin);
        assert_eq!(click_link(&one, TapOpens::Gmail, origin), "googlegmail://");
        assert_eq!(
            click_link(&one, TapOpens::Mail, origin),
            "message://%3Cm1%2Bx%2Fy%3D@example.com%3E"
        );
        assert_eq!(click_link(&two, TapOpens::Mail, origin), "message://");
        assert_eq!(
            click_link(&without_id, TapOpens::Mail, origin),
            "message://"
        );
        assert_eq!(
            click_link(&test_push(), TapOpens::Mail, origin),
            "message://"
        );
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
            let request = read_request(&mut reader);
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .expect("response sent");
            request
        });
        (url, server)
    }

    /// Reads one HTTP request: its head (request line and headers) and its body.
    fn read_request(reader: &mut BufReader<std::net::TcpStream>) -> (String, String) {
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
        (head, String::from_utf8(body).expect("UTF-8 body"))
    }

    /// Answers one request per status of `statuses`, in order, each on its own connection.
    ///
    /// # Returns
    ///
    /// The server's URL, and each push's JSON as it is answered.
    fn scripted_server(statuses: Vec<u16>) -> (String, Receiver<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener binds");
        let url = format!("http://{}", listener.local_addr().expect("bound address"));
        let (pushes, received) = mpsc::channel();
        thread::spawn(move || {
            for status in statuses {
                let (stream, _) = listener.accept().expect("request arrives");
                let mut reader = BufReader::new(stream);
                let (_, body) = read_request(&mut reader);
                // `close`, so that the client opens a new connection for its next request.
                let answer = format!(
                    "HTTP/1.1 {status} Scripted\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
                reader
                    .get_mut()
                    .write_all(answer.as_bytes())
                    .expect("response sent");
                let push: Value = serde_json::from_str(&body).expect("JSON body");
                // The test may be done listening; that is fine.
                pushes.send(push).ok();
            }
        });
        (url, received)
    }

    /// Services whose first account pushes to `url`, topic `mail`.
    fn services_pushing_to(url: &str) -> Arc<Services> {
        let services = services();
        let (user, account) = account_with_password(&services, "right");
        push_to(&services, user, account, url);
        services
    }

    /// Turns on pushes of the account's new mail to `url`, topic `mail`.
    fn push_to(services: &Services, user: UserId, account: AccountId, url: &str) {
        let conn = services.pool.get().expect("connection");
        let form = json!({"push": true, "ntfy_url": url, "ntfy_topic": "mail"});
        let input = serde_json::from_value(form).expect("form deserializes");
        notifications::save(&conn, &services.cipher, user, account, &input).expect("saved");
    }

    /// Adds an account for `user`, the way the form does.
    fn add_account(services: &Services, user: UserId, email: &str) -> AccountId {
        let conn = services.pool.get().expect("connection");
        let input: AccountInput = serde_json::from_value(json!({
            "email": email, "password": "x",
            "imap_host": "imap.example.com", "imap_port": 993,
            "smtp_host": "smtp.example.com", "smtp_port": 465
        }))
        .expect("form deserializes");
        accounts::create(&conn, &services.cipher, user, &input)
            .expect("created")
            .id()
    }

    /// One new message in `account`, from `from`.
    fn mail_in(user: UserId, account: AccountId, from: &str) -> Notice {
        Notice::NewMail {
            user,
            account,
            label: "Mail".to_owned(),
            arrivals: vec![arrival(1, from, "Lunch?")],
        }
    }

    /// Runs the notifier thread with `delays` between tries.
    fn start(
        services: Arc<Services>,
        delays: Vec<Duration>,
    ) -> (Sender<Notice>, thread::JoinHandle<()>) {
        let (sender, receiver) = mpsc::channel();
        let notifier = thread::spawn(move || run(&services, "", &receiver, &delays));
        (sender, notifier)
    }

    /// The next push the server answered; fails the test after 5 s without one.
    fn next(pushes: &Receiver<Value>) -> Value {
        pushes
            .recv_timeout(Duration::from_secs(5))
            .expect("a push arrives")
    }

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn test_push() -> Notice {
        Notice::Test {
            user: UserId::from(1),
            account: AccountId::from(1),
        }
    }

    #[test]
    fn an_account_with_pushes_off_gets_none_and_the_test_push_says_why() {
        let services = services();
        account_with_password(&services, "right");
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(PUSH_TIMEOUT))
            .build()
            .into();

        let new_mail = deliver(
            &services,
            &agent,
            "",
            &new_mail(vec![arrival(1, "Ann", "")]),
        );
        let test = deliver(&services, &agent, "", &test_push());

        assert_eq!(new_mail.expect("not an error"), Delivered::Off);
        assert!(matches!(test, Err(PushError::Off)));
    }

    #[test]
    fn only_failures_that_may_pass_are_tried_again() {
        let http = PushError::Http;

        assert!(http(ureq::Error::StatusCode(503)).may_pass());
        assert!(http(ureq::Error::StatusCode(429)).may_pass());
        assert!(http(ureq::Error::ConnectionFailed).may_pass());
        assert!(http(ureq::Error::HostNotFound).may_pass());
        assert!(!http(ureq::Error::StatusCode(401)).may_pass());
        assert!(!http(ureq::Error::StatusCode(404)).may_pass());
        assert!(!http(ureq::Error::BadUri("x".to_owned())).may_pass());
        assert!(!PushError::Off.may_pass());
    }

    #[test]
    fn a_push_that_keeps_failing_is_tried_again_then_dropped() {
        let (url, pushes) = scripted_server(vec![503, 503, 503, 200]);
        let (sender, notifier) = start(services_pushing_to(&url), vec![ms(10), ms(20)]);

        sender
            .send(new_mail(vec![arrival(1, "Ann", "Lunch?")]))
            .expect("queued");
        let tries: Vec<Value> = (0..3).map(|_| next(&pushes)).collect();
        // Long enough for a fourth try, if there were one, to come before the test push.
        thread::sleep(ms(100));
        sender.send(test_push()).expect("queued");
        let after = next(&pushes);
        drop(sender);
        notifier.join().expect("notifier stops");

        assert!(tries.iter().all(|push| *push == tries[0]), "{tries:?}");
        assert_eq!(after["title"], "rsmail");
    }

    #[test]
    fn a_refused_push_is_not_tried_again() {
        let (url, pushes) = scripted_server(vec![404, 200]);
        let (sender, notifier) = start(services_pushing_to(&url), vec![ms(10)]);

        sender
            .send(new_mail(vec![arrival(1, "Ann", "Lunch?")]))
            .expect("queued");
        let refused = next(&pushes);
        thread::sleep(ms(100));
        sender.send(test_push()).expect("queued");
        let after = next(&pushes);
        drop(sender);
        notifier.join().expect("notifier stops");

        assert_ne!(refused["title"], "rsmail");
        assert_eq!(after["title"], "rsmail");
    }

    #[test]
    fn waiting_pushes_go_as_soon_as_ntfy_answers_again() {
        let (url, pushes) = scripted_server(vec![503, 200, 200]);
        // The first retry is a minute off: only a success can bring it forward in time.
        let (sender, notifier) = start(services_pushing_to(&url), vec![Duration::from_secs(60)]);

        sender
            .send(new_mail(vec![arrival(1, "Ann", "Lunch?")]))
            .expect("queued");
        let failed = next(&pushes);
        sender
            .send(new_mail(vec![arrival(2, "Bob", "Dinner?")]))
            .expect("queued");
        let delivered = next(&pushes);
        let retried = next(&pushes);
        drop(sender);
        notifier.join().expect("notifier stops");

        assert_ne!(delivered, failed);
        assert_eq!(retried, failed);
    }

    #[test]
    fn a_success_brings_forward_all_the_users_pushes_on_that_server_only() {
        let (url, pushes) = scripted_server(vec![503, 200, 200]);
        let (other_url, other_pushes) = scripted_server(vec![503, 200]);
        let services = services();
        let (user, work) = account_with_password(&services, "right");
        let home = add_account(&services, user, "home@example.com");
        let public = add_account(&services, user, "public@example.com");
        push_to(&services, user, work, &url);
        push_to(&services, user, home, &url);
        push_to(&services, user, public, &other_url);
        // The first retry is a minute off: only a success can bring it forward in time.
        let (sender, notifier) = start(services, vec![Duration::from_secs(60)]);
        let send = |account, from| sender.send(mail_in(user, account, from)).expect("queued");

        send(public, "Cy");
        next(&other_pushes);
        send(home, "Bob");
        let failed = next(&pushes);
        send(work, "Ann");
        let delivered = next(&pushes);
        let retried = next(&pushes);
        let other = other_pushes.recv_timeout(ms(100));
        drop(sender);
        notifier.join().expect("notifier stops");

        assert_eq!(
            (&failed["title"], &delivered["title"]),
            (&json!("Bob"), &json!("Ann"))
        );
        assert_eq!(retried, failed);
        assert!(other.is_err(), "the other server may still be down");
    }

    #[test]
    fn a_waiting_push_never_goes_to_the_next_owner_of_its_account_id() {
        let (url, received) = scripted_server(vec![503, 200, 200]);
        let services = services();
        let (joe, joes) = account_with_password(&services, "right");
        push_to(&services, joe, joes, &url);
        let mut pusher = Pusher {
            services: &services,
            agent: ureq::Agent::new_with_defaults(),
            public_origin: "",
            // Due again at once.
            delays: &[Duration::ZERO],
            waiting: Vec::new(),
        };

        pusher.attempt(mail_in(joe, joes, "Bob"), 0);
        next(&received);
        let waiting = pusher.waiting.len();
        let ann = {
            let conn = services.pool.get().expect("connection");
            accounts::delete(&conn, joe, joes).expect("deleted");
            conn.query_row(
                "INSERT INTO users (username) VALUES ('ann') RETURNING id",
                [],
                |row| row.get(0),
            )
            .expect("user inserted")
        };
        let anns = add_account(&services, ann, "ann@example.com");
        push_to(&services, ann, anns, &url);
        pusher.retry_due();
        let leaked = received.recv_timeout(ms(100));
        pusher.attempt(mail_in(ann, anns, "Cy"), 0);
        let own = next(&received);

        assert_eq!(waiting, 1);
        assert_eq!(anns, joes, "SQLite gave the id out again");
        assert!(leaked.is_err(), "{leaked:?}");
        assert!(pusher.waiting.is_empty(), "dropped, not tried again");
        assert_eq!(own["title"], "Cy");
    }

    #[test]
    fn a_push_is_posted_as_json_with_the_token() {
        let (url, server) = one_shot_server();
        let target = NtfyTarget {
            url,
            topic: "mail".to_owned(),
            token: Some(SecretString::from("tk_abc")),
            detail: Detail::Full,
            open: TapOpens::Rsmail,
        };
        let push = Push {
            topic: &target.topic,
            title: "Ann".to_owned(),
            message: "Lunch?".to_owned(),
            click: "https://mail.example.com".to_owned(),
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
