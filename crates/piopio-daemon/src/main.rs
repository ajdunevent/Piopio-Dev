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

    // At login the keyring may still be locked (signing in with a PIN, a
    // fingerprint or automatically doesn't unlock it): wait for it rather
    // than give up, which would leave Start at Login doing nothing.
    let mut asked = false;
    let store = loop {
        // An attempt can hang while the keyring waits to be unlocked.
        let key = tokio::time::timeout(std::time::Duration::from_secs(30), store::database_key())
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the keyring didn't answer")));
        let opened = match key {
            Ok(key) => store::Store::open(&store::data_dir(), &key),
            Err(e) => Err(e),
        };
        match opened {
            Ok(store) => {
                if asked {
                    keyring_notice_done().await;
                }
                break store;
            }
            Err(e) => {
                tracing::warn!("waiting for the keyring: {e:#}");
                if !asked {
                    asked = true;
                    keyring_notice().await;
                }
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            }
        }
    };
    let dir = store::data_dir();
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

/// One notification while the keyring is locked: Piopio can't read its
/// messages until it's unlocked.
async fn keyring_notice() {
    let Ok(bus) = zbus::Connection::session().await else {
        return;
    };
    let mut notification: std::collections::HashMap<&str, zbus::zvariant::Value<'_>> =
        std::collections::HashMap::new();
    notification.insert("title", "Piopio is waiting for your keyring".into());
    notification.insert(
        "body",
        "Unlock it (or open Piopio) to start receiving messages.".into(),
    );
    let _ = bus
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.Notification"),
            "AddNotification",
            &("keyring", notification),
        )
        .await;
}

async fn keyring_notice_done() {
    if let Ok(bus) = zbus::Connection::session().await {
        let _ = bus
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.portal.Notification"),
                "RemoveNotification",
                &("keyring",),
            )
            .await;
    }
}
