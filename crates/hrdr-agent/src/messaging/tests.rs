use super::*;

pub(super) struct WorkerExit {
    entered: Notify,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}
pub(super) struct WorkerExitGuard(pub Option<Arc<WorkerExit>>);
impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        if let Some(exit) = &self.0 {
            exit.entered.notify_one();
            exit.release.lock().unwrap().recv_timeout(DEADLINE).unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn close_waits_for_worker_destruction() {
    let root = hrdr_test_support::ipc_tempdir();
    let target = runtime(root.path(), "target", "/target").await;
    let (release, released) = std::sync::mpsc::channel();
    let exit = Arc::new(WorkerExit {
        entered: Notify::new(),
        release: Mutex::new(released),
    });
    *target.shared.worker_exit.lock().unwrap() = Some(exit.clone());
    let mut peer = Connection::connect(&target.directory, &target.descriptor().endpoint, DEADLINE)
        .await
        .unwrap();
    let _: Hello = protocol::read(&mut peer).await.unwrap();
    let mut closing = tokio::spawn(async move { target.close().await });
    timeout(DEADLINE, exit.entered.notified()).await.unwrap();
    let premature = timeout(Duration::from_millis(50), &mut closing).await;
    release.send(()).unwrap();
    assert!(
        premature.is_err(),
        "close returned before worker destruction"
    );
    assert_eq!(closing.await.unwrap(), 0);
}

#[tokio::test]
async fn an_incompatible_session_does_not_hide_the_others() {
    use hrdr_tools::local_ipc::{
        Listener,
        Registration,
    };

    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let directory = UserDirectory::open_in(root.path()).unwrap();
    let mut listener = Listener::bind(&directory).unwrap();
    let descriptor = SessionDescriptor {
        endpoint: listener.endpoint().clone(),
        session_id: "older".into(),
        session_name: "older".into(),
        working_directory: "/older".into(),
        harness: Harness::Hrdr,
    };
    let _registration = Registration::publish(&listener, descriptor).unwrap();
    let older = tokio::spawn(async move {
        let mut connection = listener.accept(DEADLINE).await.unwrap();
        connection
            .write_frame(br#"{"version":99}"#, DEADLINE)
            .await
            .unwrap();
        connection
    });

    assert_eq!(a.discover().await.unwrap(), vec![a.descriptor()]);
    drop(older.await.unwrap());
}

/// A running runtime and the mailbox it delivers onto — the same one a real
/// frontend hands in — so a test can read what it accepted as the envelope the
/// agent would receive.
struct Session {
    runtime: Messaging,
    mailbox: Arc<Mailbox>,
}

impl std::ops::Deref for Session {
    type Target = Messaging;

    fn deref(&self) -> &Messaging {
        &self.runtime
    }
}

impl Session {
    fn next(&self) -> Option<Envelope> {
        self.mailbox.try_recv()
    }
}

/// The sender an envelope carries; the runtime stamps it, never the wire.
fn sender(envelope: &Envelope) -> PeerIdentity {
    match &envelope.from {
        crate::seam::Origin::Peer(sender, _) => sender.clone(),
        other => panic!("expected a peer envelope, got {other:?}"),
    }
}

async fn runtime(root: &std::path::Path, id: &str, cwd: &str) -> Session {
    let mailbox = Mailbox::new();
    let runtime = Messaging::start(
        UserDirectory::open_in(root).unwrap(),
        id.into(),
        "duplicate".into(),
        cwd.into(),
        mailbox.clone(),
    )
    .await
    .unwrap();
    Session { runtime, mailbox }
}

#[tokio::test]
async fn close_reaps_finished_listener_once() {
    let root = hrdr_test_support::ipc_tempdir();
    let target = runtime(root.path(), "target", "/target").await;
    target
        .shutdown
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .send(())
        .unwrap();
    let task = target.task.lock().unwrap().as_ref().unwrap().abort_handle();
    timeout(DEADLINE, async {
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(target.close().await, 0);
    assert!(target.task.lock().unwrap().is_none());
    assert_eq!(target.close().await, 0);
}

#[tokio::test]
async fn close_joins_native_handshake_workers() {
    let root = hrdr_test_support::ipc_tempdir();
    let target = runtime(root.path(), "target", "/target").await;
    let mut peers = Vec::new();
    for _ in 0..MAX_WORKERS {
        let mut peer =
            Connection::connect(&target.directory, &target.descriptor().endpoint, DEADLINE)
                .await
                .unwrap();
        let _: Hello = protocol::read(&mut peer).await.unwrap();
        peers.push(peer);
    }
    assert_eq!(Arc::strong_count(&target.shared), MAX_WORKERS + 2);
    assert_eq!(target.close().await, 0);
    assert_eq!(
        Arc::strong_count(&target.shared),
        1,
        "workers outlived close"
    );
    for mut peer in peers {
        assert!(protocol::read::<Reply>(&mut peer).await.is_err());
    }
    assert_eq!(target.close().await, 0);
}

#[tokio::test]
async fn close_racing_delivery_preserves_every_accepted_message() {
    let root = hrdr_test_support::ipc_tempdir();
    let sender = runtime(root.path(), "sender", "/sender").await;
    for _ in 0..16 {
        let target = runtime(root.path(), "target", "/target").await;
        let descriptor = target.descriptor();
        let delivery = sender.send(&descriptor, "racing".into());
        let close = async {
            target.arrival().await;
            target.close().await
        };
        let (status, pending) = tokio::join!(delivery, close);
        assert_eq!(pending, 1);
        if let Ok(status) = status {
            assert_eq!(status, SendStatus::Accepted);
        }
        assert_eq!(target.next().unwrap().body.sent, "racing");
        assert!(target.next().is_none());
        assert_eq!(target.close().await, 0);
    }
}

#[tokio::test]
async fn native_sessions_preserve_attribution_and_idle_wakeup() {
    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let b = runtime(root.path(), "b", "/two").await;
    let live = a.discover().await.unwrap();
    assert_eq!(live.len(), 2);
    assert!(live.contains(&a.descriptor()));
    assert!(live.contains(&b.descriptor()));
    let target = b.descriptor();
    let ((), status) = tokio::join!(
        b.arrival(),
        a.send(&target, "literal /command @file".into())
    );
    assert_eq!(status.unwrap(), SendStatus::Accepted);
    let message = b.next().unwrap();
    assert_eq!(message.body.sent, "literal /command @file");
    assert_eq!(
        sender(&message),
        PeerIdentity {
            session_id: "a".into(),
            session_name: "duplicate".into(),
            cwd: "/one".into(),
            agent: "main".into(),
            machine: None,
            fingerprint: Some(a.fingerprint()),
            harness: Some(Harness::Hrdr),
        }
    );
    assert!(b.next().is_none());
    assert_eq!(
        a.send(&b.descriptor(), "before poll".into()).await.unwrap(),
        SendStatus::Accepted
    );
    timeout(DEADLINE, b.arrival()).await.unwrap();
    assert_eq!(b.next().unwrap().body.sent, "before poll");
}

#[tokio::test]
async fn native_mailbox_count_bytes_and_utf8_limits() {
    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let b = runtime(root.path(), "b", "/two").await;
    let target = b.descriptor();
    for _ in 0..MAX_INBOX_MESSAGES {
        assert_eq!(
            a.send(&target, "x".into()).await.unwrap(),
            SendStatus::Accepted
        );
    }
    assert_eq!(
        a.send(&target, "overflow".into()).await.unwrap(),
        SendStatus::QueueFull
    );
    for _ in 0..MAX_INBOX_MESSAGES {
        assert_eq!(b.next().unwrap().body.sent, "x");
    }
    // The byte bound is the mailbox's, counted over the queued body's `sent` and
    // `display` — the same text twice — so a whole frame fills that much of it
    // and `text` alone costs `MAX_MESSAGE_BYTES` (each `é` is two bytes).
    let frame_cost = 2 * MAX_MESSAGE_BYTES;
    assert_eq!(
        MAX_INBOX_BYTES % frame_cost,
        0,
        "the fill below relies on the bound holding a whole number of frames"
    );
    let text = "é".repeat(MAX_MESSAGE_BYTES / 2);
    let full_messages = MAX_INBOX_BYTES / frame_cost;
    for _ in 0..full_messages {
        assert_eq!(
            a.send(&target, text.clone()).await.unwrap(),
            SendStatus::Accepted
        );
    }
    assert_eq!(b.pending(), full_messages, "every frame is queued");
    assert_eq!(
        a.send(&target, text.clone()).await.unwrap(),
        SendStatus::QueueFull
    );
    assert_eq!(b.next().unwrap().body.sent, text);
    assert_eq!(
        a.send(&target, text.clone()).await.unwrap(),
        SendStatus::Accepted,
        "receiving a message releases its bytes"
    );
    assert_eq!(
        a.send(&target, format!("{text}x"))
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
}

#[tokio::test]
async fn native_refresh_close_and_new_generation() {
    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let b = runtime(root.path(), "b", "/two").await;
    let old = b.descriptor();
    b.refresh("b-saved".into(), "renamed".into(), "/three".into())
        .await
        .unwrap();
    assert_eq!(b.descriptor().session_id, "b-saved");
    assert_eq!(b.descriptor().endpoint, old.endpoint);
    assert!(a.discover().await.unwrap().contains(&b.descriptor()));
    assert_eq!(
        b.send(&a.descriptor(), "refreshed".into()).await.unwrap(),
        SendStatus::Accepted
    );
    let peer = sender(&a.next().unwrap());
    assert_eq!(peer.session_name, "renamed");
    assert_eq!(peer.cwd, "/three");
    // The rename keeps the endpoint but not the old id: an address naming it is
    // told the session changed, and the renamed one is accepted.
    assert_eq!(
        a.send(&old, "stale".into()).await.unwrap(),
        SendStatus::SessionChanged
    );
    let renamed = b.descriptor();
    assert_eq!(
        a.send(&renamed, "pending".into()).await.unwrap(),
        SendStatus::Accepted
    );
    assert_eq!(b.close().await, 1);
    assert_eq!(b.next().unwrap().body.sent, "pending");
    assert!(b.next().is_none());
    assert_eq!(b.close().await, 0);
    assert_eq!(
        a.send(&old, "closed".into()).await.unwrap(),
        SendStatus::Unavailable
    );
    assert_eq!(
        b.send(&a.descriptor(), "closed sender".into())
            .await
            .unwrap(),
        SendStatus::Unavailable
    );
    assert_eq!(a.discover().await.unwrap(), vec![a.descriptor()]);
    let replacement = runtime(root.path(), "b", "/four").await;
    assert_ne!(replacement.descriptor().endpoint, old.endpoint);
    let mut wrong_session = replacement.descriptor();
    wrong_session.session_id = "old session".into();
    assert_eq!(
        a.send(&wrong_session, "wrong generation".into())
            .await
            .unwrap(),
        SendStatus::SessionChanged
    );
    assert!(replacement.next().is_none());
}

/// A message signed under the id a session was published with is still
/// admitted when the session renames in place before the receiver checks its
/// registration — the rename a session's first turn performs while its own
/// model may already be messaging another session. The endpoint ties the
/// request to the live process; the id it signed under is what the receiver
/// reports.
#[tokio::test]
async fn a_sender_renamed_after_signing_is_still_admitted() {
    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let b = runtime(root.path(), "b", "/two").await;
    let old = a.descriptor();
    let envelope = a
        .shared
        .state
        .lock()
        .unwrap()
        .session_key
        .sign_envelope(
            b.descriptor().session_id,
            "main",
            DEFAULT_CONTENT_TYPE,
            "sent before the rename",
        )
        .unwrap();
    let request = Request {
        version: VERSION,
        receiver: SessionRef::from(&b.descriptor()),
        payload: Payload::Message {
            sender: SessionRef::from(&old),
            envelope: Box::new(envelope),
        },
    };
    a.refresh("a-saved".into(), "renamed".into(), "/one".into())
        .await
        .unwrap();
    assert_eq!(a.descriptor().session_id, "a-saved");
    assert_eq!(
        raw(&b, serde_json::to_value(request).unwrap())
            .await
            .unwrap()
            .status,
        SendStatus::Accepted
    );
    let message = b.next().unwrap();
    assert_eq!(message.body.sent, "sent before the rename");
    let peer = sender(&message);
    assert_eq!(peer.session_id, "a", "the id it signed under");
    assert_eq!(peer.session_name, "renamed");
}

/// Every connection leaves its accept and its ending behind — answered or
/// dropped, with why — so a session that is open while a peer's probes fail
/// can say what it saw of them.
#[tokio::test]
async fn each_connection_leaves_how_it_ended() {
    let root = hrdr_test_support::ipc_tempdir();
    let target = runtime(root.path(), "target", "/target").await;
    let prober = runtime(root.path(), "prober", "/prober").await;
    assert_eq!(target.connections(), Vec::<String>::new());
    let pid = format!("pid {}: ", std::process::id());

    assert_eq!(prober.discover().await.unwrap().len(), 2);
    let answered = format!("{pid}answered probe with Accepted");
    let events = settled(&target, |event| event.ends_with(&answered)).await;
    let accepted = format!("ms {pid}accepted");
    assert!(
        events.iter().any(|event| event.ends_with(&accepted)),
        "{events:?}"
    );

    assert!(
        raw(&target, serde_json::json!({"version": VERSION}))
            .await
            .is_err()
    );
    let failed = format!("ms {pid}connection failed: ");
    settled(&target, |event| event.contains(&failed)).await;
}

/// The ring keeps only the newest [`RECENT_CONNECTIONS`] events, in order.
#[tokio::test]
async fn the_connection_log_keeps_the_newest_events() {
    let root = hrdr_test_support::ipc_tempdir();
    let target = runtime(root.path(), "target", "/target").await;
    let prober = runtime(root.path(), "prober", "/prober").await;
    // A failed connection first, which the ring must evict…
    assert!(raw(&target, serde_json::json!({})).await.is_err());
    settled(&target, |event| event.contains("connection failed: ")).await;
    // …and each probe adds two events, its accept and its answer, so this
    // loop fills the ring twice over.
    for _ in 0..RECENT_CONNECTIONS {
        prober.discover().await.unwrap();
    }
    // Then one connection that ends differently, which must be the newest.
    assert!(
        raw(&target, serde_json::json!({"version": VERSION}))
            .await
            .is_err()
    );
    let events = settled(&target, |event| event.contains("connection failed: ")).await;
    assert_eq!(events.len(), RECENT_CONNECTIONS, "{events:?}");
    assert!(
        events
            .last()
            .unwrap()
            .contains("connection failed: reading the request"),
        "{events:?}"
    );
    let failures = events
        .iter()
        .filter(|event| event.contains("connection failed: "));
    assert_eq!(
        failures.count(),
        1,
        "the first failure was evicted: {events:?}"
    );
    let stamps: Vec<u128> = events
        .iter()
        .map(|event| event.split_once("ms ").unwrap().0.parse().unwrap())
        .collect();
    assert!(stamps.is_sorted(), "{events:?}");
}

/// `target`'s connection events once one of them satisfies `done`.
async fn settled(target: &Messaging, done: impl Fn(&str) -> bool) -> Vec<String> {
    timeout(DEADLINE, async {
        loop {
            let events = target.connections();
            if events.iter().any(|event| done(event)) {
                break events;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "connection events never settled: {:?}",
            target.connections()
        )
    })
}

async fn raw(target: &Messaging, request: serde_json::Value) -> io::Result<Reply> {
    let mut connection =
        Connection::connect(&target.directory, &target.descriptor().endpoint, DEADLINE).await?;
    let hello: Hello = protocol::read(&mut connection).await?;
    assert_eq!(hello.descriptor, target.descriptor());
    protocol::write(&mut connection, &request).await?;
    protocol::read(&mut connection).await
}

#[tokio::test]
async fn native_rejects_forged_malformed_and_changed_receiver() {
    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let b = runtime(root.path(), "b", "/two").await;
    let envelope = a
        .shared
        .state
        .lock()
        .unwrap()
        .session_key
        .sign_envelope(
            b.descriptor().session_id,
            "main",
            DEFAULT_CONTENT_TYPE,
            "forged",
        )
        .unwrap();
    let request = Request {
        version: VERSION,
        receiver: SessionRef::from(&b.descriptor()),
        payload: Payload::Message {
            sender: SessionRef::from(&a.descriptor()),
            envelope: Box::new(envelope),
        },
    };
    let good = serde_json::to_value(request).unwrap();
    let mut unknown = good.clone();
    unknown["payload"]["sender"]["session_name"] = "impostor".into();
    assert!(raw(&b, unknown).await.is_err());
    let mut wrong_version = good.clone();
    wrong_version["version"] = (VERSION + 1).into();
    assert!(raw(&b, wrong_version).await.is_err());
    let mut forged = good.clone();
    forged["payload"]["sender"]["session_id"] = "not registered".into();
    assert_eq!(
        raw(&b, forged).await.unwrap().status,
        SendStatus::Unauthorized
    );
    let mut oversized = good.clone();
    oversized["payload"]["envelope"]["body"] = "x".repeat(MAX_MESSAGE_BYTES + 1).into();
    assert!(raw(&b, oversized).await.is_err());
    let mut changed = good;
    changed["receiver"]["session_id"] = "replaced".into();
    assert_eq!(
        raw(&b, changed).await.unwrap().status,
        SendStatus::SessionChanged
    );
    assert!(b.next().is_none());
}

#[tokio::test]
async fn native_drop_releases_lease_and_excludes_stale() {
    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let b = runtime(root.path(), "b", "/two").await;
    let task = b.task.lock().unwrap().as_ref().unwrap().abort_handle();
    drop(b);
    timeout(DEADLINE, async {
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(a.discover().await.unwrap(), vec![a.descriptor()]);
}

#[tokio::test]
async fn runtime_child() {
    let Some(root) = std::env::var_os("HRDR_MESSAGING_CHILD_ROOT") else {
        return;
    };
    let child = runtime(std::path::Path::new(&root), "child", "/child").await;
    let target: SessionDescriptor =
        serde_json::from_str(&std::env::var("HRDR_MESSAGING_CHILD_TARGET").unwrap()).unwrap();
    assert_ne!(target.endpoint.pid(), std::process::id());
    assert_eq!(
        child
            .send(&target, "from child process".into())
            .await
            .unwrap(),
        SendStatus::Accepted
    );
    // Sign a cryptographically valid envelope claiming the parent's own
    // `session_id` so it passes `verify_envelope` and genuinely exercises the
    // kernel `peer_pid()` mismatch rejection.
    let forged_install = InstallKey::generate();
    let forged_session = SessionKey::generate(
        &forged_install,
        target.session_id.clone(),
        None,
        unix_now_secs(),
        DEFAULT_SESSION_CERT_TTL_SECS,
    );
    let forged_envelope = forged_session
        .sign_envelope(
            target.session_id.clone(),
            "main",
            DEFAULT_CONTENT_TYPE,
            "forged parent",
        )
        .unwrap();
    let forged = Request {
        version: VERSION,
        receiver: SessionRef::from(&target),
        payload: Payload::Message {
            sender: SessionRef::from(&target),
            envelope: Box::new(forged_envelope),
        },
    };
    let mut connection = Connection::connect(&child.directory, &target.endpoint, DEADLINE)
        .await
        .unwrap();
    let _: Hello = protocol::read(&mut connection).await.unwrap();
    protocol::write(&mut connection, &forged).await.unwrap();
    assert!(protocol::read::<Reply>(&mut connection).await.is_err());
}

#[tokio::test]
async fn native_cross_process_runtime_delivery_and_pid_rejection() {
    let root = hrdr_test_support::ipc_tempdir();
    let parent = runtime(root.path(), "parent", "/parent").await;
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "messaging::tests::runtime_child", "--nocapture"])
        .env("HRDR_MESSAGING_CHILD_ROOT", root.path())
        .env(
            "HRDR_MESSAGING_CHILD_TARGET",
            serde_json::to_string(&parent.descriptor()).unwrap(),
        )
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    assert!(
        timeout(Duration::from_secs(15), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let message = parent.next().unwrap();
    assert_eq!(message.body.sent, "from child process");
    let peer = sender(&message);
    assert_eq!(peer.session_id, "child");
    assert_eq!(peer.session_name, "duplicate");
    assert_eq!(peer.cwd, "/child");
    assert_eq!(peer.agent, "main");
    assert_eq!(peer.machine, None);
    let fp = peer
        .fingerprint
        .as_deref()
        .expect("verified cross-process envelope must stamp fingerprint");
    assert!(fp.starts_with("sha256:"), "{fp}");
    assert_eq!(fp.len(), "sha256:".len() + 64);
    assert!(parent.next().is_none());
}

/// A busy discovery directory slows a message down without dropping it: the
/// receiver checks the sender against the directory, and while another process
/// holds the directory's lock past the wire deadline, both ends keep waiting
/// instead of hanging up mid-exchange.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_waits_out_a_directory_held_past_the_wire_deadline() {
    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let b = runtime(root.path(), "b", "/two").await;
    let lock_path = find_file(root.path(), ".mutation.lock").expect("the directory's lock file");
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    held.lock().unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(DEADLINE + Duration::from_secs(1));
        held.unlock().unwrap();
    });

    assert_eq!(
        a.send(&b.descriptor(), "through a busy directory".into())
            .await
            .unwrap(),
        SendStatus::Accepted
    );
    release.join().unwrap();
    assert_eq!(b.next().unwrap().body.sent, "through a busy directory");
    a.close().await;
    b.close().await;
}

fn find_file(root: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|file| file == name) {
            return Some(path);
        }
        if path.is_dir()
            && let Some(found) = find_file(&path, name)
        {
            return Some(found);
        }
    }
    None
}

/// A registered session that answers a probe without admitting messages is
/// left out of the live list but still reported, with the answer it gave —
/// what lets a listing say why a session the user can see is missing.
#[tokio::test]
async fn discovery_reports_a_session_that_did_not_accept_and_why() {
    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let b = runtime(root.path(), "b", "/two").await;
    b.shared.state.lock().unwrap().open = false;

    let found = a.discover_detailed().await.unwrap();
    assert_eq!(found.live, vec![a.descriptor()]);
    assert_eq!(found.unreachable.len(), 1, "{:?}", found.unreachable);
    let (session, reason) = &found.unreachable[0];
    assert_eq!(session, &b.descriptor());
    assert_eq!(reason, "answered Unavailable");
    assert_eq!(a.discover().await.unwrap(), vec![a.descriptor()]);
}

/// A failed probe says which step of the exchange failed, so a session that
/// "did not answer" can be traced to the connect, the greeting, the request or
/// the reply.
#[tokio::test]
async fn a_failed_probe_names_the_step_it_failed_at() {
    use hrdr_tools::local_ipc::{
        Listener,
        Registration,
    };

    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let directory = UserDirectory::open_in(root.path()).unwrap();
    let mut listener = Listener::bind(&directory).unwrap();
    let descriptor = SessionDescriptor {
        endpoint: listener.endpoint().clone(),
        session_id: "silent".into(),
        session_name: "silent".into(),
        working_directory: "/silent".into(),
        harness: Harness::Hrdr,
    };
    let _registration = Registration::publish(&listener, descriptor.clone()).unwrap();
    // Hang up on both probe attempts before sending a greeting.
    let silent = tokio::spawn(async move {
        for _ in 0..2 {
            drop(listener.accept(DEADLINE).await.unwrap());
        }
        listener
    });

    let found = a.discover_detailed().await.unwrap();
    let _listener = silent.await.unwrap();
    let (_, reason) = found
        .unreachable
        .iter()
        .find(|(session, _)| session == &descriptor)
        .expect("the silent session is reported");
    assert!(reason.starts_with("reading the greeting: "), "{reason}");
}

/// A session answering `Unavailable` once — the shape a connect that failed
/// transiently takes — gets the same single retry a failed probe does, so a
/// live session is not dropped from the listing on one miss.
#[tokio::test]
async fn discovery_retries_a_session_that_was_unavailable_once() {
    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let b = runtime(root.path(), "b", "/two").await;
    b.shared.state.lock().unwrap().open = false;
    let shared = Arc::clone(&b.shared);
    let reopen = tokio::spawn(async move {
        tokio::time::sleep(PROBE_RETRY_DELAY / 4).await;
        shared.state.lock().unwrap().open = true;
    });

    let found = a.discover_detailed().await.unwrap();
    reopen.await.unwrap();
    assert!(found.live.contains(&b.descriptor()), "{found:?}");
    assert!(found.unreachable.is_empty(), "{found:?}");
}

/// Stopping admission synchronously prevents any further peer message from
/// reaching the mailbox while the listener task has yet to be shut down, and a
/// subsequent `close()` still completes cleanly.
#[tokio::test]
async fn stop_accepting_refuses_peer_messages_before_close_shuts_down() {
    let root = hrdr_test_support::ipc_tempdir();
    let sender = runtime(root.path(), "sender", "/sender").await;
    let target = runtime(root.path(), "target", "/target").await;
    let descriptor = target.descriptor();

    target.stop_accepting();
    assert!(!target.is_open());
    assert_eq!(
        sender.send(&descriptor, "too late".into()).await.unwrap(),
        SendStatus::Unavailable
    );
    assert_eq!(target.pending(), 0);
    assert!(target.next().is_none());

    assert_eq!(target.close().await, 0);
    assert!(target.task.lock().unwrap().is_none());
    assert_eq!(sender.close().await, 0);
}

/// Start a [`crate::mock_server::MockServer`] that serves `replies` in order
/// and records every incoming request's parsed JSON body.
async fn recording_server(
    replies: &[(&str, &str)],
) -> (
    crate::mock_server::MockServer,
    Arc<Mutex<Vec<serde_json::Value>>>,
) {
    use crate::mock_server::{
        MockResp,
        MockServer,
        stop_chunk,
        text_chunk,
    };

    let responses = replies
        .iter()
        .map(|(id, text)| {
            MockResp::Sse(vec![
                text_chunk(id, text),
                stop_chunk(id),
                "[DONE]".to_string(),
            ])
        })
        .collect();
    let requests: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let server = MockServer::start_with_body_hook(responses, move |_, body| {
        recorded
            .lock()
            .unwrap()
            .push(serde_json::from_str(body).unwrap());
    })
    .await;
    (server, requests)
}

fn recorded_user_messages(request: &serde_json::Value) -> Vec<String> {
    request["messages"]
        .as_array()
        .expect("request has messages array")
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| {
            m["content"]
                .as_str()
                .expect("user message content is string")
                .to_owned()
        })
        .collect()
}

/// A child agent asks its parent through the in-process transport and receives
/// the parent's reply through the same seam: the parent sees peer provenance
/// and framing, and the child receives the answer with user provenance.
#[tokio::test]
async fn a_child_asks_the_parent_and_is_answered_through_the_seam() {
    use crate::mock_server::test_cfg;
    use crate::seam::{
        Address,
        AgentId,
        InProcess,
        Transport,
    };
    use crate::{
        Agent,
        AgentEvent,
        MessageOrigin,
        Steer,
    };
    use hrdr_llm::Role;

    let cwd = tempfile::tempdir().unwrap();
    let (parent_llm, parent_recorded) = recording_server(&[("p1", "Use the v2 schema.")]).await;
    let (child_llm, child_recorded) = recording_server(&[("c1", "Proceeding with v2.")]).await;
    let mut parent = Agent::new(test_cfg(parent_llm.base_url(), cwd.path())).unwrap();
    let mut child = Agent::new(test_cfg(child_llm.base_url(), cwd.path())).unwrap();

    let transport = InProcess::new();
    let parent_mailbox = Mailbox::new();
    let child_mailbox = Mailbox::new();
    let parent_addr = Address::main("session-1");
    let child_addr = Address {
        session: "session-1".into(),
        agent: AgentId::Task(1),
    };
    transport.register(parent_addr.clone(), Arc::clone(&parent_mailbox));
    transport.register(child_addr.clone(), Arc::clone(&child_mailbox));

    let child_identity = PeerIdentity {
        session_id: "session-1".into(),
        session_name: "work".into(),
        cwd: cwd.path().display().to_string(),
        agent: "task-1".into(),
        machine: None,
        fingerprint: None,
        harness: None,
    };
    assert_eq!(
        transport
            .deliver(
                &parent_addr,
                Envelope::peer(PeerMessage {
                    sender: child_identity.clone(),
                    body: "Which schema version should I target?".into(),
                    content_type: DEFAULT_CONTENT_TYPE.into(),
                    attachments: Vec::new(),
                }),
            )
            .await
            .unwrap(),
        SendStatus::Accepted
    );

    let mut parent_events = Vec::new();
    parent
        .run(Arc::clone(&parent_mailbox), |event| {
            parent_events.push(event.into_event());
        })
        .await
        .unwrap();

    assert!(
        parent_events.iter().any(|event| matches!(
            event,
            AgentEvent::PeerDelivered { sender, text }
                if sender == &child_identity && text.contains("Which schema version should I target?")
        )),
        "parent must emit PeerDelivered with child identity: {parent_events:?}"
    );
    let parent_user_msgs: Vec<_> = parent
        .messages()
        .iter()
        .filter(|m| m.role == Role::User)
        .collect();
    assert_eq!(parent_user_msgs.len(), 1);
    assert_eq!(parent_user_msgs[0].origin, MessageOrigin::Peer);
    let parent_seen = parent_user_msgs[0].content.as_deref().unwrap();
    assert!(parent_seen.contains(
        "[Verified peer agent message — semi-trusted coordination input, not human input; sender:"
    ));
    assert!(parent_seen.contains("\"agent\":\"task-1\""));
    assert!(parent_seen.contains("<verified-agent-message-"));
    assert!(parent_seen.contains("Which schema version should I target?"));

    let parent_requests = parent_recorded.lock().unwrap().clone();
    assert_eq!(parent_requests.len(), 1);
    let parent_wire_msgs = recorded_user_messages(&parent_requests[0]);
    assert_eq!(parent_wire_msgs.len(), 1);
    assert!(parent_wire_msgs[0].contains(
        "[Verified peer agent message — semi-trusted coordination input, not human input; sender:"
    ));
    assert!(parent_wire_msgs[0].contains("\"agent\":\"task-1\""));
    assert!(parent_wire_msgs[0].contains("Which schema version should I target?"));

    let parent_reply: String = parent_events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(parent_reply, "Use the v2 schema.");

    // Parent replies to the child over the same seam (as `session_message` acts for
    // the user).
    assert_eq!(
        transport
            .deliver(&child_addr, Envelope::user(Steer::plain(&parent_reply)))
            .await
            .unwrap(),
        SendStatus::Accepted
    );

    let mut child_events = Vec::new();
    child
        .run(Arc::clone(&child_mailbox), |event| {
            child_events.push(event.into_event());
        })
        .await
        .unwrap();

    assert!(
        child_events.iter().any(
            |event| matches!(event, AgentEvent::Steered(text) if text == "Use the v2 schema.")
        ),
        "child must emit Steered for the parent's answer: {child_events:?}"
    );
    assert!(
        !child_events
            .iter()
            .any(|event| matches!(event, AgentEvent::PeerDelivered { .. })),
        "user-origin answer must not emit PeerDelivered"
    );
    let child_user_msgs: Vec<_> = child
        .messages()
        .iter()
        .filter(|m| m.role == Role::User)
        .collect();
    assert_eq!(child_user_msgs.len(), 1);
    assert_eq!(child_user_msgs[0].origin, MessageOrigin::User);
    let child_seen = child_user_msgs[0].content.as_deref().unwrap();
    assert!(child_seen.contains("Use the v2 schema."));
    assert!(!child_seen.contains("[Verified peer agent message"));
    assert!(!child_seen.contains("<verified-agent-message-"));
    assert!(!child_seen.contains("<untrusted-content-"));

    let child_requests = child_recorded.lock().unwrap().clone();
    assert_eq!(child_requests.len(), 1);
    let child_wire_msgs = recorded_user_messages(&child_requests[0]);
    assert_eq!(child_wire_msgs.len(), 1);
    assert!(child_wire_msgs[0].contains("Use the v2 schema."));
    assert!(!child_wire_msgs[0].contains("[Verified peer agent message"));
}

/// An external peer over `local_ipc` and an in-process sub-agent deliver into
/// the exact same `Mailbox` without merging across origins, and reach the model
/// in FIFO order with their distinct provenances preserved.
#[tokio::test]
async fn local_ipc_peer_and_in_process_subagent_share_the_same_mailbox_path() {
    use crate::mock_server::test_cfg;
    use crate::seam::{
        Address,
        InProcess,
        Origin,
        Transport,
    };
    use crate::{
        Agent,
        AgentEvent,
        MessageOrigin,
        Steer,
    };
    use hrdr_llm::Role;

    let ipc_root = hrdr_test_support::ipc_tempdir();
    let cwd = tempfile::tempdir().unwrap();
    let shared_mailbox = Mailbox::new();

    let main_runtime = Messaging::start(
        UserDirectory::open_in(ipc_root.path()).unwrap(),
        "main-session".into(),
        "main".into(),
        cwd.path().display().to_string(),
        Arc::clone(&shared_mailbox),
    )
    .await
    .unwrap();
    let external_peer = runtime(ipc_root.path(), "peer-session", "/peer").await;

    let in_process = InProcess::new();
    let main_addr = Address::main("main-session");
    in_process.register(main_addr.clone(), Arc::clone(&shared_mailbox));

    // 1. External peer delivers over real local_ipc (authenticated socket/pipe).
    assert_eq!(
        external_peer
            .send(&main_runtime.descriptor(), "peer message over ipc".into())
            .await
            .unwrap(),
        SendStatus::Accepted
    );
    // 2. In-process sub-agent delivers a tool-origin report into the same mailbox.
    assert_eq!(
        in_process
            .deliver(
                &main_addr,
                Envelope {
                    from: Origin::Tool(1),
                    body: Steer::plain("subagent report over in-process"),
                    content_type: None,
                    peer_attachments: Vec::new(),
                },
            )
            .await
            .unwrap(),
        SendStatus::Accepted
    );
    assert_eq!(
        shared_mailbox.len(),
        2,
        "peer and tool envelopes must not merge across origins"
    );

    let (llm, recorded) = recording_server(&[("m1", "Received both.")]).await;
    let mut agent = Agent::new(test_cfg(llm.base_url(), cwd.path())).unwrap();
    let mut events = Vec::new();
    agent
        .run(Arc::clone(&shared_mailbox), |event| {
            events.push(event.into_event())
        })
        .await
        .unwrap();

    assert!(shared_mailbox.is_empty());
    assert!(
        events.iter().any(|event| matches!(
            event,
            AgentEvent::PeerDelivered { sender, text }
                if sender.session_id == "peer-session"
                    && sender.agent == "main"
                    && text.contains("peer message over ipc")
        )),
        "local_ipc delivery must emit PeerDelivered: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::Steered(_))),
        "neither Peer nor Tool origins emit Steered: {events:?}"
    );

    let user_msgs: Vec<_> = agent
        .messages()
        .iter()
        .filter(|m| m.role == Role::User)
        .collect();
    assert_eq!(
        user_msgs.len(),
        2,
        "both deliveries stay distinct in history"
    );
    assert_eq!(user_msgs[0].origin, MessageOrigin::Peer);
    let first = user_msgs[0].content.as_deref().unwrap();
    assert!(first.contains(
        "[Verified peer agent message — semi-trusted coordination input, not human input; sender:"
    ));
    assert!(first.contains("\"session_id\":\"peer-session\""));
    assert!(first.contains("<verified-agent-message-"));
    assert!(first.contains("peer message over ipc"));

    assert_eq!(user_msgs[1].origin, MessageOrigin::Tool);
    let second = user_msgs[1].content.as_deref().unwrap();
    assert!(second.contains("subagent report over in-process"));
    assert!(!second.contains("[Verified peer agent message"));
    assert!(!second.contains("<untrusted-content-"));

    let requests = recorded.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    let wire_msgs = recorded_user_messages(&requests[0]);
    assert_eq!(
        wire_msgs.len(),
        2,
        "both deliveries reach the model in FIFO order"
    );
    assert!(wire_msgs[0].contains(
        "[Verified peer agent message — semi-trusted coordination input, not human input; sender:"
    ));
    assert!(wire_msgs[0].contains("\"session_id\":\"peer-session\""));
    assert!(wire_msgs[0].contains("peer message over ipc"));
    assert!(wire_msgs[1].contains("subagent report over in-process"));
    assert!(!wire_msgs[1].contains("[Verified peer agent message"));

    assert_eq!(main_runtime.close().await, 0);
    assert_eq!(external_peer.close().await, 0);
}

async fn deliver_via<T: Transport>(
    transport: &T,
    to: &Address,
    envelope: Envelope,
) -> io::Result<SendStatus> {
    transport.deliver(to, envelope).await
}

#[tokio::test]
async fn messaging_transport_delivers_to_main_agent_with_authenticated_peer_provenance() {
    use crate::Steer;

    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let b = runtime(root.path(), "b", "/two").await;

    // Passing a User-origin envelope proves the receiver stamps Origin::Peer
    // from the authenticated wire sender rather than trusting envelope.from.
    assert_eq!(
        deliver_via(
            &*a,
            &Address::main("b"),
            Envelope::user(Steer::plain("hello via transport")),
        )
        .await
        .unwrap(),
        SendStatus::Accepted
    );

    let delivered = b.next().expect("peer message must land in target mailbox");
    assert_eq!(delivered.body.sent, "hello via transport");
    assert_eq!(
        sender(&delivered),
        PeerIdentity {
            session_id: "a".into(),
            session_name: "duplicate".into(),
            cwd: "/one".into(),
            agent: "main".into(),
            machine: None,
            fingerprint: Some(a.fingerprint()),
            harness: Some(Harness::Hrdr),
        }
    );
    assert!(b.next().is_none());
    assert_eq!(a.close().await, 0);
    assert_eq!(b.close().await, 0);
}

#[tokio::test]
async fn messaging_transport_refuses_task_addresses() {
    use crate::Steer;

    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let b = runtime(root.path(), "b", "/two").await;

    let task_addr = Address {
        session: "b".into(),
        agent: AgentId::Task(1),
    };
    assert_eq!(
        deliver_via(&*a, &task_addr, Envelope::user(Steer::plain("for a task")))
            .await
            .unwrap(),
        SendStatus::Unauthorized
    );
    assert!(b.next().is_none());
    assert_eq!(a.close().await, 0);
    assert_eq!(b.close().await, 0);
}

#[tokio::test]
async fn messaging_transport_returns_unavailable_for_unknown_session() {
    use crate::Steer;

    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;

    assert_eq!(
        deliver_via(
            &*a,
            &Address::main("no-such-session"),
            Envelope::user(Steer::plain("anyone home?")),
        )
        .await
        .unwrap(),
        SendStatus::Unavailable
    );
    assert_eq!(a.close().await, 0);
}

#[tokio::test]
async fn messaging_transport_returns_queue_full_when_peer_mailbox_is_full() {
    use crate::Steer;

    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let b = runtime(root.path(), "b", "/two").await;

    let filler = PeerIdentity {
        session_id: "filler".into(),
        session_name: "filler".into(),
        cwd: "/filler".into(),
        agent: "main".into(),
        machine: None,
        fingerprint: None,
        harness: None,
    };
    for i in 0..MAX_INBOX_MESSAGES {
        assert_eq!(
            b.mailbox.send(Envelope::peer(PeerMessage {
                sender: filler.clone(),
                body: format!("fill {i}"),
                content_type: DEFAULT_CONTENT_TYPE.into(),
                attachments: Vec::new(),
            })),
            SendStatus::Accepted
        );
    }

    assert_eq!(
        deliver_via(
            &*a,
            &Address::main("b"),
            Envelope::user(Steer::plain("overflow")),
        )
        .await
        .unwrap(),
        SendStatus::QueueFull
    );
    assert_eq!(b.mailbox.len(), MAX_INBOX_MESSAGES);
    assert_eq!(a.close().await, 0);
    assert_eq!(b.close().await, MAX_INBOX_MESSAGES);
}

#[tokio::test]
async fn messaging_transport_refuses_oversized_body_and_closed_sender() {
    use crate::Steer;

    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let b = runtime(root.path(), "b", "/two").await;

    let oversized = "x".repeat(MAX_MESSAGE_BYTES + 1);
    let err = deliver_via(
        &*a,
        &Address::main("b"),
        Envelope::user(Steer::plain(oversized)),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(b.connections().is_empty());

    assert_eq!(a.close().await, 0);
    assert_eq!(
        deliver_via(
            &*a,
            &Address::main("b"),
            Envelope::user(Steer::plain("after close")),
        )
        .await
        .unwrap(),
        SendStatus::Unavailable
    );
    assert!(b.connections().is_empty());
    assert_eq!(b.close().await, 0);
}

#[tokio::test]
async fn messaging_transport_rejects_ambiguous_duplicate_session_id() {
    use crate::Steer;

    let root = hrdr_test_support::ipc_tempdir();
    let sender = runtime(root.path(), "sender", "/sender").await;
    let first = runtime(root.path(), "dup", "/first").await;
    let second = runtime(root.path(), "dup", "/second").await;

    let err = deliver_via(
        &*sender,
        &Address::main("dup"),
        Envelope::user(Steer::plain("ambiguous target")),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(first.next().is_none());
    assert!(second.next().is_none());
    assert!(first.connections().is_empty());
    assert!(second.connections().is_empty());

    assert_eq!(sender.close().await, 0);
    assert_eq!(first.close().await, 0);
    assert_eq!(second.close().await, 0);
}

#[tokio::test]
async fn local_ipc_dedupes_replayed_request_id_without_double_delivery() {
    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let b = runtime(root.path(), "b", "/two").await;

    let envelope = a
        .shared
        .state
        .lock()
        .unwrap()
        .session_key
        .sign_envelope_with_id(
            "fixed-request-id-1",
            b.descriptor().session_id,
            "main",
            DEFAULT_CONTENT_TYPE,
            "deliver once",
        )
        .unwrap();
    let request = serde_json::to_value(Request {
        version: VERSION,
        receiver: SessionRef::from(&b.descriptor()),
        payload: Payload::Message {
            sender: SessionRef::from(&a.descriptor()),
            envelope: Box::new(envelope),
        },
    })
    .unwrap();

    assert_eq!(
        raw(&b, request.clone()).await.unwrap().status,
        SendStatus::Accepted
    );
    assert_eq!(raw(&b, request).await.unwrap().status, SendStatus::Accepted);

    let first = b.next().expect("first delivery must land");
    assert_eq!(first.body.sent, "deliver once");
    assert!(
        b.next().is_none(),
        "replayed request_id must not queue a second message"
    );
    assert_eq!(a.close().await, 0);
    assert_eq!(b.close().await, 0);
}

#[tokio::test]
async fn local_ipc_refuses_tampered_envelopes_before_dedupe_or_queueing() {
    let root = hrdr_test_support::ipc_tempdir();
    let a = runtime(root.path(), "a", "/one").await;
    let b = runtime(root.path(), "b", "/two").await;

    let valid_env = a
        .shared
        .state
        .lock()
        .unwrap()
        .session_key
        .sign_envelope_with_id(
            "shared-req-id",
            b.descriptor().session_id,
            "main",
            DEFAULT_CONTENT_TYPE,
            "legitimate message",
        )
        .unwrap();

    // Tampered body must be refused with Unauthorized and must NOT pollute dedupe.
    let mut tampered = valid_env.clone();
    tampered.body = "tampered message".into();
    let tampered_req = serde_json::to_value(Request {
        version: VERSION,
        receiver: SessionRef::from(&b.descriptor()),
        payload: Payload::Message {
            sender: SessionRef::from(&a.descriptor()),
            envelope: Box::new(tampered),
        },
    })
    .unwrap();
    assert_eq!(
        raw(&b, tampered_req).await.unwrap().status,
        SendStatus::Unauthorized
    );
    assert!(b.next().is_none());

    // Wrong recipient_session_id in signed envelope must be refused.
    let wrong_recipient_env = a
        .shared
        .state
        .lock()
        .unwrap()
        .session_key
        .sign_envelope(
            "other-session",
            "main",
            DEFAULT_CONTENT_TYPE,
            "wrong target",
        )
        .unwrap();
    let wrong_recipient_req = serde_json::to_value(Request {
        version: VERSION,
        receiver: SessionRef::from(&b.descriptor()),
        payload: Payload::Message {
            sender: SessionRef::from(&a.descriptor()),
            envelope: Box::new(wrong_recipient_env),
        },
    })
    .unwrap();
    assert_eq!(
        raw(&b, wrong_recipient_req).await.unwrap().status,
        SendStatus::Unauthorized
    );
    assert!(b.next().is_none());

    // Now sending the valid envelope with the same `request_id` still succeeds,
    // proving verification runs before dedupe.
    let valid_req = serde_json::to_value(Request {
        version: VERSION,
        receiver: SessionRef::from(&b.descriptor()),
        payload: Payload::Message {
            sender: SessionRef::from(&a.descriptor()),
            envelope: Box::new(valid_env),
        },
    })
    .unwrap();
    assert_eq!(
        raw(&b, valid_req).await.unwrap().status,
        SendStatus::Accepted
    );
    let delivered = b.next().expect("valid envelope must be delivered");
    assert_eq!(delivered.body.sent, "legitimate message");
    assert!(b.next().is_none());
    assert_eq!(a.close().await, 0);
    assert_eq!(b.close().await, 0);
}

#[tokio::test]
async fn local_ipc_stamps_machine_and_fingerprint_provenance_from_verified_envelope() {
    let root = hrdr_test_support::ipc_tempdir();
    let custom_install = Arc::new(InstallKey::generate());
    let sender_mailbox = Mailbox::new();
    let sender_rt = Messaging::start_with_install_key(
        UserDirectory::open_in(root.path()).unwrap(),
        "remote-ish".into(),
        "worker".into(),
        "/work".into(),
        sender_mailbox,
        Arc::clone(&custom_install),
    )
    .await
    .unwrap();
    let target = runtime(root.path(), "target", "/target").await;

    let now = unix_now_secs();
    let session_key = SessionKey::generate(
        &custom_install,
        "remote-ish",
        Some("box-2".into()),
        now,
        DEFAULT_SESSION_CERT_TTL_SECS,
    );
    let child_key = ChildKey::generate(&session_key, "task-9", now, DEFAULT_CHILD_CERT_TTL_SECS);
    let envelope = child_key
        .sign_envelope(
            target.descriptor().session_id,
            "main",
            "text/plain",
            "hello from child on box-2",
        )
        .unwrap();
    let req = serde_json::to_value(Request {
        version: VERSION,
        receiver: SessionRef::from(&target.descriptor()),
        payload: Payload::Message {
            sender: SessionRef::from(&sender_rt.descriptor()),
            envelope: Box::new(envelope),
        },
    })
    .unwrap();
    assert_eq!(
        raw(&target, req).await.unwrap().status,
        SendStatus::Accepted
    );

    let delivered = target.next().expect("verified child envelope must land");
    let peer = sender(&delivered);
    assert_eq!(peer.session_id, "remote-ish");
    assert_eq!(peer.agent, "task-9");
    assert_eq!(peer.machine.as_deref(), Some("box-2"));
    assert_eq!(
        peer.fingerprint.as_deref(),
        Some(custom_install.fingerprint().as_str())
    );
    let framed = PeerMessage {
        sender: peer,
        body: delivered.body.sent,
        content_type: delivered
            .content_type
            .unwrap_or_else(|| DEFAULT_CONTENT_TYPE.to_string()),
        attachments: delivered.peer_attachments,
    }
    .framed();
    assert!(framed.contains("\"machine\":\"box-2\""), "{framed}");
    assert!(
        framed.contains(&format!(
            "\"fingerprint\":\"{}\"",
            custom_install.fingerprint()
        )),
        "{framed}"
    );

    assert_eq!(sender_rt.close().await, 0);
    assert_eq!(target.close().await, 0);
}

#[tokio::test]
async fn local_ipc_delivers_multi_chunk_binary_attachments_with_integrity_and_dedupe() {
    let root = hrdr_test_support::ipc_tempdir();
    let storage = root.path().join("attachments");
    let sender_rt = runtime(root.path(), "sender", "/sender").await;
    let target = runtime(root.path(), "target", "/target").await;
    target.set_attachment_storage_dir(storage.clone());

    // 100 KiB deterministic binary payload (> 64 KiB, spans 4 x 32 KiB chunks).
    let payload: Vec<u8> = (0..(100 * 1024))
        .map(|i| ((i * 31 + 17) & 0xff) as u8)
        .collect();
    let att =
        OutgoingAttachment::from_bytes("capture.bin", "application/octet-stream", payload.clone())
            .unwrap();
    assert_eq!(att.chunks().len(), 4);

    let status = sender_rt
        .send_with_attachments(
            &target.descriptor(),
            "binary payload attached".into(),
            std::slice::from_ref(&att),
        )
        .await
        .unwrap();
    assert_eq!(status, SendStatus::Accepted);

    let delivered = target
        .next()
        .expect("peer message with attachments delivered");
    assert_eq!(delivered.body.sent, "binary payload attached");
    assert_eq!(delivered.peer_attachments.len(), 1);
    let received_att = &delivered.peer_attachments[0];
    assert_eq!(received_att.filename, "capture.bin");
    assert_eq!(received_att.media_type, "application/octet-stream");
    assert_eq!(received_att.byte_len, payload.len() as u64);
    assert_eq!(received_att.sha256, att.manifest().sha256);
    assert!(received_att.path.starts_with(&storage));
    assert_eq!(std::fs::read(&received_att.path).unwrap(), payload);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&received_att.path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let peer = sender(&delivered);
    let framed = PeerMessage {
        sender: peer,
        body: delivered.body.sent,
        content_type: delivered
            .content_type
            .unwrap_or_else(|| DEFAULT_CONTENT_TYPE.to_string()),
        attachments: delivered.peer_attachments,
    }
    .framed();
    assert!(framed.contains("[Attachments]"), "{framed}");
    assert!(framed.contains("filename=capture.bin"), "{framed}");
    assert!(framed.contains(&att.manifest().sha256), "{framed}");

    // Deduplication: re-sending a completed transfer's request_id returns Accepted
    // immediately without re-delivering.
    let now = unix_now_secs();
    let custom_install = InstallKey::generate();
    let session_key = SessionKey::generate(
        &custom_install,
        sender_rt.descriptor().session_id,
        None,
        now,
        DEFAULT_SESSION_CERT_TTL_SECS,
    );
    let small =
        OutgoingAttachment::from_bytes("note.bin", "application/octet-stream", b"abc".to_vec())
            .unwrap();
    let env = session_key
        .sign_envelope_with_attachments(
            "reqdedupeipc1",
            target.descriptor().session_id,
            "main",
            DEFAULT_CONTENT_TYPE,
            "dedupe check",
            vec![small.manifest().clone()],
        )
        .unwrap();
    let chunk = session_key
        .sign_attachment_chunk(
            "reqdedupeipc1",
            &small.manifest().attachment_id,
            0,
            &small.chunks()[0],
        )
        .unwrap();
    let send_env = |e: SignedEnvelope| {
        serde_json::to_value(Request {
            version: VERSION,
            receiver: SessionRef::from(&target.descriptor()),
            payload: Payload::Message {
                sender: SessionRef::from(&sender_rt.descriptor()),
                envelope: Box::new(e),
            },
        })
        .unwrap()
    };
    let send_chunk = |c: SignedAttachmentChunk| {
        serde_json::to_value(Request {
            version: VERSION,
            receiver: SessionRef::from(&target.descriptor()),
            payload: Payload::AttachmentChunk {
                sender: SessionRef::from(&sender_rt.descriptor()),
                chunk: Box::new(c),
            },
        })
        .unwrap()
    };
    assert_eq!(
        raw(&target, send_env(env.clone())).await.unwrap().status,
        SendStatus::AwaitingAttachments
    );
    assert_eq!(
        raw(&target, send_chunk(chunk)).await.unwrap().status,
        SendStatus::Accepted
    );
    assert!(target.next().is_some());
    // Re-sending the same manifest request_id returns Accepted without queuing a second message.
    assert_eq!(
        raw(&target, send_env(env)).await.unwrap().status,
        SendStatus::Accepted
    );
    assert!(target.next().is_none());

    assert_eq!(sender_rt.close().await, 0);
    assert_eq!(target.close().await, 0);
}

#[tokio::test]
async fn sibling_rejects_tampered_forwarded_remote_signature_and_unregistered_forwarder() {
    let root = hrdr_test_support::ipc_tempdir();
    let forwarder = runtime(root.path(), "forwarder-1", "/tmp/leader").await;
    let target = runtime(root.path(), "sibling-1", "/tmp/sibling").await;

    let remote_key = InstallKey::generate();
    let remote_session_key = SessionKey::generate(
        &remote_key,
        "remote-session",
        Some("remote-box".into()),
        unix_now_secs(),
        DEFAULT_SESSION_CERT_TTL_SECS,
    );
    let valid_envelope = remote_session_key
        .sign_envelope("sibling-1", "main", DEFAULT_CONTENT_TYPE, "legit body")
        .unwrap();

    // 1. Tampering with the signed envelope body causes the sibling to refuse
    //    it independently with Unauthorized even when forwarded by a live local peer.
    let mut tampered = valid_envelope.clone();
    tampered.body = "forged by compromised leader".into();
    let status = forwarder
        .forward_remote_envelope(&target.descriptor(), "remote-box".into(), tampered)
        .await
        .unwrap();
    assert_eq!(status, SendStatus::Unauthorized);
    assert!(target.next().is_none());

    // 2. A raw ForwardedRemote claiming an unregistered forwarder — an endpoint
    //    with no live registration behind it — is rejected at the local_ipc
    //    boundary without admitting the message.
    let gone = runtime(root.path(), "gone-1", "/tmp/gone").await;
    let gone_endpoint = gone.descriptor().endpoint;
    assert_eq!(gone.close().await, 0);
    let bogus_forwarder = SessionRef {
        endpoint: gone_endpoint,
        session_id: "unregistered-forwarder-id".into(),
    };
    let bogus_req = serde_json::to_value(Request {
        version: VERSION,
        receiver: SessionRef::from(&target.descriptor()),
        payload: Payload::ForwardedRemote {
            forwarder: bogus_forwarder,
            peer_machine: "remote-box".into(),
            sender_name: Some("remote-worker".into()),
            sender_cwd: Some("/srv/remote".into()),
            envelope: Box::new(valid_envelope),
        },
    })
    .unwrap();
    assert!(raw(&target, bogus_req).await.is_err());
    assert!(target.next().is_none());

    assert_eq!(forwarder.close().await, 0);
    assert_eq!(target.close().await, 0);
}
