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

    // Only one daemon, ever, on this data: two would both decrypt with the
    // same OMEMO device and overwrite each other's sessions, after which
    // messages can't be read. The bus name is claimed first, before waiting
    // for the keyring (when a second one is most likely: started at login,
    // then by opening the window), and the data directory stays locked.
    let connection = zbus::connection::Builder::session()?
        .build()
        .await
        .context("could not connect to the session bus")?;
    // The object server first: until the objects are there, calls get an
    // error at once (which callers retry) instead of no answer at all.
    let _ = connection.object_server();
    if let Err(e) = connection
        .request_name_with_flags(
            DAEMON_BUS_NAME,
            zbus::fdo::RequestNameFlags::DoNotQueue.into(),
        )
        .await
    {
        tracing::info!("another Piopio daemon is running ({e}); leaving it to that one");
        return Ok(());
    }
    let dir = store::data_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let lock = std::fs::File::create(dir.join("daemon.lock"))?;
    // A daemon that just quit may still be letting go: give it a moment.
    let mut tries = 0;
    while lock.try_lock().is_err() {
        tries += 1;
        if tries > 50 {
            tracing::info!("another Piopio daemon has this data open; leaving it to that one");
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    // At login the keyring may still be locked (signing in with a PIN, a
    // fingerprint or automatically doesn't unlock it): wait for it rather
    // than give up, which would leave Start at Login doing nothing.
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
            Ok(store) => break store,
            Err(e) => {
                tracing::info!("waiting for the keyring: {e:#}");
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            }
        }
    };
    let dir = store::data_dir();
    tracing::debug!(dir = %dir.display(), "database open");

    let settings = settings::load(store.clone()).await;
    let (quit_tx, mut quit_rx) = watch::channel(false);
    let accounts = Arc::new(Mutex::new(daemon::Accounts::new(store.clone())));

    connection
        .object_server()
        .at(ROOT_PATH, zbus::fdo::ObjectManager)
        .await?;

    activity::watch_ui(&connection).await?;
    let quit_tx_for_window = quit_tx.clone();
    accounts.lock().await.load(&connection).await?;
    // The root object last: callers find the accounts already exported.
    connection
        .object_server()
        .at(
            ROOT_PATH,
            daemon::Daemon::new(accounts.clone(), quit_tx.clone()),
        )
        .await?;
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        commit = env!("PIOPIO_COMMIT"),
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
    drop(lock);
    Ok(())
}
