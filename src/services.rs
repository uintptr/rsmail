//! Shared handles used by both request threads and background workers.

use crate::cache::PartCache;
use crate::crypto::SecretCipher;
use crate::db::Pool;
use crate::events::EventBus;
use crate::mail::MailConnector;
use crate::notify::Notifier;

/// Everything request handlers and workers share. It is created once at startup and passed
/// around in an `Arc` (a thread-safe shared pointer), never through globals.
pub struct Services {
    /// Database connections.
    pub pool: Pool,
    /// Seals and opens stored passwords.
    pub cipher: SecretCipher,
    /// Delivers live updates to browsers.
    pub events: EventBus,
    /// Connects to mail servers. A trait object, so tests can use a fake.
    pub connector: Box<dyn MailConnector>,
    /// Queues pushes for the notifier thread.
    pub notifier: Notifier,
    /// Downloaded attachments and inline images.
    pub cache: PartCache,
}
