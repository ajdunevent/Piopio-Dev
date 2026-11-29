//! Keeping "read up to here" the same on all your devices.
//!
//! A conversation counts as read up to a message when:
//! - you read it here (and Piopio then tells your other devices),
//! - another device of yours sends a displayed marker (XEP-0333) for it,
//! - another device of yours sends a message after it (you were there), or
//! - another device publishes it with Message Displayed Synchronization
//!   (XEP-0490): a private PEP node, one item per conversation, holding the
//!   server's id for the newest message read. Conversations, Monal and
//!   Cheogram use it too; unlike markers it reaches only your own devices,
//!   whatever your read-receipt settings.
//!
//! Reading only lowers the unread count (to the messages after that one),
//! and the conversation's notification follows: gone once all is read,
//! back to the one message that's left otherwise.

use tokio_xmpp::jid::{BareJid, Jid};
use tokio_xmpp::minidom::Element;

use crate::pep::n;
use crate::session::Session;
use crate::store::MessageRow;

pub const MDS: &str = "urn:xmpp:mds:displayed:0";
const SID: &str = "urn:xmpp:sid:0";

/// Read up to `message` in the conversation with `peer`.
pub async fn read_up_to(session: &Session, peer: &BareJid, message: &MessageRow) {
    let Ok((conversation, _)) = session.conversations.get(session, peer).await else {
        return;
    };
    let left = session
        .store
        .incoming_after(conversation, message.id)
        .await
        .unwrap_or(0);
    crate::messages::lower_unread(session, peer, left).await;
}

/// Read up to the message others refer to as `id` (its origin or server id).
pub async fn read_up_to_id(session: &Session, peer: &BareJid, id: &str) {
    let Ok((conversation, _)) = session.conversations.get(session, peer).await else {
        return;
    };
    if let Ok(Some(message)) = session
        .store
        .find_message(conversation, id.to_owned())
        .await
    {
        read_up_to(session, peer, &message).await;
    }
}

/// Tells our other devices we've read the conversation with `peer` up to
/// its newest message (if the server gave that message an id).
pub async fn publish(session: &Session, peer: &BareJid, room: bool) {
    let Ok((conversation, _)) = session.conversations.get(session, peer).await else {
        return;
    };
    let newest = session
        .store
        .messages(conversation, 0, 50)
        .await
        .ok()
        .and_then(|ms| {
            ms.into_iter()
                .rev()
                .find(|m| !m.outgoing && m.server_id.is_some())
        });
    let Some(server_id) = newest.and_then(|m| m.server_id) else {
        return;
    };
    // The archive that gave the id: the room's, or our own.
    let by = if room {
        peer.to_string()
    } else {
        session.jid.to_string()
    };
    let payload = Element::builder("displayed", MDS)
        .append(
            Element::builder("stanza-id", SID)
                .attr(n("id"), server_id.as_str())
                .attr(n("by"), by.as_str())
                .build(),
        )
        .build();
    // Only for our own devices.
    crate::pep::publish(
        session,
        MDS,
        peer.as_str(),
        payload,
        &[
            ("pubsub#persist_items", "true"),
            ("pubsub#max_items", "max"),
            ("pubsub#send_last_published_item", "never"),
            ("pubsub#access_model", "whitelist"),
        ],
    )
    .await;
}

/// Applies one published item: `id` is the conversation's JID.
async fn apply(session: &Session, id: &str, payload: &Element) {
    let Ok(peer) = id.parse::<BareJid>() else {
        return;
    };
    let Some(stanza_id) = payload
        .get_child("stanza-id", SID)
        .and_then(|s| s.attr("id"))
    else {
        return;
    };
    // Only conversations we have; publishing never creates one.
    if session
        .store
        .conversation_exists(session.account_id, peer.to_string())
        .await
        .unwrap_or(false)
    {
        read_up_to_id(session, &peer, stanza_id).await;
    }
}

/// A PEP notification: handles it if it's ours.
pub async fn event(session: &Session, from: Option<&Jid>, items: &Element) -> bool {
    if items.attr("node") != Some(MDS) {
        return false;
    }
    if !session.is_own(from) {
        return true;
    }
    for item in items.children().filter(|c| c.name() == "item") {
        if let (Some(id), Some(payload)) = (item.attr("id"), item.get_child("displayed", MDS)) {
            apply(session, id, payload).await;
        }
    }
    true
}

/// After coming online: catches up with what was read elsewhere meanwhile.
pub async fn sync(session: &Session) {
    let Some(items) = crate::pep::fetch_all(session, MDS).await else {
        return;
    };
    for (id, payload) in items {
        if payload.is("displayed", MDS) {
            apply(session, &id, &payload).await;
        }
    }
}
