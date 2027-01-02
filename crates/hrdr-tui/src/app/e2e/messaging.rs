//! Session messaging through a real TUI app: discovery, idle wake, busy-agent
//! queueing, the disable flag and session rotation. The peer is a second runtime
//! in the same process, registered in the suite's private discovery directory
//! (`HRDR_IPC_DIR`, set by `hrdr-test-support`).

use super::super::messaging_tools::RemoteMessaging;
use super::*;
use hrdr_agent::messaging::{
    Messaging,
    SendStatus,
};
use hrdr_agent::session_tools::{
    CallerRole,
    MessagingView,
    SessionListTool,
    SessionMessageTool,
};
use hrdr_tools::Tool;
use hrdr_tools::local_ipc::{
    SessionDescriptor,
    UserDirectory,
};

/// Start the app's messaging for its (freshly reserved) session.
async fn started(h: &mut Harness, name: &str) -> String {
    h.app.reserve_session_id(name);
    h.app.await_saves().await.expect("saves should succeed");
    h.app.sync_messaging();
    h.wait_for("messaging start", |msg| {
        matches!(msg, TurnMsg::MessagingStarted(..))
    })
    .await;
    assert!(
        h.app.messaging.is_active(),
        "messaging started: {:?}",
        h.app.toasts.last_body()
    );
    h.app.state().id.clone().expect("a reserved session id")
}

async fn peer(name: &str) -> Peer {
    let mailbox = hrdr_agent::Mailbox::new();
    let runtime = Messaging::start(
        UserDirectory::open().unwrap(),
        format!("peer-{name}-{}", std::process::id()),
        name.to_string(),
        "/peer/cwd".to_string(),
        mailbox.clone(),
    )
    .await
    .unwrap();
    Peer { runtime, mailbox }
}

/// A peer runtime and the mailbox it delivers onto, so a test can read what it
/// accepted as the envelope the agent would receive.
struct Peer {
    runtime: Messaging,
    mailbox: std::sync::Arc<hrdr_agent::Mailbox>,
}

impl std::ops::Deref for Peer {
    type Target = Messaging;

    fn deref(&self) -> &Messaging {
        &self.runtime
    }
}

impl Peer {
    fn next(&self) -> Option<hrdr_agent::Envelope> {
        self.mailbox.try_recv()
    }
}

async fn find(peer: &Messaging, session_id: &str) -> Option<SessionDescriptor> {
    peer.discover()
        .await
        .unwrap()
        .into_iter()
        .find(|descriptor| descriptor.session_id == session_id)
}

fn peer_texts(h: &Harness) -> Vec<String> {
    h.app
        .agent
        .try_lock()
        .unwrap()
        .messages_owned()
        .iter()
        .filter_map(|message| message.content.clone())
        .filter(|text| text.contains("[Verified peer agent message"))
        .collect()
}

fn list_tool(live: &hrdr_agent::AgentRegistry) -> SessionListTool {
    SessionListTool {
        live: live.clone(),
        caller: CallerRole::Main,
    }
}

fn message_tool(live: &hrdr_agent::AgentRegistry) -> SessionMessageTool {
    SessionMessageTool {
        live: live.clone(),
        caller: CallerRole::Main,
        max_attachment_bytes: None,
    }
}

fn cross_registry(
    view: MessagingView,
    peer_discovery: Option<std::sync::Arc<hrdr_agent::messaging::PeerDiscovery>>,
    remote: Option<RemoteMessaging>,
) -> hrdr_agent::AgentRegistry {
    let live = hrdr_agent::AgentRegistry::new();
    live.set_cross_session_messaging(Some(hrdr_agent::CrossSessionPeerContext {
        messaging: view,
        peer_discovery,
        remote,
    }));
    live
}

/// A running `!command` owes the model nothing, so a peer message does not wait
/// for it to end.
#[tokio::test]
async fn a_peer_message_does_not_wait_for_a_bang_command() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("noted".into())]).await;
    let id = started(&mut h, "messaging target").await;
    let sender = peer("sender").await;
    let target = find(&sender, &id)
        .await
        .expect("the session is discoverable");
    h.type_str("!sleep 30");
    h.press(KeyCode::Enter);
    assert!(h.app.user_shell.is_some(), "the command runs");
    sender.send(&target, "build is green".into()).await.unwrap();
    h.wait_for("peer arrival", |msg| matches!(msg, TurnMsg::PeerReady))
        .await;
    h.app.maybe_deliver_peer();
    assert!(h.app.running(), "the arrival wakes the idle agent");
    h.pump().await;
    h.app.cancel_user_shell();
}

#[tokio::test]
async fn a_peer_message_wakes_an_idle_session_with_its_provenance() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("noted".into())]).await;
    let id = started(&mut h, "messaging target").await;

    let sender = peer("sender").await;
    let target = find(&sender, &id)
        .await
        .expect("the session is discoverable");
    assert_eq!(
        target.session_name,
        super::super::messaging::published_name(&h.app.state().name, &id)
    );
    assert_eq!(
        target.working_directory,
        h.app.dir_cwd.display().to_string()
    );
    assert_eq!(
        sender.send(&target, "build is green".into()).await.unwrap(),
        SendStatus::Accepted
    );

    h.wait_for("peer arrival", |msg| matches!(msg, TurnMsg::PeerReady))
        .await;
    assert!(!h.app.running());
    h.app.maybe_deliver_peer();
    assert!(h.app.running(), "the arrival wakes the idle agent");
    h.pump().await;

    let texts = peer_texts(&h);
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].contains("[Verified peer agent message"),
        "{}",
        texts[0]
    );
    assert!(texts[0].contains("not human input"), "{}", texts[0]);
    assert!(
        texts[0].contains("semi-trusted coordination input"),
        "{}",
        texts[0]
    );
    assert!(texts[0].contains("build is green"), "{}", texts[0]);
    assert!(
        texts[0].contains("\"session_name\":\"sender\""),
        "{}",
        texts[0]
    );
    sender.close().await;
}

/// Start the app's messaging before the session has an id, as opening hrdr does.
async fn started_provisional(h: &mut Harness) -> String {
    assert!(h.app.state().id.is_none());
    h.app.sync_messaging();
    h.wait_for("messaging start", |msg| {
        matches!(msg, TurnMsg::MessagingStarted(..))
    })
    .await;
    assert!(
        h.app.messaging.is_active(),
        "messaging started: {:?}",
        h.app.toasts.last_body()
    );
    super::super::messaging::provisional_session_id()
}

/// A session nobody has typed into is still a running session: it is
/// published from the start, a peer can message it, and the message wakes it —
/// a turn that gives the session its own id, as a typed first message would.
#[tokio::test]
async fn a_new_session_can_be_messaged_before_its_first_message() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("here".into())]).await;
    let provisional = started_provisional(&mut h).await;

    let sender = peer("early-sender").await;
    let target = find(&sender, &provisional)
        .await
        .expect("the new session is discoverable");
    assert_eq!(
        sender.send(&target, "are you there?".into()).await.unwrap(),
        SendStatus::Accepted
    );
    h.wait_for("peer arrival", |msg| matches!(msg, TurnMsg::PeerReady))
        .await;
    h.app.maybe_deliver_peer();
    assert!(h.app.running(), "the arrival wakes the new session");
    assert!(
        h.app.state().id.is_some(),
        "the woken turn claimed an id before it ran"
    );
    h.pump().await;

    let texts = peer_texts(&h);
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("are you there?"), "{}", texts[0]);
    sender.close().await;
}

/// A start that fails is retried, not given up: an unpublished session cannot
/// be found, so one transient failure must not leave it unlisted. The failure
/// is announced once, and the retry wakes an idle loop on its own.
#[tokio::test]
async fn a_failed_start_is_retried_and_announced_once() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.messaging.fail_next_starts = 2;
    h.app
        .messaging
        .set_first_retry_delay(std::time::Duration::from_millis(50));
    // The bus folds a repeated toast into one entry and counts the repeats, so
    // the deliveries are the sum of those counts.
    let failure_notices = |h: &Harness| {
        h.app
            .toasts
            .history()
            .filter(|toast| toast.body.contains("session messaging unavailable"))
            .map(|toast| toast.count)
            .sum::<u32>()
    };

    for attempt in 1..=2 {
        h.app.sync_messaging();
        h.wait_for("a failed start", |msg| {
            matches!(msg, TurnMsg::MessagingStarted(_, _, Err(_)))
        })
        .await;
        assert!(!h.app.messaging.is_active(), "attempt {attempt} failed");
        h.wait_for("the retry wake", |msg| {
            matches!(msg, TurnMsg::MessagingRetry)
        })
        .await;
    }
    assert_eq!(failure_notices(&h), 1, "one notice, not one per attempt");

    let provisional = started_provisional(&mut h).await;
    let sender = peer("retry-sender").await;
    assert!(
        find(&sender, &provisional).await.is_some(),
        "the retried start published the session"
    );
    sender.close().await;
}

/// The first turn gives the session its id and auto-name, and its registration
/// is renamed in place: the same endpoint, now under the session's id, with what
/// a peer sent before the rename is still waiting on the mailbox.
#[tokio::test]
async fn a_new_session_keeps_its_registration_and_queued_peer_when_it_gets_an_id() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let provisional = started_provisional(&mut h).await;
    let sender = peer("rename-sender").await;
    let before = find(&sender, &provisional).await.unwrap();
    assert_eq!(
        sender.send(&before, "early".into()).await.unwrap(),
        SendStatus::Accepted
    );
    assert_eq!(h.app.messaging.pending(), 1);

    h.app.reserve_session_id("named by its first message");
    h.app.await_saves().await.expect("saves should succeed");
    let id = h.app.state().id.clone().unwrap();
    h.app.sync_messaging();
    h.wait_for("the rename", |msg| {
        matches!(msg, TurnMsg::MessagingRefreshed(..))
    })
    .await;

    let after = find(&sender, &id).await.expect("listed under its own id");
    assert_eq!(after.endpoint, before.endpoint, "renamed, not rotated");
    assert!(
        find(&sender, &provisional).await.is_none(),
        "the provisional id is gone"
    );
    assert_eq!(h.app.messaging.pending(), 1, "the mailbox carried it over");
    sender.close().await;
}

#[tokio::test]
async fn a_busy_session_leaves_peer_messages_on_its_mailbox() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let id = started(&mut h, "busy target").await;
    let sender = peer("busy-sender").await;
    let target = find(&sender, &id).await.unwrap();
    for text in ["first", "second"] {
        assert_eq!(
            sender.send(&target, text.into()).await.unwrap(),
            SendStatus::Accepted
        );
    }
    assert_eq!(h.app.messaging.pending(), 2);

    // A running turn drains the mailbox itself, so the wake has nothing to do:
    // both messages stay queued for it rather than being moved anywhere.
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.maybe_deliver_peer();
    h.app.maybe_deliver_peer();
    assert_eq!(
        h.app.registry.pending(hrdr_agent::MAIN_KEY).len(),
        2,
        "both peer messages wait for the running turn's next drain"
    );
    assert_eq!(
        h.app.messaging.pending(),
        2,
        "the mailbox is the only queue, and it still holds both"
    );
    sender.close().await;
}

/// A quit with a turn running does not discard the peer messages the cancel
/// leaves queued: they stay on the mailbox, so `close()` at exit counts them
/// once.
#[tokio::test]
async fn a_quit_during_a_turn_counts_the_peer_messages_it_cancels() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let id = started(&mut h, "exiting target").await;
    let sender = peer("exit-sender").await;
    let target = find(&sender, &id).await.unwrap();
    for text in ["queued", "in the mailbox"] {
        assert_eq!(
            sender.send(&target, text.into()).await.unwrap(),
            SendStatus::Accepted
        );
    }
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.maybe_deliver_peer();
    assert_eq!(h.app.registry.pending_peers(hrdr_agent::MAIN_KEY), 2);
    assert_eq!(h.app.messaging.pending(), 2);

    // The quit cancels the running turn, which leaves the special peer
    // deliveries queued; nothing more is delivered on the way out.
    h.app.request_quit();
    h.app.maybe_deliver_peer();
    assert_eq!(
        h.app.messaging.pending(),
        2,
        "the cancelled turn left the peer messages queued"
    );
    h.app.shutdown_messaging().await;
    assert_eq!(
        h.app.messaging.undelivered_on_exit, 2,
        "the closing mailbox counts them once"
    );
    assert!(
        find(&sender, &id).await.is_none(),
        "the exiting session leaves discovery"
    );
    sender.close().await;
}

/// An idle quit owes the sender of every peer message the mailbox still holds,
/// counted once by the closing runtime.
#[tokio::test]
async fn an_idle_quit_counts_the_peer_message_the_mailbox_still_holds() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let id = started(&mut h, "idle exit target").await;
    let sender = peer("idle-exit-sender").await;
    let target = find(&sender, &id).await.unwrap();
    assert_eq!(
        sender.send(&target, "unread".into()).await.unwrap(),
        SendStatus::Accepted
    );
    assert!(!h.app.running());
    assert_eq!(h.app.messaging.pending(), 1);

    // Nothing is running, so nothing cancels the message: it is still on the
    // mailbox when the runtime closes, and that count is the whole report.
    h.app.request_quit();
    h.app.shutdown_messaging().await;
    assert_eq!(h.app.messaging.undelivered_on_exit, 1);
    sender.close().await;
}

/// Replacing the session takes its peer messages with it: they were addressed
/// to the id being replaced, so they are discarded and the notice says how
/// many — and the next runtime does not deliver them.
#[tokio::test]
async fn a_rotation_discards_and_reports_the_peer_messages_of_the_replaced_session() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let id = started(&mut h, "rotating target").await;
    let sender = peer("rotation-sender").await;
    let target = find(&sender, &id).await.unwrap();
    for text in ["first", "second"] {
        assert_eq!(
            sender.send(&target, text.into()).await.unwrap(),
            SendStatus::Accepted
        );
    }
    assert_eq!(h.app.messaging.pending(), 2);

    // A different session id rotates the registration, closing the old runtime.
    h.app.state_mut().id = Some("replacement-session".into());
    h.app.sync_messaging();
    h.wait_for("the rotation notice", |msg| {
        matches!(msg, TurnMsg::System(text)
            if text.contains("2 peer message(s) for the previous session"))
    })
    .await;
    assert!(
        h.app.mailbox.is_empty(),
        "the replaced session's peers are discarded, not carried into the new one"
    );
    assert_eq!(h.app.messaging.pending(), 0);
    sender.close().await;
}

#[tokio::test]
async fn disabled_messaging_never_registers_the_session() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.messaging = super::super::messaging::MessagingState::new(false);
    h.app.reserve_session_id("hidden session");
    h.app.await_saves().await.expect("saves should succeed");
    h.app.sync_messaging();
    assert!(!h.app.messaging.is_active());
    assert!(!h.app.messaging.is_starting());

    let id = h.app.state().id.clone().unwrap();
    let sender = peer("disabled-sender").await;
    assert!(find(&sender, &id).await.is_none());
    sender.close().await;
}

#[tokio::test]
async fn a_replaced_session_stops_publishing_the_old_one() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let id = started(&mut h, "replaced session").await;
    let sender = peer("rotation-sender").await;
    let old = find(&sender, &id).await.unwrap();

    h.type_str("/new");
    h.press(KeyCode::Enter);
    assert!(h.app.state().id.is_none());
    h.app.sync_messaging();
    assert!(
        !h.app.messaging.is_active(),
        "the old registration is closed"
    );
    let unregistered = async {
        while find(&sender, &id).await.is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), unregistered)
        .await
        .expect("the old session leaves discovery");
    assert_eq!(
        sender.send(&old, "late".into()).await.unwrap(),
        SendStatus::Unavailable,
        "the old session no longer accepts messages"
    );
    sender.close().await;
}

async fn call(tool: &dyn Tool, args: serde_json::Value) -> anyhow::Result<String> {
    tool.execute(args, &hrdr_tools::ToolContext::new(".")).await
}

#[tokio::test]
async fn the_model_lists_other_sessions_and_messages_one_as_this_session() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let id = started(&mut h, "tool sender").await;
    let sessions = list_tool(&h.app.registry);
    let send = message_tool(&h.app.registry);
    let recipient = peer("recipient").await;
    let recipient_id = recipient.descriptor().session_id;

    let listed = call(&sessions, serde_json::json!({})).await.unwrap();
    assert!(listed.starts_with("<untrusted-content"), "{listed}");
    assert!(listed.contains(&recipient_id), "{listed}");
    assert!(listed.contains("/peer/cwd"), "{listed}");
    assert!(
        !listed.contains(&format!("\"{id}\"")),
        "a session does not list itself: {listed}"
    );
    assert!(
        !listed.contains("endpoint"),
        "no endpoint reaches the model"
    );

    let sent = call(
        &send,
        serde_json::json!({"session_id": recipient_id, "cwd": "/peer/cwd", "message": "rebase done"}),
    )
    .await
    .unwrap();
    assert!(sent.contains("\"accepted\""), "{sent}");
    let delivered = recipient.next().expect("the message was queued");
    assert_eq!(delivered.body.sent, "rebase done");
    let sender = match delivered.from {
        hrdr_agent::Origin::Peer(sender, _) => sender,
        other => panic!("the delivered message must carry its sender, got {other:?}"),
    };
    assert_eq!(sender.session_id, id, "the runtime names the sender");
    assert_eq!(sender.cwd, h.app.dir_cwd.display().to_string());

    let unknown = call(
        &send,
        serde_json::json!({"session_id": recipient_id, "cwd": "/elsewhere", "message": "hi"}),
    )
    .await
    .unwrap_err();
    assert!(
        unknown.to_string().contains("no running session"),
        "{unknown}"
    );
    recipient.close().await;
}

/// A send names a session that discovery found registered but not answering
/// by what it answered, rather than calling it not running — the two read
/// alike to the model, and only one of them is worth asking `sessions` about.
#[tokio::test]
async fn a_send_to_a_session_that_did_not_answer_says_why() {
    let _data_home = isolated_data_home();
    let own = peer("resolve-own").await;
    let other = peer("resolve-other").await;
    let target = other.descriptor();
    let (id, cwd) = (target.session_id.clone(), target.working_directory.clone());
    let resolve = |found| hrdr_agent::resolve_target(found, &own.descriptor().endpoint, &id, &cwd);

    let live = hrdr_agent::messaging::Discovery {
        live: vec![own.descriptor(), target.clone()],
        unreachable: Vec::new(),
    };
    assert_eq!(resolve(live).unwrap(), target);

    let silent = hrdr_agent::messaging::Discovery {
        live: vec![own.descriptor()],
        unreachable: vec![(target.clone(), "answered Unavailable".into())],
    };
    let error = resolve(silent).unwrap_err().to_string();
    assert!(
        error.contains("registered but did not answer (answered Unavailable)"),
        "{error}"
    );

    let gone = hrdr_agent::messaging::Discovery {
        live: vec![own.descriptor()],
        unreachable: Vec::new(),
    };
    let error = resolve(gone).unwrap_err().to_string();
    assert!(error.contains("no running session"), "{error}");

    // This session is never its own target, even under the name it was asked for.
    let mut mirror = own.descriptor();
    mirror.session_id = id.clone();
    mirror.working_directory = cwd.clone();
    let error = resolve(hrdr_agent::messaging::Discovery {
        live: vec![mirror],
        unreachable: Vec::new(),
    })
    .unwrap_err()
    .to_string();
    assert!(error.contains("no running session"), "{error}");
    own.close().await;
    other.close().await;
}

#[tokio::test]
async fn two_sessions_with_one_id_and_cwd_are_not_guessed_between() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    started(&mut h, "ambiguous sender").await;
    let id = format!("twin-{}", std::process::id());
    let mut twins = Vec::new();
    for _ in 0..2 {
        let mailbox = hrdr_agent::Mailbox::new();
        let runtime = Messaging::start(
            UserDirectory::open().unwrap(),
            id.clone(),
            "twin".into(),
            "/twin".into(),
            mailbox.clone(),
        )
        .await
        .unwrap();
        twins.push((runtime, mailbox));
    }
    let send = message_tool(&h.app.registry);
    let error = call(
        &send,
        serde_json::json!({"session_id": id, "cwd": "/twin", "message": "which?"}),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("more than one"), "{error}");
    for (twin, mailbox) in &twins {
        assert!(mailbox.is_empty(), "an ambiguous send reaches neither twin");
        twin.close().await;
    }
}

#[tokio::test]
async fn messaging_tools_are_registered_for_main_and_cross_session_needs_a_running_runtime() {
    let _data_home = isolated_data_home();
    let names = |enabled: bool| {
        let dir = tempfile::tempdir().unwrap();
        let mut config = AgentConfig {
            cwd: dir.path().to_path_buf(),
            sandbox: hrdr_tools::SandboxMode::None,
            ..Default::default()
        };
        config.session_messaging = enabled;
        let agent = hrdr_agent::Agent::new(config).unwrap();
        agent
            .tools()
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    };
    let on = names(true);
    assert!(on.iter().any(|name| name == "session_list"));
    assert!(on.iter().any(|name| name == "session_message"));
    let off = names(false);
    assert!(
        off.iter().any(|name| name == "session_list")
            && off.iter().any(|name| name == "session_message"),
        "main agents get the message tools even when cross-session messaging is disabled: {off:?}"
    );

    // A main agent's session_list still works without a cross-session runtime
    // (it lists own sub-agents and says cross-session is unavailable); a
    // cross-session send is refused as not running.
    let idle = super::super::messaging::MessagingState::new(true);
    let live = cross_registry(idle.view(), None, None);
    let listing = call(&list_tool(&live), serde_json::json!({}))
        .await
        .unwrap();
    assert!(
        listing.contains("cross-session messaging is not running"),
        "{listing}"
    );
    let error = call(
        &message_tool(&live),
        serde_json::json!({"session_id": "other", "cwd": "/other", "message": "hi"}),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("not running"), "{error}");
}

/// A brand-new session gets its id as its first turn starts, so the model's
/// first reply can call a cross-session messaging tool before the start has
/// landed; `session_message` waits for the runtime rather than failing early.
#[tokio::test]
async fn a_cross_session_tool_called_while_messaging_starts_waits_for_it() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.reserve_session_id("racing session");
    h.app.await_saves().await.expect("saves should succeed");
    h.app.sync_messaging();
    let send = message_tool(&h.app.registry);
    let sending = tokio::spawn(async move {
        call(
            &send,
            serde_json::json!({"session_id": "absent", "cwd": "/absent", "message": "hi"}),
        )
        .await
    });
    h.wait_for("messaging start", |msg| {
        matches!(msg, TurnMsg::MessagingStarted(..))
    })
    .await;
    let error = sending
        .await
        .unwrap()
        .expect_err("the tool waited for the start, then discovery found nobody");
    assert!(
        error.to_string().contains("no running session"),
        "the cross-session send ran after the runtime started: {error}"
    );
}

/// Between a turn's end and its `Done` the agent is already idle, but the turn
/// still owns its handle. A peer message arriving then must wait for that
/// `Done` — which relaunches for anything queued — rather than start a turn the
/// late `Done` would then mistake for its own.
#[tokio::test]
async fn a_peer_message_arriving_before_done_is_run_after_it() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("handled".into())]).await;
    let id = started(&mut h, "done race").await;
    let sender = peer("done-race-sender").await;
    let target = find(&sender, &id).await.unwrap();
    assert_eq!(
        sender.send(&target, "check the logs".into()).await.unwrap(),
        SendStatus::Accepted
    );

    // The finished turn's `Done` has not been handled yet.
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.turn_handle = Some(tokio::spawn(async {}));
    h.app.registry.end_turn(hrdr_agent::MAIN_KEY);
    assert!(!h.app.running());
    h.app.maybe_deliver_peer();
    assert_eq!(
        h.app.registry.pending(hrdr_agent::MAIN_KEY).len(),
        1,
        "queued behind the finishing turn"
    );
    assert!(!h.app.running(), "no turn is started under the old handle");

    h.finish_turn();
    assert!(
        h.app.running(),
        "Done relaunches for the queued peer message"
    );
    h.pump().await;
    let texts = peer_texts(&h);
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("check the logs"));
    sender.close().await;
}

/// A stale start that finishes after another runtime is already active on
/// `self.mailbox` must shut down without draining peer messages queued for the
/// active session.
#[tokio::test]
async fn a_stale_start_with_an_active_runtime_preserves_queued_peer_messages() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let id = started(&mut h, "live session").await;
    let sender = peer("active-sender").await;
    let target = find(&sender, &id).await.unwrap();
    assert_eq!(
        sender.send(&target, "keep me".into()).await.unwrap(),
        SendStatus::Accepted
    );
    assert_eq!(h.app.messaging.pending(), 1);

    let stale = std::sync::Arc::new(
        Messaging::start(
            UserDirectory::open().unwrap(),
            "stale-session".into(),
            "stale".into(),
            "/stale".into(),
            h.app.mailbox.clone(),
        )
        .await
        .unwrap(),
    );
    h.app.on_messaging_started(
        super::super::messaging::Published {
            id: "stale-session".into(),
            name: "stale".into(),
            cwd: "/stale".into(),
        },
        false,
        Ok(stale.clone()),
    );

    assert!(
        !stale.is_open(),
        "the stale runtime stopped accepting immediately"
    );
    assert!(h.app.messaging.is_active());
    assert_eq!(
        h.app.messaging.pending(),
        1,
        "peer messages queued for the active session survive a stale start"
    );
    assert_eq!(
        h.app.mailbox.first_peer().map(|(_, _, body)| body),
        Some("keep me".to_string())
    );
    stale.close().await;
    sender.close().await;
}

#[tokio::test]
async fn sessions_tool_lists_remote_peers_with_online_flag_and_no_rows_when_offline() {
    use hrdr_agent::messaging::{
        InstallKey,
        NetworkListener,
        NetworkTransport,
        PeerConfig,
        PeerDiscovery,
        PeerTransport,
        PeerTrust,
    };
    use hrdr_agent::seam::Mailbox;
    use std::net::{
        Ipv4Addr,
        SocketAddr,
    };
    use std::sync::{
        Arc,
        Mutex,
    };

    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let _id = started(&mut h, "remote sessions listing").await;

    // Without remote peers, output stays backwards-compatible (no `peers` key).
    let local_only = list_tool(&cross_registry(h.app.messaging.view(), None, None));
    let raw_local = call(&local_only, serde_json::json!({})).await.unwrap();
    assert!(!raw_local.contains("\"peers\""), "{raw_local}");

    let client_key = Arc::new(InstallKey::generate());
    let online_key = Arc::new(InstallKey::generate());
    let mut trust = PeerTrust::new();
    trust.insert_install_key(&client_key, Some("local".into()));

    let listener = NetworkListener::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        "remote-sess-1".into(),
        "remote-alpha".into(),
        "/remote/work".into(),
        Some("box-online".into()),
        Arc::clone(&online_key),
        Arc::new(Mutex::new(trust)),
        Mailbox::new(),
        None,
    )
    .await
    .unwrap();

    let closed_listener = tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);

    let transport = Arc::new(NetworkTransport::new(
        Arc::clone(&client_key),
        "local-sess".into(),
        "local".into(),
        "/local".into(),
        None,
    ));
    let peers = vec![
        PeerConfig {
            name: "box-online".into(),
            host: "127.0.0.1".into(),
            port: listener.local_addr().port(),
            public_key: Some(online_key.public_key_b64()),
            noise_public_key: Some(online_key.noise_keypair().public_key_b64()),
            transport: PeerTransport::Tcp,
        },
        PeerConfig {
            name: "box-offline".into(),
            host: "127.0.0.1".into(),
            port: closed_port,
            public_key: Some(online_key.public_key_b64()),
            noise_public_key: Some(online_key.noise_keypair().public_key_b64()),
            transport: PeerTransport::Tcp,
        },
    ];
    let tool = list_tool(&cross_registry(
        h.app.messaging.view(),
        Some(Arc::new(PeerDiscovery::new(transport, peers))),
        None,
    ));

    let wrapped = call(&tool, serde_json::json!({})).await.unwrap();
    let start = wrapped.find('{').expect("json start");
    let end = wrapped.rfind('}').expect("json end");
    let parsed: serde_json::Value = serde_json::from_str(&wrapped[start..=end]).unwrap();
    let peer_rows = parsed["peers"].as_array().expect("peers array");
    assert_eq!(peer_rows.len(), 2);

    let online_row = peer_rows
        .iter()
        .find(|p| p["name"] == "box-online")
        .unwrap();
    assert_eq!(online_row["online"], true);
    assert_eq!(online_row["paired"], true);
    assert_eq!(online_row["fingerprint"], online_key.fingerprint());
    let online_sessions = online_row["sessions"].as_array().unwrap();
    assert_eq!(online_sessions.len(), 1);
    assert_eq!(online_sessions[0]["session_id"], "remote-sess-1");

    let offline_row = peer_rows
        .iter()
        .find(|p| p["name"] == "box-offline")
        .unwrap();
    assert_eq!(offline_row["online"], false);
    assert_eq!(offline_row["paired"], true);
    assert!(offline_row["sessions"].as_array().unwrap().is_empty());

    listener.close().await;
}

#[tokio::test]
async fn message_session_tool_delivers_queues_offline_and_refuses_unpaired_remote_peers() {
    use hrdr_agent::messaging::{
        InstallKey,
        NetworkListener,
        NetworkTransport,
        Outbox,
        PeerConfig,
        PeerTransport,
        PeerTrust,
    };
    use hrdr_agent::seam::Mailbox;
    use std::net::{
        Ipv4Addr,
        SocketAddr,
    };
    use std::sync::{
        Arc,
        Mutex,
    };
    use std::time::Duration;

    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let _id = started(&mut h, "remote message sender").await;

    let client_key = Arc::new(InstallKey::generate());
    let online_key = Arc::new(InstallKey::generate());
    let mut trust = PeerTrust::new();
    trust.insert_install_key(&client_key, Some("local".into()));

    let remote_mailbox = Mailbox::new();
    let listener = NetworkListener::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        "remote-target-1".into(),
        "remote-alpha".into(),
        "/remote/work".into(),
        Some("box-online".into()),
        Arc::clone(&online_key),
        Arc::new(Mutex::new(trust)),
        Arc::clone(&remote_mailbox),
        None,
    )
    .await
    .unwrap();

    let closed_listener = tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);

    let outbox_dir = tempfile::tempdir().unwrap();
    let outbox = Arc::new(
        Outbox::open(outbox_dir.path().join("outbox"))
            .unwrap()
            .with_wait_duration(Duration::from_millis(120))
            .with_send_retry_delay(Duration::from_millis(25)),
    );
    let transport = Arc::new(NetworkTransport::new(
        Arc::clone(&client_key),
        "local-sess".into(),
        "local".into(),
        "/local".into(),
        None,
    ));
    let peers = Arc::new(vec![
        PeerConfig {
            name: "box-online".into(),
            host: "127.0.0.1".into(),
            port: listener.local_addr().port(),
            public_key: Some(online_key.public_key_b64()),
            noise_public_key: Some(online_key.noise_keypair().public_key_b64()),
            transport: PeerTransport::Tcp,
        },
        PeerConfig {
            name: "box-offline".into(),
            host: "127.0.0.1".into(),
            port: closed_port,
            public_key: Some(online_key.public_key_b64()),
            noise_public_key: Some(online_key.noise_keypair().public_key_b64()),
            transport: PeerTransport::Tcp,
        },
        PeerConfig {
            name: "box-unpaired".into(),
            host: "127.0.0.1".into(),
            port: closed_port,
            public_key: None,
            noise_public_key: None,
            transport: PeerTransport::Tcp,
        },
    ]);

    let cross = cross_registry(
        h.app.messaging.view(),
        None,
        Some(RemoteMessaging {
            transport,
            peers,
            outbox: Arc::clone(&outbox),
        }),
    );
    let tool = message_tool(&cross);

    // 1. Unknown peer is refused.
    let err = call(
        &tool,
        serde_json::json!({
            "session_id": "remote-target-1",
            "cwd": "/remote/work",
            "message": "hello?",
            "peer": "nonexistent",
        }),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("unknown remote peer"), "{err}");

    // 2. Unpaired peer is refused.
    let err = call(
        &tool,
        serde_json::json!({
            "session_id": "remote-target-1",
            "cwd": "/remote/work",
            "message": "hello?",
            "peer": "box-unpaired",
        }),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("not paired"), "{err}");

    // 3. Online paired peer delivers immediately and empties outbox.
    let delivered_json: serde_json::Value = serde_json::from_str(
        &call(
            &tool,
            serde_json::json!({
                "session_id": "remote-target-1",
                "cwd": "/remote/work",
                "message": "remote ping",
                "peer": "box-online",
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(delivered_json["status"], "accepted");
    assert_eq!(delivered_json["peer"], "box-online");
    assert!(outbox.is_empty().unwrap());
    let received = remote_mailbox.try_recv().expect("remote mailbox received");
    assert_eq!(received.body.sent, "remote ping");

    // 4. Offline paired peer queues in durable outbox for retry.
    let offline_json: serde_json::Value = serde_json::from_str(
        &call(
            &tool,
            serde_json::json!({
                "session_id": "remote-target-offline",
                "cwd": "/remote/work",
                "message": "queue me",
                "peer": "box-offline",
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(offline_json["status"], "queued_offline");
    assert_eq!(offline_json["peer"], "box-offline");
    assert!(
        offline_json["meaning"]
            .as_str()
            .unwrap()
            .contains("peer offline — message queued in outbox for retry")
    );
    assert_eq!(outbox.len().unwrap(), 1);

    // 5. Wrong remote session id returns unauthorized and does not remain in outbox.
    let refused_json: serde_json::Value = serde_json::from_str(
        &call(
            &tool,
            serde_json::json!({
                "session_id": "wrong-session-id",
                "cwd": "/remote/work",
                "message": "nope",
                "peer": "box-online",
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(refused_json["status"], "unauthorized");
    assert_eq!(outbox.len().unwrap(), 1);

    listener.close().await;
}

#[tokio::test]
async fn sessions_tool_reports_harness_and_delivery_shape() {
    use hrdr_agent::messaging::{
        DeliveryShape,
        Harness as PeerHarness,
    };

    assert_eq!(PeerHarness::Hrdr.delivery_shape(), DeliveryShape::Wake);
    assert_eq!(PeerHarness::Codex.delivery_shape(), DeliveryShape::Wake);
    assert_eq!(
        PeerHarness::Claude.delivery_shape(),
        DeliveryShape::PromptBoundary
    );
    assert_eq!(
        PeerHarness::Agy.delivery_shape(),
        DeliveryShape::PromptBoundary
    );

    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let _id = started(&mut h, "observer").await;

    let codex_peer = Messaging::start_for_harness(
        UserDirectory::open().unwrap(),
        format!("codex-peer-{}", std::process::id()),
        "codex-session".into(),
        "/repo/codex".into(),
        PeerHarness::Codex,
        hrdr_agent::Mailbox::new(),
    )
    .await
    .unwrap();
    let claude_peer = Messaging::start_for_harness(
        UserDirectory::open().unwrap(),
        format!("claude-peer-{}", std::process::id()),
        "claude-session".into(),
        "/repo/claude".into(),
        PeerHarness::Claude,
        hrdr_agent::Mailbox::new(),
    )
    .await
    .unwrap();

    let tool = list_tool(&h.app.registry);
    let raw = call(&tool, serde_json::json!({})).await.unwrap();
    let json_body = raw
        .lines()
        .skip_while(|line| !line.starts_with('{'))
        .take_while(|line| !line.starts_with("</untrusted-content-"))
        .collect::<Vec<_>>()
        .join("\n");
    let parsed: serde_json::Value = serde_json::from_str(&json_body).unwrap();
    let sessions = parsed["sessions"].as_array().unwrap();

    let codex_row = sessions
        .iter()
        .find(|row| row["session_id"] == codex_peer.descriptor().session_id)
        .expect("codex peer listed");
    assert_eq!(codex_row["harness"], "codex");
    assert_eq!(codex_row["delivery"], "wake");

    let claude_row = sessions
        .iter()
        .find(|row| row["session_id"] == claude_peer.descriptor().session_id)
        .expect("claude peer listed");
    assert_eq!(claude_row["harness"], "claude");
    assert_eq!(claude_row["delivery"], "prompt_boundary");

    codex_peer.close().await;
    claude_peer.close().await;
}

#[tokio::test]
async fn an_authenticated_peer_rename_renames_an_auto_named_session_without_waking_the_model() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("should not run".into())]).await;
    let id = started(&mut h, "initial auto name").await;
    assert!(!h.app.state().named_by_user);

    let sender = peer("orchestrator").await;
    let target = find(&sender, &id)
        .await
        .expect("the target session is discoverable");
    let body = serde_json::json!({ "name": "  coordinated worker \u{202e}\nextra  " }).to_string();
    assert_eq!(
        sender
            .send_with_content_type(
                &target,
                hrdr_agent::messaging::CONTENT_TYPE_SESSION_RENAME,
                body,
            )
            .await
            .unwrap(),
        SendStatus::Accepted
    );

    h.wait_for("peer rename arrival", |msg| {
        matches!(msg, TurnMsg::PeerReady)
    })
    .await;
    h.app.maybe_deliver_peer();

    assert!(
        !h.app.running(),
        "a peer rename control envelope must not wake the model"
    );
    assert!(
        peer_texts(&h).is_empty(),
        "a peer rename must not inject a peer chat turn into the transcript"
    );
    assert_eq!(h.app.state().name, "coordinated worker");
    assert!(!h.app.state().named_by_user);
    assert!(
        h.app.terminal_title().contains("coordinated worker"),
        "terminal title reflects the new name: {}",
        h.app.terminal_title()
    );
    assert_eq!(
        h.app.toasts.last_body(),
        Some("session renamed to 'coordinated worker' by peer orchestrator")
    );
    h.app.await_saves().await.expect("saves should succeed");
    sender.close().await;
}

#[tokio::test]
async fn a_peer_rename_respects_a_user_pinned_session_name() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("should not run".into())]).await;
    let id = started(&mut h, "pinned by user").await;
    h.app.state_mut().name = "my pinned session".into();
    h.app.state_mut().named_by_user = true;
    {
        let mut cell = h.app.session_name.lock().unwrap();
        cell.named_by_user = true;
    }

    let sender = peer("orchestrator").await;
    let target = find(&sender, &id)
        .await
        .expect("the target session is discoverable");
    let body = serde_json::json!({ "name": "attempted override" }).to_string();
    assert_eq!(
        sender
            .send_with_content_type(
                &target,
                hrdr_agent::messaging::CONTENT_TYPE_SESSION_RENAME,
                body,
            )
            .await
            .unwrap(),
        SendStatus::Accepted
    );

    h.wait_for("peer rename arrival", |msg| {
        matches!(msg, TurnMsg::PeerReady)
    })
    .await;
    h.app.maybe_deliver_peer();

    assert!(
        !h.app.running(),
        "an ignored peer rename must not wake the model"
    );
    assert!(peer_texts(&h).is_empty());
    assert_eq!(h.app.state().name, "my pinned session");
    assert!(h.app.state().named_by_user);
    assert_eq!(
        h.app.toasts.last_body(),
        Some(
            "peer orchestrator requested rename to 'attempted override' (ignored: session name is pinned)"
        )
    );
    sender.close().await;
}

fn register_subagent_entry(
    live: &hrdr_agent::AgentRegistry,
    bg_id: u64,
    label: &str,
    peer_access: bool,
) -> (u64, std::sync::Arc<hrdr_agent::Mailbox>) {
    let key = live.next_id();
    let mailbox = hrdr_agent::Mailbox::new();
    let dir = tempfile::tempdir().unwrap();
    let agent = hrdr_agent::Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        delegated: true,
        subagents: false,
        ..Default::default()
    })
    .unwrap();
    live.register(hrdr_agent::AgentEntry {
        key,
        bg_id: Some(bg_id),
        tool_id: None,
        label: label.to_string(),
        profile: None,
        model: "test-model".into(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: false,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::Read,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: Default::default(),
        events: hrdr_agent::event_log(),
        stamp: std::sync::Arc::new(hrdr_agent::StampSource::new()),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: hrdr_agent::AgentState::Loaded(hrdr_agent::AgentHandle::new(agent)),
        mailbox: mailbox.clone(),
        running: true,
        compacting: false,
        done: false,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access,
        residency: None,
    });
    (key, mailbox)
}

/// Main -> its own sub-agent goes through `session_message` `target: task#<id>`
/// as a plain user-like orchestrator instruction: no peer framing and no
/// untrusted-content wrapper.
#[tokio::test]
async fn main_message_to_own_subagent_delivers_plain_orchestrator_instruction() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let _id = started(&mut h, "main sender").await;
    let (_key, sub_mailbox) = register_subagent_entry(&h.app.registry, 7, "worker", false);

    let send = message_tool(&h.app.registry);
    let out = call(
        &send,
        serde_json::json!({"target": "task#7", "message": "review the diff"}),
    )
    .await
    .unwrap();
    assert!(
        out.contains("Queued instruction for background task #7"),
        "{out}"
    );

    let delivered = sub_mailbox
        .try_recv()
        .expect("the own sub-agent receives the instruction");
    assert_eq!(delivered.from, hrdr_agent::Origin::Orchestrator);
    assert_eq!(
        delivered.from.message_origin(),
        hrdr_agent::MessageOrigin::User
    );
    assert_eq!(delivered.body.sent, "review the diff");
    assert!(
        !delivered.body.sent.contains("[Verified")
            && !delivered.body.sent.contains("<untrusted-content-")
            && !delivered.body.sent.contains("<verified-agent-message-"),
        "a main-to-own-sub-agent instruction carries no peer/untrusted wrapper: {}",
        delivered.body.sent
    );
}

/// A sub-agent's message to its own main agent lands on the main mailbox,
/// wakes an idle main agent even with cross-session messaging disabled, and is
/// delivered with the sub-agent verified marker (not the untrusted wrapper) as
/// peer provenance.
#[tokio::test]
async fn subagent_message_wakes_idle_main_with_verified_subagent_marker() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("noted".into())]).await;
    // Cross-session messaging is never started here; same-session subagent
    // ingress must still wake the idle main agent.
    assert!(!h.app.messaging.is_active());
    let (key, _sub_mailbox) = register_subagent_entry(&h.app.registry, 8, "worker", false);

    let send = SessionMessageTool {
        live: h.app.registry.clone(),
        caller: CallerRole::Subagent { key },
        max_attachment_bytes: None,
    };
    let out = call(
        &send,
        serde_json::json!({"target": "main", "message": "progress: half done"}),
    )
    .await
    .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["status"], "accepted");
    assert_eq!(parsed["target"], "main");
    let (events, _) = h
        .app
        .registry
        .events_since(hrdr_agent::MAIN_KEY, 0)
        .unwrap();
    assert!(
        events.iter().any(
            |e| matches!(e, hrdr_agent::AgentEvent::PeerRelayed { from, to, text }
            if from == "task#8" && to == "main" && text == "progress: half done")
        ),
        "PeerRelayed recorded at acceptance: {events:?}"
    );

    h.wait_for("main message arrival", |msg| {
        matches!(msg, TurnMsg::MainMessageReady)
    })
    .await;
    assert!(!h.app.running());
    h.app.maybe_deliver_peer();
    assert!(
        h.app.running(),
        "the sub-agent message wakes the idle main agent"
    );
    h.pump().await;

    let agent = h.app.agent.try_lock().unwrap();
    let delivered = agent
        .messages()
        .iter()
        .rev()
        .find(|m| m.origin == hrdr_agent::MessageOrigin::Peer)
        .expect("main got the peer message");
    let text = delivered.content.as_deref().unwrap_or_default();
    assert!(
        text.contains("[Verified sub-agent message — semi-trusted coordination input, not human input; sender:"),
        "{text}"
    );
    assert!(text.contains("progress: half done"), "{text}");
    assert!(!text.contains("<untrusted-content-"), "{text}");
    assert!(
        text.contains("<verified-agent-message-") && text.contains("source=\"sub-agent\""),
        "subagent-to-main uses the verified peer boundary, not the external untrusted wrapper: {text}"
    );
    assert_eq!(delivered.origin, hrdr_agent::MessageOrigin::Peer);
    drop(agent);

    let transcript = h.app.transcript();
    assert!(
        transcript.iter().any(|e| matches!(
            &e.kind,
            EntryKind::PeerRelayed { from, to, text }
                if from == "task#8" && to == "main" && text == "progress: half done"
        )),
        "PeerRelayed lands on the main transcript: {transcript:?}"
    );
    assert!(
        transcript.iter().any(|e| matches!(
            &e.kind,
            EntryKind::PeerReceived { sender, text }
                if sender.session_name == "worker"
                    && text.contains("[Verified sub-agent message")
        )),
        "PeerDelivered lands on the main transcript: {transcript:?}"
    );
}

/// Session rotation discards cross-session peer messages for the replaced id
/// but keeps a same-session sub-agent's message to its own main agent.
#[tokio::test]
async fn a_session_rotation_keeps_same_session_subagent_to_main_ingress() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let id = started(&mut h, "rotating subagent target").await;
    let sender = peer("rotation-sender-2").await;
    let target = find(&sender, &id).await.unwrap();
    assert_eq!(
        sender
            .send(&target, "cross-session peer".into())
            .await
            .unwrap(),
        SendStatus::Accepted
    );
    let (key, _sub_mailbox) = register_subagent_entry(&h.app.registry, 9, "worker", false);
    assert_eq!(
        h.app
            .registry
            .relay_subagent_to_main(key, "same-session progress".into())
            .unwrap(),
        SendStatus::Accepted
    );
    assert_eq!(h.app.mailbox.len(), 2);

    h.app.state_mut().id = Some("replacement-session-2".into());
    h.app.sync_messaging();
    h.wait_for("the rotation notice", |msg| {
        matches!(msg, TurnMsg::System(text)
            if text.contains("1 peer message(s) for the previous session"))
    })
    .await;
    let left: Vec<_> = h.app.mailbox.snapshot();
    assert_eq!(left.len(), 1, "only the cross-session peer was discarded");
    assert!(matches!(
        &left[0].from,
        hrdr_agent::Origin::Peer(_, hrdr_agent::PeerKind::SubagentToMain)
    ));
    assert_eq!(left[0].body.sent, "same-session progress");
    sender.close().await;
}

#[tokio::test]
async fn a_disabled_cross_session_runtime_still_lists_subagents_and_reports_not_running() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.messaging = super::super::messaging::MessagingState::new(false);
    h.app.registry.set_cross_session_messaging(None);

    let listed = call(&list_tool(&h.app.registry), serde_json::json!({}))
        .await
        .unwrap();
    assert!(
        listed.contains("cross-session messaging is not running for this session"),
        "{listed}"
    );
    assert!(listed.contains("\"subagents\": []"), "{listed}");

    let error = call(
        &message_tool(&h.app.registry),
        serde_json::json!({"session_id": "other", "cwd": "/other", "message": "hi"}),
    )
    .await
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("cross-session messaging is not running"),
        "{error}"
    );
}

/// One received and one sent peer message entry, the received text framed the
/// way delivery stores it: the model-facing provenance header plus the verified
/// wrapper around the peer's body. Both bodies run onto a second line, so a
/// test can tell the folded summary from the opened message.
fn peer_message_entries() -> (Entry, Entry) {
    let sender = hrdr_agent::PeerIdentity {
        session_id: "peer-session".into(),
        session_name: "reviewer".into(),
        cwd: "/repo".into(),
        agent: "reviewer".into(),
        machine: Some("workstation".into()),
        fingerprint: None,
        harness: None,
    };
    let received = hrdr_agent::PeerMessage {
        sender: sender.clone(),
        body: "the peer's line\nSECOND-RECEIVED-LINE".into(),
        content_type: hrdr_agent::messaging::DEFAULT_CONTENT_TYPE.into(),
        attachments: Vec::new(),
    }
    .framed();
    (
        Entry::now(EntryKind::PeerReceived {
            sender,
            text: received,
        }),
        Entry::now(EntryKind::PeerRelayed {
            from: "task#8".into(),
            to: "main".into(),
            text: "the reply to the peer\nSECOND-SENT-LINE".into(),
        }),
    )
}

/// A cell inside the screen rect the last frame published for the peer entry at
/// `idx` — the block's first text row.
fn peer_cell(app: &App, idx: usize) -> (u16, u16) {
    app.tool_hits
        .iter()
        .find(|(_, target)| *target == ui::ChunkTarget::Entry(idx))
        .map(|(rect, _)| (rect.x + 2, rect.y + 1))
        .unwrap_or_else(|| panic!("peer entry {idx} publishes a click target"))
}

/// One rendered frame's rows as plain text.
fn screen_rows(buf: &Buffer) -> Vec<String> {
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect()
        })
        .collect()
}

/// The screen row of `rows` holding `needle`.
fn row_of(rows: &[String], needle: &str, screen: &str) -> u16 {
    rows.iter()
        .position(|row| row.contains(needle))
        .map(|i| i as u16)
        .unwrap_or_else(|| panic!("{needle:?} must render:\n{screen}"))
}

/// A received and a sent peer message each fold to one summary line naming the
/// direction and the message's first content line, on the theme's peer surface
/// with its own left bar. A click opens that message's header and clean body in
/// place, and a second click folds it back.
#[tokio::test]
async fn peer_messages_fold_to_summary_lines_and_open_on_click() {
    let mut h = Harness::new(vec![]).await;
    h.app.clear_transcript();
    let (received, sent) = peer_message_entries();
    h.app.push_entry(received);
    h.app.push_entry(sent);

    let theme = h.app.theme.clone();
    let buf = h.frame();
    let screen = buffer_to_string(&buf);
    let rows = screen_rows(&buf);
    let cell = |buf: &Buffer, x: u16, y: u16| buf.cell(Position::new(x, y)).expect("cell").clone();
    let check = |buf: &Buffer, y: u16, border: Color, bg: Color, what: &str, screen: &str| {
        let bar = cell(buf, 0, y);
        assert_eq!(bar.symbol(), ui::BORDER_BAR, "{what}: left bar:\n{screen}");
        assert_eq!(bar.fg, border, "{what}: bar colour:\n{screen}");
        assert_eq!(bar.bg, bg, "{what}: bar background:\n{screen}");
        assert_eq!(
            cell(buf, 2, y).bg,
            bg,
            "{what}: block background:\n{screen}"
        );
    };

    // Folded: one summary line per message, no header and no body beyond the
    // first line the summary quotes.
    assert!(
        screen.contains("received message from reviewer@workstation: the peer's line"),
        "{screen}"
    );
    assert!(
        screen.contains("sent message to main: the reply to the peer"),
        "{screen}"
    );
    for hidden in [
        "← peer message from",
        "→ peer message from",
        "SECOND-RECEIVED-LINE",
        "SECOND-SENT-LINE",
    ] {
        assert!(
            !screen.contains(hidden),
            "{hidden} while collapsed:\n{screen}"
        );
    }
    check(
        &buf,
        row_of(&rows, "received message from", &screen),
        theme.peer_received_border,
        theme.peer_received_bg,
        "received summary",
        &screen,
    );
    check(
        &buf,
        row_of(&rows, "sent message to main", &screen),
        theme.peer_sent_border,
        theme.peer_sent_bg,
        "sent summary",
        &screen,
    );

    // Open the received message: its own header and full body appear, on the
    // same direction's surface and bar.
    let (x, y) = peer_cell(&h.app, 0);
    click_at(&mut h.app, x, y);
    let buf = h.frame();
    let screen = buffer_to_string(&buf);
    let rows = screen_rows(&buf);
    assert!(
        screen.contains("← peer message from reviewer@workstation"),
        "{screen}"
    );
    assert!(screen.contains("SECOND-RECEIVED-LINE"), "{screen}");
    assert!(
        !screen.contains("SECOND-SENT-LINE"),
        "the other message stays folded:\n{screen}"
    );
    check(
        &buf,
        row_of(&rows, "← peer message from", &screen),
        theme.peer_received_border,
        theme.peer_received_bg,
        "received header",
        &screen,
    );
    check(
        &buf,
        row_of(&rows, "SECOND-RECEIVED-LINE", &screen),
        theme.peer_received_border,
        theme.peer_received_bg,
        "received body",
        &screen,
    );

    // Open the sent message too.
    let (x, y) = peer_cell(&h.app, 1);
    click_at(&mut h.app, x, y);
    let buf = h.frame();
    let screen = buffer_to_string(&buf);
    let rows = screen_rows(&buf);
    assert!(
        screen.contains("→ peer message from task#8 to main"),
        "{screen}"
    );
    assert!(screen.contains("SECOND-SENT-LINE"), "{screen}");
    check(
        &buf,
        row_of(&rows, "SECOND-SENT-LINE", &screen),
        theme.peer_sent_border,
        theme.peer_sent_bg,
        "sent body",
        &screen,
    );
    for framing in [
        "[Verified",
        "[peer DM",
        "source: peer agent",
        "source: sub-agent",
        "<verified-agent-message",
        "</verified-agent-message",
        "[The block above",
    ] {
        assert!(!screen.contains(framing), "{framing} surfaced:\n{screen}");
    }
    assert_ne!(
        theme.peer_received_bg, theme.peer_sent_bg,
        "sent and received blocks sit on distinct surfaces"
    );
    assert_ne!(
        theme.peer_received_border, theme.peer_sent_border,
        "sent and received blocks wear distinct bars"
    );

    // Clicking the opened message folds it back to its summary line.
    let (x, y) = peer_cell(&h.app, 0);
    click_at(&mut h.app, x, y);
    let screen = h.render();
    assert!(
        screen.contains("received message from reviewer@workstation: the peer's line"),
        "{screen}"
    );
    assert!(
        !screen.contains("SECOND-RECEIVED-LINE") && !screen.contains("← peer message from"),
        "the received message folds back:\n{screen}"
    );
    assert!(
        screen.contains("SECOND-SENT-LINE"),
        "the sent message stays open:\n{screen}"
    );
}

/// A peer message opened by a click stays open across redraws and across new
/// entries landing below it — the expansion is keyed by the entry's stable id,
/// not by a row or a frame.
#[tokio::test]
async fn an_opened_peer_message_stays_open_across_redraws_and_new_entries() {
    let mut h = Harness::new(vec![]).await;
    h.app.clear_transcript();
    let (received, _) = peer_message_entries();
    h.app.push_entry(received);
    let screen = h.render();
    assert!(!screen.contains("SECOND-RECEIVED-LINE"), "{screen}");

    let (x, y) = peer_cell(&h.app, 0);
    click_at(&mut h.app, x, y);
    for _ in 0..2 {
        let screen = h.render();
        assert!(
            screen.contains("SECOND-RECEIVED-LINE")
                && screen.contains("← peer message from reviewer@workstation"),
            "the message stays open on redraw:\n{screen}"
        );
    }

    h.app
        .push_entry(Entry::now(EntryKind::System("a new notice".into())));
    let screen = h.render();
    assert!(screen.contains("a new notice"), "{screen}");
    assert!(
        screen.contains("SECOND-RECEIVED-LINE"),
        "the message stays open as new entries land:\n{screen}"
    );
}

/// A long message's summary line is cut to the block's width with an ellipsis
/// rather than wrapping onto a second row.
#[tokio::test]
async fn a_long_peer_summary_line_is_cut_to_the_width() {
    let mut h = Harness::new(vec![]).await;
    h.app.clear_transcript();
    let sender = hrdr_agent::PeerIdentity {
        session_id: "peer-session".into(),
        session_name: "reviewer".into(),
        cwd: "/repo".into(),
        agent: "reviewer".into(),
        machine: None,
        fingerprint: None,
        harness: None,
    };
    h.app.push_entry(Entry::now(EntryKind::PeerReceived {
        sender,
        text: "the quick brown fox jumps over the lazy dog and keeps on running".into(),
    }));
    let screen = h.render_w(40);
    assert!(
        screen.contains("received message from reviewer: "),
        "{screen}"
    );
    assert!(
        screen.contains('…') && !screen.contains("quick"),
        "the summary is cut with an ellipsis:\n{screen}"
    );
    assert_eq!(
        screen.matches("received message from").count(),
        1,
        "the summary stays one row wide:\n{screen}"
    );
}

/// The peer summaries survive the ASCII and 16-colour fallback: the direction
/// arrows of the opened headers become their one-cell ASCII substitutes, the
/// summary lines, headers and clean bodies stay, and every painted cell is a
/// base-16 colour.
#[tokio::test]
async fn peer_message_blocks_survive_the_ascii_ansi16_fallback() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| {
            ui.glyph_mode = Some("ascii".to_string());
            ui.color = Some("16".to_string());
        },
    )
    .await;
    h.app.clear_transcript();
    let (received, sent) = peer_message_entries();
    h.app.push_entry(received);
    h.app.push_entry(sent);

    let screen = h.render();
    assert!(
        screen.contains("received message from reviewer@workstation: the peer's line"),
        "{screen}"
    );
    assert!(
        screen.contains("sent message to main: the reply to the peer"),
        "{screen}"
    );
    assert!(
        !screen.contains('←') && !screen.contains('→'),
        "no arrow glyph while folded:\n{screen}"
    );

    let (x, y) = peer_cell(&h.app, 0);
    click_at(&mut h.app, x, y);
    let (x, y) = peer_cell(&h.app, 1);
    click_at(&mut h.app, x, y);
    let buf = h.frame();
    let screen = buffer_to_string(&buf);
    assert!(
        screen.contains("< peer message from reviewer@workstation"),
        "{screen}"
    );
    assert!(
        screen.contains("> peer message from task#8 to main"),
        "{screen}"
    );
    assert!(screen.contains("SECOND-RECEIVED-LINE"), "{screen}");
    assert!(screen.contains("SECOND-SENT-LINE"), "{screen}");
    assert!(
        !screen.contains('←') && !screen.contains('→'),
        "the arrows map to ASCII:\n{screen}"
    );
    for framing in [
        "[Verified",
        "[peer DM",
        "source: peer agent",
        "source: sub-agent",
        "<verified-agent-message",
    ] {
        assert!(!screen.contains(framing), "{framing} surfaced:\n{screen}");
    }
    for cell in &buf.content {
        assert!(
            !matches!(cell.fg, Color::Rgb(..) | Color::Indexed(..))
                && !matches!(cell.bg, Color::Rgb(..) | Color::Indexed(..)),
            "every painted colour is base 16: {cell:?}"
        );
    }
}

/// A received peer message with attachments folds to its summary line; opened,
/// it renders its clean body and the `[Attachments]` list with no provenance
/// header, wrapper framing or source label.
#[tokio::test]
async fn a_received_peer_message_with_attachments_renders_cleanly() {
    let mut h = Harness::new(vec![]).await;
    h.app.clear_transcript();
    let sender = hrdr_agent::PeerIdentity {
        session_id: "peer-session".into(),
        session_name: "reviewer".into(),
        cwd: "/repo".into(),
        agent: "reviewer".into(),
        machine: Some("workstation".into()),
        fingerprint: None,
        harness: None,
    };
    let framed = hrdr_agent::PeerMessage {
        sender: sender.clone(),
        body: "see the screenshot".into(),
        content_type: hrdr_agent::messaging::DEFAULT_CONTENT_TYPE.into(),
        attachments: vec![hrdr_agent::PeerAttachment {
            filename: "shot.png".into(),
            media_type: "image/png".into(),
            byte_len: 3,
            sha256: "abc123".into(),
            path: std::path::PathBuf::from("/tmp/shot.png"),
        }],
    }
    .framed();
    h.app.push_entry(Entry::now(EntryKind::PeerReceived {
        sender,
        text: framed,
    }));

    let screen = h.render();
    assert!(
        screen.contains("received message from reviewer@workstation: see the screenshot"),
        "{screen}"
    );
    assert!(
        !screen.contains("[Attachments]"),
        "the attachment list waits behind the summary:\n{screen}"
    );

    let (x, y) = peer_cell(&h.app, 0);
    click_at(&mut h.app, x, y);
    let screen = h.render();
    assert!(
        screen.contains("← peer message from reviewer@workstation"),
        "{screen}"
    );
    assert!(screen.contains("see the screenshot"), "{screen}");
    assert!(screen.contains("[Attachments]"), "{screen}");
    assert!(screen.contains("filename=shot.png"), "{screen}");
    assert!(screen.contains("media_type=image/png"), "{screen}");
    for framing in [
        "[Verified",
        "source: peer agent",
        "<verified-agent-message",
        "[The block above",
    ] {
        assert!(!screen.contains(framing), "{framing} surfaced:\n{screen}");
    }
}

/// A resumed session restores stored peer entries folded to their summary
/// lines, and opening one brings back the same received and sent peer blocks
/// with their own surfaces and bars.
#[tokio::test]
async fn a_resumed_session_restores_and_renders_peer_blocks() {
    let mut h = Harness::new(vec![]).await;
    let (received, sent) = peer_message_entries();
    let state = hrdr_app::SessionState {
        name: "peer chat".into(),
        model: "local://test-model".parse().unwrap(),
        base_url: h.app.state().base_url.clone(),
        cwd: h.app.current_cwd(),
        messages: vec![hrdr_agent::Message::system("sys")],
        transcript: vec![received.clone(), sent.clone()],
        ..Default::default()
    };
    h.app
        .apply_session("peer-chat".into(), hrdr_app::Session::new(state));
    // The resume toast would otherwise cover the first peer block.
    h.app.toasts = hjkl_holler::HollerBus::new();
    assert_eq!(h.app.transcript()[0], received);
    assert_eq!(h.app.transcript()[1], sent);

    let theme = h.app.theme.clone();
    let screen = h.render();
    assert!(
        screen.contains("received message from reviewer@workstation: the peer's line"),
        "{screen}"
    );
    assert!(
        screen.contains("sent message to main: the reply to the peer"),
        "{screen}"
    );
    assert!(!screen.contains("SECOND-RECEIVED-LINE"), "{screen}");

    let (x, y) = peer_cell(&h.app, 0);
    click_at(&mut h.app, x, y);
    let (x, y) = peer_cell(&h.app, 1);
    click_at(&mut h.app, x, y);
    let buf = h.frame();
    let screen = buffer_to_string(&buf);
    assert!(
        screen.contains("← peer message from reviewer@workstation"),
        "{screen}"
    );
    assert!(
        screen.contains("→ peer message from task#8 to main"),
        "{screen}"
    );
    assert!(screen.contains("SECOND-RECEIVED-LINE"), "{screen}");
    assert!(screen.contains("SECOND-SENT-LINE"), "{screen}");
    for framing in ["[Verified", "source: peer agent", "<verified-agent-message"] {
        assert!(!screen.contains(framing), "{framing} surfaced:\n{screen}");
    }
    let rows = screen_rows(&buf);
    let cell = |x: u16, y: u16| buf.cell(Position::new(x, y)).expect("cell").clone();
    let received_y = row_of(&rows, "SECOND-RECEIVED-LINE", &screen);
    assert_eq!(cell(0, received_y).symbol(), ui::BORDER_BAR);
    assert_eq!(cell(0, received_y).fg, theme.peer_received_border);
    assert_eq!(cell(2, received_y).bg, theme.peer_received_bg);
    let sent_y = row_of(&rows, "SECOND-SENT-LINE", &screen);
    assert_eq!(cell(0, sent_y).symbol(), ui::BORDER_BAR);
    assert_eq!(cell(0, sent_y).fg, theme.peer_sent_border);
    assert_eq!(cell(2, sent_y).bg, theme.peer_sent_bg);
}
