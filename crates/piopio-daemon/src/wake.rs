//! Waking from suspend. A connection that died while the computer slept
//! would take tokio-xmpp up to ten minutes to notice; on waking, each
//! account pings its server instead and reconnects if there's no answer.
//! logind says when we wake (`PrepareForSleep(false)`); inside Flatpak this
//! needs `--system-talk-name=org.freedesktop.login1`.

use std::sync::Arc;

use futures_util::StreamExt;
use tokio::sync::Mutex;

pub async fn watch(accounts: Arc<Mutex<crate::daemon::Accounts>>) {
    if let Err(e) = run(accounts).await {
        tracing::info!("not watching for waking from suspend: {e}");
    }
}

async fn run(accounts: Arc<Mutex<crate::daemon::Accounts>>) -> zbus::Result<()> {
    let system = zbus::Connection::system().await?;
    let logind = zbus::Proxy::new(
        &system,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await?;
    let mut sleeps = logind.receive_signal("PrepareForSleep").await?;
    while let Some(signal) = sleeps.next().await {
        let Ok(going_to_sleep) = signal.body().deserialize::<bool>() else {
            continue;
        };
        if !going_to_sleep {
            tracing::info!("woke from suspend; checking connections");
            // Give the network a moment to come back.
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            accounts.lock().await.check_alive();
        }
    }
    Ok(())
}
