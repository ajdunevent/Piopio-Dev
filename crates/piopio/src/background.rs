//! Asking to run in the background (Background portal), from the window.
//!
//! Inside Flatpak, the daemon only keeps running after the window closes,
//! and only starts at login, if the portal allows it. The request comes
//! from here, where there is a window for the portal's question to go with,
//! as in Cajole and Phodder: when Piopio opens with Run in Background on,
//! and whenever Run in Background or Start at Login changes. What the portal
//! grants is checked, and a refusal is said out loud, since without it
//! notifications stop once the window closes.

use std::collections::HashMap;

use futures_util::StreamExt;
use zbus::zvariant::{OwnedValue, Value};

use adw::glib;

use crate::client;
use crate::window::Window;

fn is_flatpak() -> bool {
    std::path::Path::new("/.flatpak-info").exists()
}

/// What the portal allowed.
struct Granted {
    background: bool,
    autostart: bool,
}

async fn request(autostart: bool) -> anyhow::Result<Option<Granted>> {
    let bus = client::bus().await?;
    let token = format!("piopio_ui_{}", std::process::id());
    let sender = bus
        .unique_name()
        .ok_or_else(|| anyhow::anyhow!("no unique bus name"))?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");
    // Subscribed before the call, so a fast answer can't be missed.
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.Request")?
        .member("Response")?
        .path(path.as_str())?
        .build();
    let mut responses = zbus::MessageStream::for_match_rule(rule, &bus, None).await?;

    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
    options.insert("handle_token", Value::from(token.as_str()));
    options.insert(
        "reason",
        Value::from(
            "Piopio receives messages and notifies you of them while its window is closed.",
        ),
    );
    options.insert("autostart", Value::from(autostart));
    // Starting at login means the daemon alone, with no window.
    options.insert("commandline", Value::from(vec!["piopio-daemon"]));
    bus.call_method(
        Some("org.freedesktop.portal.Desktop"),
        "/org/freedesktop/portal/desktop",
        Some("org.freedesktop.portal.Background"),
        "RequestBackground",
        &("", options),
    )
    .await?;

    let Some(message) = responses.next().await else {
        return Ok(None);
    };
    let (code, results): (u32, HashMap<String, OwnedValue>) = message?.body().deserialize()?;
    let granted = |key: &str| {
        results
            .get(key)
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false)
    };
    Ok(Some(Granted {
        background: code == 0 && granted("background"),
        autostart: code == 0 && granted("autostart"),
    }))
}

/// Asks for what the settings want (`run_in_background`, `start_at_login`)
/// and tells the user if it was refused.
pub fn ask(window: &std::rc::Rc<Window>, run_in_background: bool, start_at_login: bool) {
    if !is_flatpak() {
        return;
    }
    let autostart = run_in_background && start_at_login;
    let w = std::rc::Rc::downgrade(window);
    glib::spawn_future_local(async move {
        let answer = client::run(async move { request(autostart).await }).await;
        let Some(w) = w.upgrade() else { return };
        match answer {
            Ok(Some(granted)) => {
                glib::g_info!(
                    "piopio",
                    "background portal answered: background {}, autostart {}",
                    granted.background,
                    granted.autostart
                );
                if run_in_background && !granted.background {
                    w.toast_until_dismissed(
                        "Not allowed in the background: no notifications once closed. See Settings → Apps",
                    );
                } else if autostart && !granted.autostart {
                    w.toast_until_dismissed("Not allowed to start at login. See Settings → Apps");
                }
            }
            Ok(None) => glib::g_warning!("piopio", "the background portal gave no answer"),
            Err(e) => glib::g_warning!("piopio", "couldn’t ask to run in the background: {e:#}"),
        }
    });
}
