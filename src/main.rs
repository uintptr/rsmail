//! rsmail: self-hosted webmail that syncs in the background.

mod accounts;
mod auth;
mod cache;
mod compose;
mod config;
mod crypto;
mod db;
mod display;
mod drafts;
mod error;
mod events;
mod extract;
mod folders;
mod idle;
mod jobs;
mod mail;
mod mailbox;
mod mime;
mod notifications;
mod notify;
mod pushes;
mod remote;
mod rules;
mod search;
mod server;
mod services;
mod settings;
mod sync;
mod traced;
mod unsubscribe;
mod web;

use std::env;
use std::sync::Arc;

use anyhow::Context;
use tracing_subscriber::EnvFilter;

use crate::cache::PartCache;
use crate::config::{Args, Config};
use crate::crypto::SecretCipher;
use crate::events::EventBus;
use crate::jobs::Workers;
use crate::mail::LiveConnector;
use crate::notify::Notifier;
use crate::search::{Opened, SearchIndex};
use crate::services::Services;
use crate::web::AppState;

/// Points out settings that would make the browser's requests fail: the address to open,
/// which peers are accepted, and a local URL whose port does not match.
fn log_access(config: &Config) {
    let bind = config.bind;
    tracing::info!(
        "open rsmail at {} (RSMAIL_PUBLIC_URL)",
        config.public_origin
    );
    if !bind.ip().is_loopback() {
        let proxies: Vec<String> = config
            .trusted_proxies
            .iter()
            .map(ToString::to_string)
            .collect();
        tracing::info!(
            "only connections from RSMAIL_TRUSTED_PROXIES ({}) are accepted",
            proxies.join(", ")
        );
    }
    // Without a proxy in front, the browser's port is the listening port.
    let local = ["://localhost", "://127.0.0.1", "://[::1]"]
        .iter()
        .any(|host| config.public_origin.contains(host));
    let port_suffix = format!(":{}", bind.port());
    if local && !config.public_origin.ends_with(&port_suffix) {
        tracing::warn!(
            "RSMAIL_PUBLIC_URL ({}) does not use port {}: the browser's requests will be \
             refused",
            config.public_origin,
            bind.port()
        );
    }
}

fn main() -> anyhow::Result<()> {
    // rsmail runs itself as a child process to read the text of an attachment.
    if env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == extract::CHILD_COMMAND)
    {
        return extract::run_child();
    }
    // .env first: its variables are the fallbacks of the flags parsed next. A missing .env
    // is fine (Docker passes variables directly); an unreadable one is not.
    if let Err(error) = dotenvy::dotenv()
        && !error.not_found()
    {
        return Err(error).context("reading .env");
    }
    let args = Args::from_command_line();
    tracing_subscriber::fmt()
        .with_env_filter(
            // html5ever (inside ammonia) warns about every table quirk in mail HTML.
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,html5ever=error")),
        )
        .init();

    // First, so the logs say which release ran even when the settings below are refused.
    tracing::info!("starting rsmail {}", web::VERSION);
    let config = Config::from_args(args).context("invalid configuration")?;
    log_access(&config);
    if let Some(user) = &config.dev_user {
        tracing::warn!("RSMAIL_DEV_USER is set: requests without Remote-User act as {user:?}");
    }
    let (notifier, notices) = Notifier::new();
    let cache = PartCache::new(config.cache_dir.clone(), config.cache_limit)
        .with_context(|| format!("creating {}", config.cache_dir.display()))?;
    let (search, opened) = SearchIndex::open(&config.search_dir).with_context(|| {
        format!(
            "opening the search index in {}",
            config.search_dir.display()
        )
    })?;
    let services = Arc::new(Services {
        pool: db::open(&config.db_path)?,
        cipher: SecretCipher::new(&config.secret_key),
        events: EventBus::default(),
        connector: Box::new(LiveConnector::new().context("setting up TLS")?),
        notifier,
        cache,
        search,
        readable: config.attachment_text.clone(),
    });
    if opened == Opened::Empty {
        let queued = search::queue_all(&*services.pool.get()?).context("queueing messages")?;
        search::mark_queued(&config.search_dir)?;
        tracing::info!(messages = queued, "building the search index");
    }
    search::spawn_indexer(Arc::clone(&services))?;
    // Files of messages deleted since the last run.
    let swept = services
        .cache
        .sweep(&*services.pool.get()?)
        .context("cleaning the attachment cache")?;
    if swept > 0 {
        tracing::info!(swept, "deleted cached attachments nothing refers to");
    }
    notify::spawn(Arc::clone(&services), config.public_origin.clone(), notices)
        .context("starting the notifier")?;
    let workers = Workers::new(Arc::clone(&services));

    let bind = config.bind;
    let state = AppState::new(config, services, Arc::clone(&workers));
    let server = server::Server::bind(bind).with_context(|| format!("cannot listen on {bind}"))?;
    tracing::info!("listening on {bind}");
    // Only now that the port is ours: a second copy that cannot listen never logs in to the
    // mail servers or takes jobs off the queue.
    workers.resume().context("resuming queued jobs")?;
    // The closure moves `state` into the server, which calls it on one thread per request.
    server.run(move |request| web::handle(&state, request));
    Ok(())
}
