//! Piopio daemon: owns the XMPP connections and exposes them on the session bus.
//!
//! The daemon never loads GTK. It is D-Bus activatable as
//! `net.dunevent.Piopio.Daemon` and keeps running when no window is open.

mod access;
mod account;
mod activity;
mod avatars;
mod background;
mod blocking;
mod connect;
mod csi;
mod daemon;
mod disco;
mod features;
mod files;
mod jingle;
mod jingle_ft;
mod jingle_sdp;
mod login;
mod messages;
mod notify;
mod omemo;
mod omemo2;
mod pep;
mod readsync;
mod rich;
mod rooms;
mod roster;
mod session;
mod settings;
mod store;
mod wake;

use std::sync::Arc;

use anyhow::Context;
use piopio_dbus::{DAEMON_BUS_NAME, ROOT_PATH};
use tokio::sync::{Mutex, watch};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // One TLS implementation for XMPP and HTTP alike.
    let _ = rustls::crypto::ring::default_provider().install_default();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("PIOPIO_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let key = store::database_key().await?;
    let dir = store::data_dir();
    let store = store::Store::open(&dir, &key)?;
    tracing::debug!(dir = %dir.display(), "database open");

    let settings = settings::load(store.clone()).await;
    let (quit_tx, mut quit_rx) = watch::channel(false);
    let accounts = Arc::new(Mutex::new(daemon::Accounts::new(store.clone())));

    let connection = zbus::connection::Builder::session()?
        .serve_at(
            ROOT_PATH,
            daemon::Daemon::new(accounts.clone(), quit_tx.clone()),
        )?
        .serve_at(ROOT_PATH, zbus::fdo::ObjectManager)?
        .build()
        .await
        .context("could not connect to the session bus")?;

    activity::watch_ui(&connection).await?;
    let quit_tx_for_window = quit_tx;
    accounts.lock().await.load(&connection).await?;
    // Claim the name last, so activated callers find the accounts already exported.
    connection
        .request_name(DAEMON_BUS_NAME)
        .await
        .with_context(|| {
            format!("could not claim {DAEMON_BUS_NAME}; is another daemon running?")
        })?;
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        "{DAEMON_BUS_NAME} is running"
    );

    tokio::spawn(background::apply(
        connection.clone(),
        settings.start_at_login(),
    ));
    tokio::spawn(wake::watch(accounts.clone()));
    tokio::spawn(background::keep_status(
        connection.clone(),
        store.clone(),
        accounts.clone(),
    ));
    // Without Run in Background, closing the window ends the daemon too.
    if let Some(mut window) = activity::subscribe() {
        let (settings, quit) = (settings.clone(), quit_tx_for_window);
        tokio::spawn(async move {
            while window.changed().await.is_ok() {
                if !*window.borrow() && !settings.run_in_background() {
                    tracing::info!("window closed and not running in the background");
                    let _ = quit.send(true);
                }
            }
        });
    }

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = quit_rx.wait_for(|quit| *quit) => tracing::info!("quit requested over D-Bus"),
        _ = tokio::signal::ctrl_c() => tracing::info!("interrupted"),
        _ = terminate.recv() => tracing::info!("terminated"),
    }

    accounts.lock().await.stop_all().await;
    Ok(())
}
