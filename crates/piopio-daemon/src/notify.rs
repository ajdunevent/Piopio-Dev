//! Desktop notifications for new messages, through the Notification portal.
//!
//! Clicking one activates the UI (`net.dunevent.Piopio`) with the action
//! `app.open-conversation` and the conversation's object path. The UI is
//! D-Bus activatable, so this works whether or not it is running. A
//! conversation has at most one notification, holding what's unread there:
//! the message, or "N new messages" and the last few. It shrinks as messages
//! are read elsewhere and is withdrawn once all are, here or on another
//! device (see `readsync`).
//!
//! A conversation may override Do Not Disturb: GNOME shows urgent
//! notifications regardless, and on Phosh feedbackd is asked for an
//! "important" event, which overrides its Quiet and Silent profiles.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::Duration;

use zbus::zvariant::{OwnedObjectPath, Value};

use crate::session::Session;
use crate::store::MessageRow;

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const NOTIFICATION: &str = "org.freedesktop.portal.Notification";

/// What a conversation's notifications do.
pub struct Style {
    pub muted: bool,
    /// A group chat that notifies only when you're mentioned.
    pub mentions_only: bool,
    pub override_quiet: bool,
}

/// Conversations with a notification showing, and ones about to show one
/// (with the mention it's for, in rooms that notify only for mentions).
static SHOWN: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static PENDING: Mutex<Option<HashMap<String, Option<MessageRow>>>> = Mutex::new(None);

/// How long new messages are gathered into one alert.
const GATHER: Duration = Duration::from_millis(1500);

fn notification_id(conversation: &OwnedObjectPath) -> String {
    conversation.as_str().replace('/', "-")
}

fn shown(id: &str) -> bool {
    SHOWN
        .lock()
        .expect("lock")
        .get_or_insert_default()
        .contains(id)
}

/// A new message: one notification per conversation, holding everything
/// still unread there. A burst (or catching up after being offline) is
/// gathered into one alert, once catching up is done.
///
/// `mentioned`: whether a group message mentions us (always true for
/// one-to-one messages).
pub async fn message(
    session: &Session,
    conversation: &OwnedObjectPath,
    row: &MessageRow,
    mentioned: bool,
) {
    let Some(style) = wanted(session, conversation).await else {
        return;
    };
    if style.mentions_only && !mentioned {
        tracing::debug!(
            conversation = conversation.as_str(),
            "no notification: not a mention"
        );
        return;
    }
    let id = notification_id(conversation);
    {
        let mut pending = PENDING.lock().expect("lock");
        let pending = pending.get_or_insert_default();
        let only = style.mentions_only.then(|| row.clone());
        if let Some(waiting) = pending.get_mut(&id) {
            // Already gathering: it will show the latest.
            *waiting = only;
            return;
        }
        pending.insert(id.clone(), only);
    }
    let (session, conversation) = (session.clone(), conversation.clone());
    tokio::spawn(async move {
        // After catching up (and syncing what was read elsewhere).
        for _ in 0..600 {
            if session.caught_up.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        if !session.caught_up.load(Ordering::SeqCst) {
            tracing::warn!("still catching up after five minutes; notifying anyway");
        }
        tokio::time::sleep(GATHER).await;
        let Some(only) = PENDING
            .lock()
            .expect("lock")
            .get_or_insert_default()
            .remove(&id)
        else {
            return; // read meanwhile
        };
        // Read, opened, muted, or Do Not Disturb meanwhile.
        let Some(style) = wanted(&session, &conversation).await else {
            return;
        };
        if present(&session, &conversation, &id, only.as_ref(), true).await && style.override_quiet
        {
            override_quiet(&session).await;
        }
    });
}

/// Whether a conversation's messages notify right now: its style if so.
async fn wanted(session: &Session, conversation: &OwnedObjectPath) -> Option<Style> {
    let skip = |why: &str| {
        tracing::info!(
            conversation = conversation.as_str(),
            "no notification: {why}"
        );
    };
    // Only the conversation being read needs none: with the window in the
    // background, or on another conversation, messages still notify.
    if crate::activity::viewing(conversation.as_str()) {
        skip("the window shows the conversation");
        return None;
    }
    let Some(style) = style(session, conversation).await else {
        skip("the conversation isn't loaded");
        return None;
    };
    if style.muted {
        skip("muted");
        return None;
    }
    // Do not disturb (our own status) means it, unless this conversation
    // may ring through.
    if session.presence.lock().await.0 == "dnd" && !style.override_quiet {
        skip("our status is Do Not Disturb");
        return None;
    }
    Some(style)
}

/// Read elsewhere (partly or wholly): the notification shows what's left,
/// quietly, or goes.
pub async fn update(session: &Session, conversation: &OwnedObjectPath) {
    let id = notification_id(conversation);
    let Some(info) = info(session, conversation).await else {
        return;
    };
    if info.unread == 0 {
        withdraw(session, conversation).await;
        return;
    }
    if !shown(&id) {
        return;
    }
    let mentions_only = style(session, conversation)
        .await
        .is_some_and(|s| s.mentions_only);
    // A room that notifies for mentions keeps its mention until it's read.
    if !mentions_only {
        present(session, conversation, &id, None, false).await;
    }
}

pub async fn withdraw(session: &Session, conversation: &OwnedObjectPath) {
    let id = notification_id(conversation);
    PENDING
        .lock()
        .expect("lock")
        .get_or_insert_default()
        .remove(&id);
    SHOWN
        .lock()
        .expect("lock")
        .get_or_insert_default()
        .remove(&id);
    let _ = session
        .bus
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(NOTIFICATION),
            "RemoveNotification",
            &(id.as_str(),),
        )
        .await;
}

struct Info {
    id: i64,
    unread: u32,
    room: bool,
    peer: String,
}

async fn info(session: &Session, conversation: &OwnedObjectPath) -> Option<Info> {
    let iface = session
        .bus
        .object_server()
        .interface::<_, crate::messages::ConversationObject>(conversation)
        .await
        .ok()?;
    let (id, unread, room, peer) = iface.get().await.notification_info();
    Some(Info {
        id,
        unread,
        room,
        peer,
    })
}

/// What a message says in a notification.
fn describe(row: &MessageRow) -> String {
    if row.encryption == "omemo-failed" {
        "Encrypted message".to_owned()
    } else if crate::files::is_file_link(&row.body) || row.attachment.is_some() {
        "Sent a file".to_owned()
    } else {
        row.body.chars().take(200).collect()
    }
}

/// Shows (`alert`: as new) or quietly updates the conversation's
/// notification. False if there's nothing unread to show.
async fn present(
    session: &Session,
    conversation: &OwnedObjectPath,
    id: &str,
    only: Option<&MessageRow>,
    alert: bool,
) -> bool {
    let Some(info) = info(session, conversation).await else {
        return false;
    };
    if info.unread == 0 {
        return false;
    }
    let unread: Vec<MessageRow> = match only {
        Some(row) => vec![row.clone()],
        None => {
            let all = session
                .store
                .messages(info.id, 0, 50)
                .await
                .unwrap_or_default();
            let incoming: Vec<MessageRow> = all
                .into_iter()
                .filter(|m| !m.outgoing && !m.retracted)
                .collect();
            let n = (info.unread as usize).min(incoming.len());
            incoming[incoming.len() - n..].to_vec()
        }
    };
    let Some(last) = unread.last() else {
        return false;
    };
    let count = if only.is_some() {
        1
    } else {
        info.unread as usize
    };
    let nick = |m: &MessageRow| m.sender.split_once('/').map(|(_, n)| n.to_owned());
    let room_name = info.peer.split('@').next().unwrap_or(&info.peer).to_owned();
    let (title, body) = if count == 1 {
        let title = if info.room {
            format!("{} in {room_name}", nick(last).unwrap_or_default())
        } else {
            crate::roster::display_name(session, &info.peer).await
        };
        (title, describe(last))
    } else {
        let title = if info.room {
            room_name
        } else {
            crate::roster::display_name(session, &info.peer).await
        };
        // The count, then the last few, oldest first.
        let mut lines = vec![format!("{count} new messages")];
        for m in unread.iter().skip(unread.len().saturating_sub(3)) {
            let text: String = describe(m).replace('\n', " ").chars().take(80).collect();
            lines.push(match (info.room, nick(m)) {
                (true, Some(n)) => format!("{n}: {text}"),
                _ => text,
            });
        }
        (title, lines.join("\n"))
    };
    let urgent = style(session, conversation)
        .await
        .is_some_and(|s| s.override_quiet);
    let mut notification: HashMap<&str, Value<'_>> = HashMap::new();
    notification.insert("title", Value::from(title));
    notification.insert("body", Value::from(body));
    // Urgent notifications show even during GNOME's Do Not Disturb.
    notification.insert(
        "priority",
        Value::from(if urgent { "urgent" } else { "high" }),
    );
    notification.insert("default-action", Value::from("app.open-conversation"));
    notification.insert(
        "default-action-target",
        Value::from(conversation.as_str().to_owned()),
    );
    notification.insert("category", Value::from("im.received"));
    // The same id replaces the conversation's notification: as new for new
    // messages, in place when some were read elsewhere.
    if alert {
        notification.insert("display-hint", Value::from(vec!["show-as-new"]));
    }
    show(session, id, notification).await;
    SHOWN
        .lock()
        .expect("lock")
        .get_or_insert_default()
        .insert(id.to_owned());
    true
}

/// On Phosh: asks feedbackd to sound even in its Quiet or Silent profile.
/// In the Full profile Phosh already gives the notification's feedback.
async fn override_quiet(session: &Session) {
    let Ok(feedback) = zbus::Proxy::new(
        &session.bus,
        "org.sigxcpu.Feedback",
        "/org/sigxcpu/Feedback",
        "org.sigxcpu.Feedback",
    )
    .await
    else {
        return;
    };
    let profile: String = match feedback.get_property("Profile").await {
        Ok(p) => p,
        Err(_) => return, // no feedbackd here
    };
    if profile == "full" {
        return;
    }
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    hints.insert("important", Value::from(true));
    hints.insert("profile", Value::from("full"));
    let result: zbus::Result<u32> = feedback
        .call(
            "TriggerFeedback",
            &(piopio_dbus::APP_ID, "message-new-instant", hints, -1i32),
        )
        .await;
    if let Err(e) = result {
        tracing::debug!("feedbackd: {e}");
    }
}

async fn show(session: &Session, id: &str, notification: HashMap<&str, Value<'_>>) {
    let id = id.replace('/', "-");
    let result = session
        .bus
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(NOTIFICATION),
            "AddNotification",
            &(id.as_str(), notification),
        )
        .await;
    match result {
        Ok(_) => tracing::info!(id, "notification shown"),
        // The portal refused it (or isn't there): worth knowing.
        Err(e) => tracing::warn!(id, "the notification portal refused a notification: {e}"),
    }
}

async fn style(session: &Session, conversation: &OwnedObjectPath) -> Option<Style> {
    let iface = session
        .bus
        .object_server()
        .interface::<_, crate::messages::ConversationObject>(conversation)
        .await
        .ok()?;
    Some(iface.get().await.notification_style())
}

/// An incoming call: a notification that opens the call, even with no
/// window open (the window shows its own ringing).
pub async fn incoming_call(
    session: &Session,
    from: &tokio_xmpp::jid::BareJid,
    video: bool,
    call: &OwnedObjectPath,
) {
    if crate::activity::ui_present() {
        return;
    }
    let name = crate::roster::display_name(session, from.as_str()).await;
    let mut notification: HashMap<&str, Value<'_>> = HashMap::new();
    notification.insert("title", Value::from(name));
    notification.insert(
        "body",
        Value::from(if video { "Video call" } else { "Call" }),
    );
    notification.insert("priority", Value::from("urgent"));
    notification.insert("category", Value::from("call.incoming"));
    notification.insert("default-action", Value::from("app.open-call"));
    notification.insert(
        "default-action-target",
        Value::from(call.as_str().to_owned()),
    );
    show(session, &format!("call-{}", call.as_str()), notification).await;
}
