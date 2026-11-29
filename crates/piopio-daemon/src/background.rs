//! Running in the background (Background portal).
//!
//! The window asks the portal for permission (see the UI's `background`
//! module), where there is a window for the question to go with. The daemon
//! keeps a one-line status there (portal version 2), which
//! GNOME shows in its Background Apps list: connecting, can't connect, or
//! the number of unread messages.

use std::collections::HashMap;

use zbus::zvariant::Value;

/// The status line, from each account's (enabled, state) and the unread
/// count. Under 96 characters, as the portal asks.
fn status_line(accounts: &[(bool, crate::account::State)], unread: u64) -> String {
    use crate::account::State;
    let enabled: Vec<State> = accounts
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, s)| *s)
        .collect();
    let line = if accounts.is_empty() {
        "No accounts".to_owned()
    } else if enabled.is_empty() {
        "Accounts turned off".to_owned()
    } else {
        let connected = enabled.iter().filter(|s| **s == State::Connected).count();
        let failing = enabled.iter().filter(|s| **s == State::Error).count();
        let unread = match unread {
            0 => None,
            1 => Some("1 unread message".to_owned()),
            n => Some(format!("{n} unread messages")),
        };
        let trouble = match (connected, failing) {
            (0, 0) => Some("Connecting…".to_owned()),
            (0, _) => Some("Can’t connect".to_owned()),
            (_, 0) => None,
            (_, 1) => Some("1 account can’t connect".to_owned()),
            (_, n) => Some(format!("{n} accounts can’t connect")),
        };
        match (unread, trouble) {
            (None, None) => "Connected".to_owned(),
            (Some(u), None) => u,
            (None, Some(t)) => t,
            (Some(u), Some(t)) => format!("{u} · {t}"),
        }
    };
    line.chars().take(95).collect()
}

/// Keeps the Background Apps status current: checked every few seconds,
/// sent only when it changes. Inside Flatpak only.
pub async fn keep_status(
    bus: zbus::Connection,
    store: crate::store::Store,
    accounts: std::sync::Arc<tokio::sync::Mutex<crate::daemon::Accounts>>,
) {
    // Tests stand in a portal of their own.
    let testing = std::env::var("PIOPIO_TEST_BACKGROUND_STATUS").as_deref() == Ok("1");
    if !testing && !std::path::Path::new("/.flatpak-info").exists() {
        return;
    }
    let mut shown = String::new();
    loop {
        let paths = accounts.lock().await.paths();
        let mut states = Vec::new();
        for path in paths {
            if let Ok(iface) = bus
                .object_server()
                .interface::<_, crate::account::AccountObject>(&path)
                .await
            {
                states.push(iface.get().await.status());
            }
        }
        let unread = store.total_unread().await.unwrap_or(0);
        let line = status_line(&states, unread);
        if line != shown {
            let mut options: HashMap<&str, Value<'_>> = HashMap::new();
            options.insert("message", Value::from(line.as_str()));
            match bus
                .call_method(
                    Some("org.freedesktop.portal.Desktop"),
                    "/org/freedesktop/portal/desktop",
                    Some("org.freedesktop.portal.Background"),
                    "SetStatus",
                    &(options,),
                )
                .await
            {
                Ok(_) => shown = line,
                // An older portal without SetStatus: stop asking.
                Err(zbus::Error::MethodError(name, _, _))
                    if name.as_str() == "org.freedesktop.DBus.Error.UnknownMethod" =>
                {
                    tracing::debug!("the background portal has no SetStatus");
                    return;
                }
                // Not there yet, or busy: next time.
                Err(e) => tracing::debug!("background status not set: {e}"),
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::status_line;
    use crate::account::State;

    #[test]
    fn status_lines() {
        assert_eq!(status_line(&[], 0), "No accounts");
        assert_eq!(
            status_line(&[(false, State::Disconnected)], 0),
            "Accounts turned off"
        );
        assert_eq!(status_line(&[(true, State::Connecting)], 0), "Connecting…");
        assert_eq!(
            status_line(&[(true, State::Error)], 4),
            "4 unread messages · Can’t connect"
        );
        assert_eq!(status_line(&[(true, State::Connected)], 0), "Connected");
        assert_eq!(
            status_line(&[(true, State::Connected)], 1),
            "1 unread message"
        );
        assert_eq!(
            status_line(&[(true, State::Connected), (true, State::Error)], 2),
            "2 unread messages · 1 account can’t connect"
        );
    }
}
