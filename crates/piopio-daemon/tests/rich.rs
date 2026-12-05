//! Replies, corrections, reactions and retractions between two daemons,
//! over OMEMO (which both use by default).
//!
//!   tests/server/run.sh cargo test -p piopio-daemon --test rich

mod common;

use std::collections::HashMap;

use common::{TestDaemon, message, test_server, text, wait_for};
use zbus::zvariant::Value;

fn reactions(m: &piopio_dbus::Dict) -> HashMap<String, Vec<String>> {
    m.get("reactions")
        .and_then(|v| HashMap::<String, Vec<String>>::try_from(v.try_clone().ok()?).ok())
        .unwrap_or_default()
}

fn flag(m: &piopio_dbus::Dict, key: &str) -> bool {
    m.get(key)
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false)
}

#[tokio::test]
async fn reply_correct_react_retract() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    let alice = TestDaemon::start().await.unwrap();
    let bob = TestDaemon::start().await.unwrap();
    let (alice_path, alice_account) = alice.add_local("alice").await;
    let (bob_path, _) = bob.add_local("bob").await;
    alice.wait_published(&alice_path).await;
    let bob_device = bob.wait_published(&bob_path).await;

    let alice_chat = alice
        .conversation(alice_account.start_chat("bob@localhost").await.unwrap())
        .await;
    // Starting the chat fetches Bob's devices (or a notification brings
    // them, if they are contacts from earlier tests).
    alice
        .wait_device(&alice_path, "bob@localhost", bob_device)
        .await;
    let hello = alice_chat.send("Hello", HashMap::new()).await.unwrap();
    let bob_chat = wait_for(20, "Bob's conversation", || async {
        bob.conversation_with(&bob_path, "alice@localhost").await
    })
    .await;
    let bob_chat = bob.conversation(bob_chat).await;
    // Bob's first sync may bring older history from other tests: find
    // this message by the id it travelled with.
    let origin = alice_chat.get_messages("", 50).await.unwrap();
    let origin = text(message(&origin, &hello).unwrap(), "origin-id");
    let bobs_copy = wait_for(20, "Bob to receive Hello", || async {
        let m = bob_chat.get_messages("", 50).await.unwrap();
        m.into_iter().find(|m| text(m, "origin-id") == origin)
    })
    .await;
    assert_eq!(text(&bobs_copy, "body"), "Hello");
    assert_eq!(text(&bobs_copy, "encryption"), "omemo2");
    let bobs_id = text(&bobs_copy, "id");

    // Bob replies; Alice sees the reply without the quote, and what it answers.
    let options = HashMap::from([("reply-to", Value::from(bobs_id.as_str()))]);
    bob_chat.send("Hi back", options).await.unwrap();
    let reply = wait_for(20, "Alice to get the reply", || async {
        let m = alice_chat.get_messages("", 50).await.unwrap();
        m.into_iter().find(|m| text(m, "body") == "Hi back")
    })
    .await;
    let alices_hello = alice_chat.get_messages("", 50).await.unwrap();
    let alices_hello = message(&alices_hello, &hello).unwrap().clone();
    assert_eq!(text(&reply, "reply-to"), text(&alices_hello, "origin-id"));
    assert_eq!(text(&reply, "reply-to-sender"), "alice@localhost");
    assert_eq!(text(&reply, "reply-preview"), "Hello");

    // Alice corrects her message: Bob's copy changes, no new message appears.
    alice_chat.correct(&hello, "Hello there").await.unwrap();
    wait_for(20, "Bob to see the correction", || async {
        let m = bob_chat.get_messages("", 50).await.unwrap();
        message(&m, &bobs_id)
            .filter(|m| text(m, "body") == "Hello there" && flag(m, "edited"))
            .map(|_| ())
    })
    .await;
    let bodies: Vec<String> = bob_chat
        .get_messages("", 50)
        .await
        .unwrap()
        .iter()
        .map(|m| text(m, "body"))
        .collect();
    assert_eq!(
        bodies
            .iter()
            .filter(|b| b.as_str() == "Hello there")
            .count(),
        1
    );

    // Bob reacts; Alice sees it on her message.
    bob_chat.react(&bobs_id, &["👍", "🎉"]).await.unwrap();
    wait_for(20, "Alice to see the reactions", || async {
        let m = alice_chat.get_messages("", 50).await.unwrap();
        let r = reactions(message(&m, &hello)?);
        (r.get("bob@localhost") == Some(&vec!["👍".to_owned(), "🎉".to_owned()])).then_some(())
    })
    .await;
    // Bob can't correct or retract Alice's message.
    assert!(bob_chat.correct(&bobs_id, "Forged").await.is_err());
    assert!(bob_chat.retract(&bobs_id).await.is_err());

    // Alice retracts it: gone on both sides, reactions too.
    alice_chat.retract(&hello).await.unwrap();
    wait_for(20, "Bob to see the retraction", || async {
        let m = bob_chat.get_messages("", 50).await.unwrap();
        message(&m, &bobs_id)
            .filter(|m| flag(m, "retracted") && text(m, "body").is_empty())
            .map(|_| ())
    })
    .await;
    let mine = alice_chat.get_messages("", 50).await.unwrap();
    let mine = message(&mine, &hello).unwrap();
    assert!(flag(mine, "retracted"));
    assert!(reactions(mine).is_empty());

    // Deleting the conversation takes it off the bus and out of storage.
    alice_chat.delete().await.unwrap();
    wait_for(20, "the conversation to go", || async {
        alice
            .conversation_with(&alice_path, "bob@localhost")
            .await
            .is_none()
            .then_some(())
    })
    .await;
    let again = alice_account.start_chat("bob@localhost").await.unwrap();
    let fresh = alice.conversation(again).await;
    assert!(
        fresh
            .get_messages("", 50)
            .await
            .unwrap()
            .iter()
            .all(|m| text(m, "body") != "Hi back"),
        "history is gone"
    );
}

/// Corrections while typing states change, encrypted: each correction
/// announces the change, and that once took the conversation's lock a
/// second time, deadlocking behind a SetChatState queued in between (the
/// window sends both when Enter ends an edit). And read back from the
/// archive, our own corrections (their marker inside the OMEMO 2 envelope,
/// which we can't open: we don't encrypt to ourselves) once became
/// unreadable messages of their own.
#[tokio::test]
async fn correcting_while_typing() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    // Hal has OMEMO devices, so what Gus sends him is encrypted.
    let hal = TestDaemon::start().await.unwrap();
    let (_, hal_account) = hal.add_local("hal").await;
    common::wait_until_connected(&hal_account).await;
    let gus = TestDaemon::start().await.unwrap();
    let (_, account) = gus.add_local("gus").await;
    common::wait_until_connected(&account).await;
    let chat = gus
        .conversation(account.start_chat("hal@localhost").await.unwrap())
        .await;
    wait_for(20, "Hal's devices", || async {
        let e = chat.encryption().await.ok()?;
        e.starts_with("omemo").then_some(())
    })
    .await;
    let id = chat.send("first try", HashMap::new()).await.unwrap();
    let all = async {
        for i in 0..30 {
            let state = if i % 2 == 0 { "composing" } else { "active" };
            let body = format!("try {i}");
            let (typing, corrected) =
                tokio::join!(chat.set_chat_state(state), chat.correct(&id, &body));
            typing.unwrap();
            corrected.unwrap();
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), all)
        .await
        .expect("the conversation stopped answering");

    // Restarted, Gus's daemon catches up from the archive, his corrections
    // among what it reads.
    let data = gus.data.clone();
    gus.daemon().await.quit().await.unwrap();
    drop((chat, account, gus));
    let gus = TestDaemon::start_with(data).await.unwrap();
    let accounts = gus.daemon().await.list_accounts().await.unwrap();
    let account = gus.account(accounts[0].clone()).await;
    common::wait_until_connected(&account).await;
    let chat = gus
        .conversation(gus.conversations(&accounts[0]).await[0].clone())
        .await;
    // Time for the archive to be read.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let all = chat.get_messages("", 50).await.unwrap();
    let shown: Vec<_> = all
        .iter()
        .map(|m| (text(m, "body"), text(m, "encryption")))
        .collect();
    assert_eq!(shown.len(), 1, "only the message itself: {shown:?}");
    assert_eq!(shown[0].0, "try 29");
}
