//! OMEMO between Piopio daemons on the local test server: encryption by
//! default, Blind Trust Before Verification, and refusing untrusted devices.
//!
//!   tests/server/run.sh cargo test -p piopio-daemon --test omemo

mod common;

use std::collections::HashMap;

use common::{TestDaemon, message, test_server, text, wait_for, wait_until_connected};

#[tokio::test]
async fn encryption_and_trust() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    let erin = TestDaemon::start().await.unwrap();
    let frank = TestDaemon::start().await.unwrap();
    let (erin_path, erin_account) = erin.add_local("erin").await;
    let (frank_path, _) = frank.add_local("frank").await;
    let erin_device = erin.wait_published(&erin_path).await;
    frank.wait_published(&frank_path).await;

    // Erin opens a chat: it is encrypted before anything is sent.
    let erin_chat = erin
        .conversation(erin_account.start_chat("frank@localhost").await.unwrap())
        .await;
    wait_for(20, "the conversation to use OMEMO", || async {
        (erin_chat.encryption().await.unwrap() == "omemo2").then_some(())
    })
    .await;
    let sent = erin_chat
        .send("Only for you", HashMap::new())
        .await
        .unwrap();

    let frank_chat = wait_for(20, "Frank's conversation", || async {
        frank.conversation_with(&frank_path, "erin@localhost").await
    })
    .await;
    let frank_chat = frank.conversation(frank_chat).await;
    let got = wait_for(20, "Frank to receive it", || async {
        frank_chat
            .get_messages("", 10)
            .await
            .unwrap()
            .into_iter()
            .next()
    })
    .await;
    assert_eq!(text(&got, "body"), "Only for you");
    assert_eq!(text(&got, "encryption"), "omemo2");
    let mine = erin_chat.get_messages("", 10).await.unwrap();
    let mine = message(&mine, &sent).unwrap();
    assert_eq!(text(mine, "encryption"), "omemo2");

    // Frank answers over the session Erin started.
    frank_chat.send("Understood", HashMap::new()).await.unwrap();
    wait_for(20, "Erin to read the answer", || async {
        let m = erin_chat.get_messages("", 10).await.unwrap();
        m.iter()
            .any(|m| text(m, "body") == "Understood" && text(m, "encryption") == "omemo2")
            .then_some(())
    })
    .await;

    // Frank trusted Erin's device blindly; its fingerprint matches hers.
    let frank_omemo = frank.omemo(frank_path.clone()).await;
    let device = frank
        .wait_device(&frank_path, "erin@localhost", erin_device)
        .await;
    assert_eq!(text(&device, "trust"), "blind");
    let erin_fingerprint = erin
        .omemo(erin_path.clone())
        .await
        .fingerprint()
        .await
        .unwrap();
    assert_eq!(text(&device, "fingerprint"), erin_fingerprint);
    assert_eq!(erin_fingerprint.len(), 64 + 7);

    // Frank verifies it. From then on Erin's new devices are not trusted
    // until he decides: a message from her new tablet shows as untrusted.
    frank_omemo
        .set_trust("erin@localhost", erin_device, "verified")
        .await
        .unwrap();
    let tablet = TestDaemon::start().await.unwrap();
    let (tablet_path, tablet_account) = tablet.add_local("erin").await;
    let tablet_device = tablet.wait_published(&tablet_path).await;
    let tablet_chat = tablet
        .conversation(tablet_account.start_chat("frank@localhost").await.unwrap())
        .await;
    tablet_chat
        .send("From my tablet", HashMap::new())
        .await
        .unwrap();
    wait_for(20, "Frank to get the tablet's message", || async {
        let m = frank_chat.get_messages("", 10).await.unwrap();
        m.iter()
            .any(|m| {
                text(m, "body") == "From my tablet" && text(m, "encryption") == "omemo-untrusted"
            })
            .then_some(())
    })
    .await;
    let new_device = frank
        .wait_device(&frank_path, "erin@localhost", tablet_device)
        .await;
    assert_eq!(text(&new_device, "trust"), "undecided");

    // Frank distrusts Erin's first device too: with no trusted device left,
    // his message is not sent at all rather than sent in the clear.
    frank_omemo
        .set_trust("erin@localhost", erin_device, "untrusted")
        .await
        .unwrap();
    let refused = frank_chat
        .send("Nobody can read this", HashMap::new())
        .await
        .unwrap();
    wait_for(20, "the message to fail", || async {
        let m = frank_chat.get_messages("", 10).await.unwrap();
        message(&m, &refused)
            .filter(|m| text(m, "state") == "failed")
            .map(|_| ())
    })
    .await;
}

/// Removing an account takes its device out of the published list.
#[tokio::test]
async fn removed_account_retires_its_device() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    // Uses its own JIDs' device lists only through the server, so pick a
    // user no other test adds devices for concurrently: frank's list is read
    // by erin's test, but only for erin's devices.
    let one = TestDaemon::start().await.unwrap();
    let two = TestDaemon::start().await.unwrap();
    let (one_path, _) = one.add_local("bob").await;
    let (two_path, _) = two.add_local("bob").await;
    let one_device = one.wait_published(&one_path).await;
    two.wait_published(&two_path).await;
    two.wait_device(&two_path, "bob@localhost", one_device)
        .await;

    one.daemon()
        .await
        .remove_account(&one_path.as_ref())
        .await
        .unwrap();
    let omemo = two.omemo(two_path.clone()).await;
    wait_for(20, "the removed device to become inactive", || async {
        omemo
            .get_devices("bob@localhost")
            .await
            .unwrap()
            .into_iter()
            .find(|d| d.get("device-id").and_then(|v| u32::try_from(v).ok()) == Some(one_device))
            .filter(|d| d.get("active").and_then(|v| bool::try_from(v).ok()) == Some(false))
            .map(|_| ())
    })
    .await;
}

/// All or nothing per conversation: with someone whose client only speaks
/// legacy OMEMO, both sides use legacy OMEMO; between Piopios, OMEMO 2.
#[tokio::test]
async fn legacy_with_legacy_only_clients() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    let carol = TestDaemon::start().await.unwrap();
    let dave = TestDaemon::start_legacy_only().await.unwrap();
    let (carol_path, carol_account) = carol.add_local("carol").await;
    let (dave_path, dave_account) = dave.add_local("dave").await;
    carol.wait_published(&carol_path).await;
    dave.wait_published(&dave_path).await;

    let carol_chat = carol
        .conversation(carol_account.start_chat("dave@localhost").await.unwrap())
        .await;
    carol_chat.send("Old school", HashMap::new()).await.unwrap();
    let dave_chat = wait_for(20, "Dave's conversation", || async {
        dave.conversation_with(&dave_path, "carol@localhost").await
    })
    .await;
    let dave_chat = dave.conversation(dave_chat).await;
    let got = wait_for(20, "Dave to read it", || async {
        let m = dave_chat.get_messages("", 50).await.unwrap();
        m.into_iter().find(|m| text(m, "body") == "Old school")
    })
    .await;
    assert_eq!(text(&got, "encryption"), "omemo");
    let _ = dave_account;
    dave_chat.send("Still works", HashMap::new()).await.unwrap();
    let back = wait_for(20, "Carol to read the answer", || async {
        let m = carol_chat.get_messages("", 50).await.unwrap();
        m.into_iter().find(|m| text(m, "body") == "Still works")
    })
    .await;
    assert_eq!(text(&back, "encryption"), "omemo");
    assert_eq!(carol_chat.encryption().await.unwrap(), "omemo");
}

/// A contact's device that speaks both OMEMO versions has one key: verifying
/// it while only its OMEMO 2 key is known stays verified once its legacy
/// key arrives too.
#[tokio::test]
async fn verifying_covers_both_versions() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    let ivan = TestDaemon::start().await.unwrap();
    let judy = TestDaemon::start().await.unwrap();
    let (ivan_path, ivan_account) = ivan.add_local("ivan").await;
    let (judy_path, _) = judy.add_local("judy").await;
    ivan.wait_published(&ivan_path).await;
    let judy_device = judy.wait_published(&judy_path).await;

    let chat = ivan
        .conversation(ivan_account.start_chat("judy@localhost").await.unwrap())
        .await;
    wait_for(20, "the conversation to use OMEMO 2", || async {
        (chat.encryption().await.unwrap() == "omemo2").then_some(())
    })
    .await;
    // Sending learns her OMEMO 2 key; Ivan verifies it before anything asks
    // for the device list (which fetches the legacy key).
    chat.send("Hello", HashMap::new()).await.unwrap();
    let omemo = ivan.omemo(ivan_path.clone()).await;
    wait_for(20, "Judy's OMEMO 2 key", || async {
        let s = chat.get_messages("", 10).await.unwrap();
        s.iter()
            .any(|m| text(m, "encryption") == "omemo2" && text(m, "state") != "pending")
            .then_some(())
    })
    .await;
    omemo
        .set_trust("judy@localhost", judy_device, "verified")
        .await
        .unwrap();

    let device = wait_for(20, "Judy's legacy key to be learned", || async {
        omemo
            .get_devices("judy@localhost")
            .await
            .unwrap()
            .into_iter()
            .find(|d| {
                d.get("device-id").and_then(|v| u32::try_from(v).ok()) == Some(judy_device)
                    && text(d, "protocol") == "omemo"
                    && !text(d, "fingerprint").is_empty()
            })
    })
    .await;
    assert_eq!(text(&device, "trust"), "verified");
}

/// A session that broke (a device's data rolled back, as when two copies of
/// it both used it): the reader can't decrypt, rebuilds the session and
/// tells the sender, and the next message is readable again.
#[tokio::test]
async fn broken_session_repairs_itself() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    fn copy(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }
    let zoe = TestDaemon::start().await.unwrap();
    let abe = TestDaemon::start().await.unwrap();
    let (zoe_path, zoe_account) = zoe.add_local("zoe").await;
    let (abe_path, _) = abe.add_local("abe").await;
    zoe.wait_published(&zoe_path).await;
    abe.wait_published(&abe_path).await;
    let chat = zoe
        .conversation(zoe_account.start_chat("abe@localhost").await.unwrap())
        .await;
    wait_for(20, "the conversation to be encrypted", || async {
        (chat.encryption().await.unwrap() != "none").then_some(())
    })
    .await;
    let abe_got = |body: &'static str| {
        let (abe, abe_path) = (&abe, abe_path.clone());
        async move {
            wait_for(30, "Abe's copy of the message", || async {
                let c = abe.conversation_with(&abe_path, "zoe@localhost").await?;
                let m = abe.conversation(c).await.get_messages("", 30).await.ok()?;
                m.into_iter().find(|m| {
                    text(m, "body") == body
                        || (text(m, "encryption") == "omemo-failed" && body == "?")
                })
            })
            .await
        }
    };
    chat.send("one", HashMap::new()).await.unwrap();
    abe_got("one").await;

    // Zoe's data as it is now, to roll back to.
    let snapshot = tempfile::tempdir().unwrap();
    let data = zoe.data.clone();
    zoe.daemon().await.quit().await.unwrap();
    drop(zoe);
    copy(data.path(), snapshot.path());
    let zoe = TestDaemon::start_with(data.clone()).await.unwrap();
    let accounts = zoe.daemon().await.list_accounts().await.unwrap();
    wait_until_connected(&zoe.account(accounts[0].clone()).await).await;
    let chat = zoe
        .conversation(zoe.conversations(&accounts[0]).await[0].clone())
        .await;
    chat.send("two", HashMap::new()).await.unwrap();
    abe_got("two").await;

    // Rolled back: Zoe reuses keys Abe has already moved past.
    zoe.daemon().await.quit().await.unwrap();
    drop(zoe);
    for entry in std::fs::read_dir(data.path()).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            std::fs::remove_dir_all(path).unwrap();
        } else {
            std::fs::remove_file(path).unwrap();
        }
    }
    copy(snapshot.path(), data.path());
    let zoe = TestDaemon::start_with(data.clone()).await.unwrap();
    let accounts = zoe.daemon().await.list_accounts().await.unwrap();
    wait_until_connected(&zoe.account(accounts[0].clone()).await).await;
    let chat = zoe
        .conversation(zoe.conversations(&accounts[0]).await[0].clone())
        .await;
    chat.send("three", HashMap::new()).await.unwrap();
    let broken = abe_got("?").await;
    assert_eq!(text(&broken, "encryption"), "omemo-failed");

    // Abe rebuilt the session and told Zoe: her next message reads again.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    chat.send("four", HashMap::new()).await.unwrap();
    let fixed = abe_got("four").await;
    assert_ne!(text(&fixed, "encryption"), "omemo-failed");
}

/// Two sessions between the same devices (here: Bea's data rolled back to
/// before her first, so she starts a second one): Cal switches to the new
/// one, and a message Bea still sends on the old one must read anyway.
#[tokio::test]
async fn replaced_session_still_reads() {
    if test_server().is_none() {
        eprintln!("PIOPIO_TEST_SERVER not set; skipping");
        return;
    }
    fn copy(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }
    fn restore(snapshot: &std::path::Path, data: &std::path::Path) {
        for entry in std::fs::read_dir(data).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                std::fs::remove_dir_all(path).unwrap();
            } else {
                std::fs::remove_file(path).unwrap();
            }
        }
        copy(snapshot, data);
    }
    async fn restart(data: std::sync::Arc<tempfile::TempDir>) -> (TestDaemon, String) {
        let bea = TestDaemon::start_with(data).await.unwrap();
        let accounts = bea.daemon().await.list_accounts().await.unwrap();
        wait_until_connected(&bea.account(accounts[0].clone()).await).await;
        let path = accounts[0].to_string();
        (bea, path)
    }
    async fn bea_chat(bea: &TestDaemon) -> piopio_dbus::ConversationProxy<'static> {
        let accounts = bea.daemon().await.list_accounts().await.unwrap();
        let account = bea.account(accounts[0].clone()).await;
        let path = match bea.conversations(&accounts[0]).await.first() {
            Some(p) => p.clone(),
            None => account.start_chat("cal@localhost").await.unwrap(),
        };
        let chat = bea.conversation(path).await;
        wait_for(20, "Bea's conversation to be encrypted", || async {
            (chat.encryption().await.unwrap() != "none").then_some(())
        })
        .await;
        chat
    }

    let bea = TestDaemon::start().await.unwrap();
    let cal = TestDaemon::start().await.unwrap();
    let (bea_path, _) = bea.add_local("bea").await;
    let (cal_path, cal_account) = cal.add_local("cal").await;
    bea.wait_published(&bea_path).await;
    cal.wait_published(&cal_path).await;
    let cal_got = |body: &'static str| {
        let (cal, cal_path) = (&cal, cal_path.clone());
        async move {
            wait_for(30, "Cal's copy of the message", || async {
                let c = cal.conversation_with(&cal_path, "bea@localhost").await?;
                let m = cal.conversation(c).await.get_messages("", 50).await.ok()?;
                m.into_iter().find(|m| {
                    text(m, "body") == body
                        || (text(m, "encryption") == "omemo-failed" && body == "?")
                })
            })
            .await
        }
    };

    // Bea before any session with Cal.
    let data = bea.data.clone();
    bea.daemon().await.quit().await.unwrap();
    drop(bea);
    let before = tempfile::tempdir().unwrap();
    copy(data.path(), before.path());

    // The first session: Bea writes, Cal answers.
    let (bea, _) = restart(data.clone()).await;
    let chat = bea_chat(&bea).await;
    chat.send("one", HashMap::new()).await.unwrap();
    cal_got("one").await;
    let cal_chat = cal
        .conversation(cal_account.start_chat("bea@localhost").await.unwrap())
        .await;
    cal_chat.send("hi", HashMap::new()).await.unwrap();
    wait_for(30, "Bea's copy of Cal's answer", || async {
        let m = chat.get_messages("", 30).await.ok()?;
        m.into_iter().find(|m| text(m, "body") == "hi").map(|_| ())
    })
    .await;
    bea.daemon().await.quit().await.unwrap();
    drop((chat, bea));
    let first = tempfile::tempdir().unwrap();
    copy(data.path(), first.path());

    // A second session: Bea as she was before the first one.
    restore(before.path(), data.path());
    let (bea, _) = restart(data.clone()).await;
    let chat = bea_chat(&bea).await;
    chat.send("two", HashMap::new()).await.unwrap();
    cal_got("two").await;
    bea.daemon().await.quit().await.unwrap();
    drop((chat, bea));

    // Back to the first session, which Cal has replaced by now.
    restore(first.path(), data.path());
    let (bea, _) = restart(data.clone()).await;
    let chat = bea_chat(&bea).await;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    chat.send("three", HashMap::new()).await.unwrap();
    let got = wait_for(30, "Cal's copy of the third message", || async {
        let c = cal.conversation_with(&cal_path, "bea@localhost").await?;
        let m = cal.conversation(c).await.get_messages("", 50).await.ok()?;
        m.into_iter()
            .rev()
            .find(|m| text(m, "body") == "three" || text(m, "encryption") == "omemo-failed")
    })
    .await;
    assert_eq!(
        text(&got, "body"),
        "three",
        "read with the replaced session"
    );
}
