//! Live updates: workers publish events, and every open browser tab of the affected user
//! receives them over a WebSocket.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use rouille::websocket::Websocket;
use serde::Serialize;

use crate::accounts::AccountStatus;
use crate::db::{AccountId, DraftId, FolderId, MessageId, UserId};
use crate::mailbox::Arrival;
use crate::remote::Quota;

/// How often an idle WebSocket gets a ping, so proxies do not close it as idle.
const KEEPALIVE: Duration = Duration::from_secs(30);
const PING: &str = r#"{"type":"ping"}"#;

/// Something the browser should know about. Serialized as JSON with a `type` field.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event<'a> {
    /// An account's connection check finished.
    AccountStatus {
        /// The checked account.
        account_id: AccountId,
        /// Its new status.
        status: &'a AccountStatus,
    },
    /// A sync pass of an account started.
    SyncStarted {
        /// The account.
        account_id: AccountId,
    },
    /// A sync pass ended; the folder list may have changed.
    SyncFinished {
        /// The account.
        account_id: AccountId,
        /// Why the pass failed, if it did.
        error: Option<&'a str>,
    },
    /// Stored messages, counts or the color of a folder changed.
    MailboxChanged {
        /// The folder's account.
        account_id: AccountId,
        /// The folder.
        folder_id: FolderId,
    },
    /// Unread mail arrived in an inbox; the browser may show a notification.
    NewMail {
        /// The account.
        account_id: AccountId,
        /// Its inbox.
        folder_id: FolderId,
        /// The new messages, newest first.
        messages: &'a [Arrival],
    },
    /// Parts of a message were downloaded (an attachment, the images its HTML shows), or
    /// could not be.
    PartsReady {
        /// The message's account.
        account_id: AccountId,
        /// The message.
        message_id: MessageId,
        /// The parts' sections.
        sections: &'a [String],
        /// Why the download failed, if it did.
        error: Option<&'a str>,
    },
    /// A message's whole header block was downloaded, or could not be.
    HeadersReady {
        /// The message's account.
        account_id: AccountId,
        /// The message.
        message_id: MessageId,
        /// Why the download failed, if it did.
        error: Option<&'a str>,
    },
    /// A message was read again from the server; the reader shows the new version.
    MessageChanged {
        /// The message's account.
        account_id: AccountId,
        /// The message.
        message_id: MessageId,
    },
    /// A draft was sent, or could not be (it is a draft again, with the reason).
    SendResult {
        /// The draft's account.
        account_id: AccountId,
        /// The draft.
        draft_id: DraftId,
        /// Why it could not be sent, if it could not.
        error: Option<&'a str>,
    },
    /// A request to stop a list's mail was made, or could not be.
    UnsubscribeResult {
        /// The message's account.
        account_id: AccountId,
        /// The message whose list it was.
        message_id: MessageId,
        /// Why it could not be made, if it could not.
        error: Option<&'a str>,
    },
    /// A folder was created, renamed or deleted as the user asked, or could not be.
    FolderResult {
        /// The folder's account.
        account_id: AccountId,
        /// What the tab that asked called its request, to know the answer by.
        request: &'a str,
        /// The folder; `None` for one that could not be created.
        folder_id: Option<FolderId>,
        /// Why it could not be done, if it could not.
        error: Option<&'a str>,
    },
    /// A test push requested from the notifications dialog was sent, or failed.
    NtfyResult {
        /// The account whose settings it tried.
        account_id: AccountId,
        /// Why it failed, if it did.
        error: Option<&'a str>,
    },
    /// The user's messages are waiting to be added to the search index: a backlog that
    /// lasts, as after a start that rebuilds the index. Sent every 2 seconds while it
    /// lasts, then once with 0 when it is gone.
    Indexing {
        /// How many of the user's messages wait.
        messages: usize,
    },
    /// The text of an account's attachments is being read for search, over several
    /// batches. Sent before each batch, then once with 0 when reading stops: everything
    /// was read, the day's allowance is spent, or a download failed.
    ReadingAttachments {
        /// The account.
        account_id: AccountId,
        /// How many attachments are left to read, the coming batch included.
        left: usize,
    },
    /// The mail server reported a different quota for an account after a sync.
    QuotaChanged {
        /// The account.
        account_id: AccountId,
        /// How full its mailbox is; `None` when the server reports no storage limit.
        quota: Option<Quota>,
    },
}

/// Delivers events to each user's open WebSocket sessions.
#[derive(Default)]
pub struct EventBus {
    // A Mutex rather than an RwLock: publishing also writes (it drops closed sessions), so
    // nearly every access would take the write lock anyway.
    subscribers: Mutex<HashMap<UserId, Vec<Sender<Arc<str>>>>>,
}

impl EventBus {
    /// Registers a new session for `user`.
    ///
    /// # Returns
    ///
    /// A receiver of the user's events, as JSON text. Dropping it ends the subscription.
    pub fn subscribe(&self, user: UserId) -> Receiver<Arc<str>> {
        let (sender, receiver) = mpsc::channel();
        self.subscribers
            .lock()
            // A panic in another thread while holding the lock cannot leave this map
            // inconsistent, so keep using it rather than propagating the panic.
            .unwrap_or_else(PoisonError::into_inner)
            .entry(user)
            .or_default()
            .push(sender);
        receiver
    }

    /// Sends `event` to every session of `user`, and forgets sessions that have closed.
    ///
    /// # Arguments
    ///
    /// * `user` - Whose sessions receive the event
    /// * `event` - The event; it is serialized once and shared by all sessions
    pub fn publish(&self, user: UserId, event: &Event<'_>) {
        let mut subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(senders) = subscribers.get_mut(&user) else {
            return;
        };
        let message: Arc<str> = match serde_json::to_string(event) {
            Ok(json) => json.into(),
            Err(error) => {
                tracing::error!("could not serialize event: {error}");
                return;
            }
        };
        // `send` fails only when the session's receiver is gone, i.e. the tab closed.
        senders.retain(|sender| sender.send(Arc::clone(&message)).is_ok());
        if senders.is_empty() {
            subscribers.remove(&user);
        }
    }
}

/// Forwards a session's events to its WebSocket on a new thread, until either side closes.
///
/// # Arguments
///
/// * `upgraded` - Yields the WebSocket once rouille has switched protocols
/// * `events` - The session's subscription from [`EventBus::subscribe`]
pub fn spawn_live_session(upgraded: Receiver<Websocket>, events: Receiver<Arc<str>>) {
    let spawned = thread::Builder::new()
        .name("live-session".to_owned())
        .spawn(move || {
            // rouille hands over the socket after sending the 101 response. If the upgrade
            // fails, the sender is dropped and `recv` returns an error.
            let Ok(mut socket) = upgraded.recv() else {
                return;
            };
            loop {
                let sent = match events.recv_timeout(KEEPALIVE) {
                    Ok(message) => socket.send_text(&message),
                    Err(RecvTimeoutError::Timeout) => socket.send_text(PING),
                    Err(RecvTimeoutError::Disconnected) => return,
                };
                if sent.is_err() {
                    return;
                }
            }
        });
    if let Err(error) = spawned {
        tracing::error!("could not start live session thread: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn users() -> (UserId, UserId) {
        (
            "1".parse().expect("valid id"),
            "2".parse().expect("valid id"),
        )
    }

    fn account_id() -> AccountId {
        "5".parse().expect("valid id")
    }

    #[test]
    fn events_reach_only_the_users_sessions() {
        let bus = EventBus::default();
        let (joe, anna) = users();
        let joe_tab = bus.subscribe(joe);
        let joe_other_tab = bus.subscribe(joe);
        let anna_tab = bus.subscribe(anna);

        bus.publish(
            joe,
            &Event::AccountStatus {
                account_id: account_id(),
                status: &AccountStatus::Connected,
            },
        );

        let expected = r#"{"type":"account_status","account_id":5,"status":{"state":"connected"}}"#;
        assert_eq!(joe_tab.try_recv().as_deref().ok(), Some(expected));
        assert_eq!(joe_other_tab.try_recv().as_deref().ok(), Some(expected));
        assert!(anna_tab.try_recv().is_err());
    }

    #[test]
    fn closed_sessions_are_forgotten() {
        let bus = EventBus::default();
        let (joe, _) = users();
        drop(bus.subscribe(joe));
        let event = Event::AccountStatus {
            account_id: account_id(),
            status: &AccountStatus::Checking,
        };

        bus.publish(joe, &event);

        let subscribers = bus.subscribers.lock().expect("lock not poisoned");
        assert!(!subscribers.contains_key(&joe));
    }
}
