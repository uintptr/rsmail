//! rsmail: self-hosted webmail that syncs in the background.

mod accounts;
mod auth;
mod config;
mod crypto;
mod db;
mod error;
mod events;
mod jobs;
mod mail;
mod services;
mod web;

use std::sync::Arc;

use anyhow::Context;
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::crypto::SecretCipher;
use crate::events::EventBus;
use crate::jobs::Workers;
use crate::mail::LiveProbe;
use crate::services::Services;
use crate::web::AppState;

fn main() -> anyhow::Result<()> {
    // A missing .env is fine (Docker passes variables directly); an unreadable one is not.
    if let Err(error) = dotenvy::dotenv()
        && !error.not_found()
    {
        return Err(error).context("reading .env");
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let config = Config::from_env().context("invalid configuration")?;
    if let Some(user) = &config.dev_user {
        tracing::warn!("RSMAIL_DEV_USER is set: requests without Remote-User act as {user:?}");
    }
    let services = Arc::new(Services {
        pool: db::open(&config.db_path)?,
        cipher: SecretCipher::new(&config.secret_key),
        events: EventBus::default(),
        probe: Box::new(LiveProbe::new().context("setting up TLS")?),
    });
    let workers = Workers::new(Arc::clone(&services));
    workers.resume().context("resuming queued jobs")?;

    let bind = config.bind;
    let state = AppState::new(config, services, workers);
    // The closure moves `state` into the server; rouille calls it on one thread per request.
    let server = rouille::Server::new(bind, move |request| web::handle(&state, request))
        .map_err(|error| anyhow::anyhow!("cannot listen on {bind}: {error}"))?;
    tracing::info!("listening on {bind}");
    server.run();
    Ok(())
}
