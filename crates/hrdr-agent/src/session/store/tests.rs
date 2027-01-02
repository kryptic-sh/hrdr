use super::*;
use crate::paths::{
    CWD_SLUG_HASH_HEX_CHARS,
    CWD_SLUG_MAX_BYTES,
    cwd_slug,
    cwd_slug_with,
};
use crate::session::{
    child_transcript_dir,
    journal_file,
    session_dir,
    session_file_path,
    session_transcript_path,
    sessions_dir,
    writer_start_lock_path,
};
use hrdr_test_support::with_test_env;

/// A store rooted at a temp directory lays every session file out under that
/// root, in the same per-cwd shape the default store uses.
#[test]
fn a_store_at_a_root_lays_out_every_session_file_under_that_root() {
    let tmp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(tmp.path());
    let cwd = "/home/me/proj";
    let dir = tmp.path().join(cwd_slug(cwd));

    assert_eq!(store.root(), tmp.path());
    assert_eq!(store.cwd_dir(cwd), dir);
    assert_eq!(
        store.session_json(cwd, "My Session"),
        dir.join("my-session.json")
    );
    assert_eq!(
        store.session_jsonl(cwd, "My Session"),
        dir.join("my-session.jsonl")
    );
    assert_eq!(
        store.journal(cwd, "My Session"),
        dir.join("my-session.rounds")
    );
    assert_eq!(
        store.subagent_dir(cwd, "My Session"),
        dir.join("subagents").join("my-session")
    );
    assert_eq!(store.writer_start_lock(cwd), dir.join(".writer-start.lock"));
    // Every one of them is under the root the store was given, not the local
    // sessions directory.
    for path in [
        store.cwd_dir(cwd),
        store.session_json(cwd, "My Session"),
        store.session_jsonl(cwd, "My Session"),
        store.journal(cwd, "My Session"),
        store.subagent_dir(cwd, "My Session"),
        store.writer_start_lock(cwd),
    ] {
        assert!(path.starts_with(tmp.path()), "{path:?} escaped the root");
    }
}

/// The default store is the sessions directory, and the still-free helpers are
/// its layout: one shape, spelled the same either way.
#[test]
fn default_store_paths_match_the_sessions_dir_layout() {
    // Both sides read `$XDG_DATA_HOME`, which other tests swap: derive them
    // under its lock so a swap cannot land between the two calls.
    with_test_env(|_| {
        let cwd = "/home/me/proj";
        let slug = cwd_slug(cwd);
        let root = sessions_dir();
        let dir = root.join(&slug);
        let store = SessionStore::at_default();

        assert_eq!(store.root(), root.as_path());
        assert_eq!(session_dir(cwd), dir);
        assert_eq!(
            session_file_path(cwd, "My Session"),
            dir.join("my-session.json")
        );
        assert_eq!(
            session_transcript_path(cwd, "My Session"),
            dir.join("my-session.jsonl")
        );
        assert_eq!(
            child_transcript_dir(cwd, "My Session"),
            dir.join("subagents").join("my-session")
        );
        assert_eq!(writer_start_lock_path(cwd), dir.join(".writer-start.lock"));
        assert_eq!(
            journal_file(&session_dir(cwd), "My Session"),
            dir.join("my-session.rounds")
        );
    });
}

/// A store slugs its cwds in the platform style it carries: a Windows node's
/// tree is laid out with the Windows slug on any host, and the plain store
/// keeps this host's style.
#[test]
fn a_store_slugs_cwds_for_the_platform_style_it_carries() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = r"C:\Users\Me\Proj";
    let windows_dir = tmp.path().join("c--users-me-proj");
    let unix_dir = tmp.path().join(r"C-\Users\Me\Proj");

    let windows = SessionStore::new(tmp.path()).with_windows_slugs(true);
    assert_eq!(windows.cwd_dir(cwd), windows_dir);
    // Both spellings of the Windows path land in one folder.
    assert_eq!(windows.cwd_dir(r"c:\users\me\proj"), windows_dir);
    assert_eq!(
        windows.session_json(cwd, "My Session"),
        windows_dir.join("my-session.json")
    );

    let unix = SessionStore::new(tmp.path()).with_windows_slugs(false);
    assert_eq!(unix.cwd_dir(cwd), unix_dir);
    assert_eq!(
        unix.subagent_dir(cwd, "My Session"),
        unix_dir.join("subagents").join("my-session")
    );

    // The plain store keeps this host's style.
    let local_slug = if cfg!(windows) {
        "c--users-me-proj"
    } else {
        r"C-\Users\Me\Proj"
    };
    let local = SessionStore::new(tmp.path());
    assert_eq!(local.cwd_dir(cwd), tmp.path().join(local_slug));
}

fn store_state(cwd: &str, name: &str) -> crate::SessionState {
    crate::SessionState {
        name: name.to_string(),
        model: "local://model".parse().unwrap(),
        base_url: "http://x/v1".to_string(),
        cwd: cwd.to_string(),
        messages: vec![crate::Message::user("hi")],
        ..Default::default()
    }
}

/// A node's Noise static-key fingerprint, as the hub's handshake derives one:
/// `sha256:` and 64 hex digits.
fn node_fingerprint(pair: &str) -> String {
    format!("sha256:{}", pair.repeat(32))
}

/// One attachment reference, as a message record carries it.
fn shot_ref() -> crate::AttachmentRef {
    crate::AttachmentRef {
        filename: "shot.png".into(),
        media_type: "image/png".into(),
        len: 3,
        sha256: "ab12".into(),
    }
}

/// Every file under `from`, copied to the same relative place under `to`.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// Write one session the way a live hrdr does, through `store`: the snapshot,
/// its transcript records (a user turn carrying an attachment, a reply and a
/// tool call) and a sub-agent run with a transcript named relative to the
/// session.
fn write_session_with_run(store: &SessionStore, cwd: &str, id: &str, name: &str) {
    use crate::transcript_log::{
        Record,
        TranscriptLog,
    };

    let mut state = store_state(cwd, name);
    state.subagent_runs = vec![crate::PersistedSubagentRun {
        transcript_dir: crate::session::relative::SessionRelativePath::parse(&format!(
            "subagents/{}",
            crate::session::naming::sanitize_name(id)
        ))
        .unwrap(),
        transcript_stem: "000-explore".into(),
        ..Default::default()
    }];
    crate::Session::new(state).save_in(store, id, true).unwrap();

    let mut log = TranscriptLog::append(&store.session_jsonl(cwd, id)).unwrap();
    log.write_stamped(
        &Record::Steered {
            text: "audit the config".into(),
            attachments: vec![shot_ref()],
        },
        crate::EventStamp {
            seq: 1,
            at_ms: 1_000,
        },
    );
    log.write_stamped(
        &Record::Text {
            chunk: "on it".into(),
        },
        crate::EventStamp {
            seq: 2,
            at_ms: 1_100,
        },
    );
    log.write_stamped(
        &Record::ToolStart {
            id: "c1".into(),
            name: "read".into(),
            args: r#"{"path":"config.toml"}"#.into(),
        },
        crate::EventStamp {
            seq: 3,
            at_ms: 1_200,
        },
    );
    log.write_stamped(
        &Record::ToolEnd {
            id: "c1".into(),
            name: "read".into(),
            result: "port = 8080".into(),
            ok: true,
        },
        crate::EventStamp {
            seq: 4,
            at_ms: 1_300,
        },
    );
    drop(log);

    let run_dir = store.subagent_dir(cwd, id);
    std::fs::create_dir_all(&run_dir).unwrap();
    let mut run_log = TranscriptLog::create(&run_dir, "000-explore").unwrap();
    run_log.write_framing(&Record::Start {
        model: "local://model".into(),
        label: "explorer".into(),
        prompt: "explore the tree".into(),
        ts: 0,
        attachments: Vec::new(),
    });
    run_log.write_stamped(
        &Record::Text {
            chunk: "the layout is fine".into(),
        },
        crate::EventStamp { seq: 1, at_ms: 500 },
    );
    drop(run_log);
}

/// A node's durable sessions tree is `<state-dir>/nodes/<partition>/sessions`
/// with the partition named for the node's fingerprint alone — one portable
/// path component (`sha256-<hex>`, the colon being illegal in a file name on
/// Windows) — and every file the local store lays out lands at the same
/// relative place under it. Hub-only state sits apart from every partition.
#[test]
fn a_node_store_lays_the_local_tree_out_under_the_nodes_partition() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path();
    let fingerprint = node_fingerprint("a1");
    let partition = state_dir
        .join("nodes")
        .join(format!("sha256-{}", "a1".repeat(32)));
    let root = partition.join("sessions");
    let node = SessionStore::for_node(state_dir, &fingerprint).unwrap();
    let local = SessionStore::new(tmp.path().join("local-sessions"));
    let cwd = "/home/me/proj";

    assert_eq!(
        node_partition(&fingerprint).unwrap(),
        format!("sha256-{}", "a1".repeat(32))
    );
    assert_eq!(node_sessions_root(state_dir, &fingerprint).unwrap(), root);
    assert_eq!(node.root(), root.as_path());
    // The node's cwd style is the node's, not the host's: the same mixed-case
    // cwd slugged for a Windows node and for a Unix one land in different
    // folders, so a hub lays out either node's tree from either host.
    let mixed = "/home/Me/Proj";
    let windows_style = node.clone().with_windows_slugs(true).cwd_dir(mixed);
    let unix_style = node.clone().with_windows_slugs(false).cwd_dir(mixed);
    assert_eq!(windows_style, root.join(cwd_slug_with(mixed, true)));
    assert_eq!(unix_style, root.join(cwd_slug_with(mixed, false)));
    assert_ne!(
        windows_style, unix_style,
        "the platform style a store carries decides the node's folder"
    );

    for (node_path, local_path) in [
        (node.cwd_dir(cwd), local.cwd_dir(cwd)),
        (
            node.session_json(cwd, "My Session"),
            local.session_json(cwd, "My Session"),
        ),
        (
            node.session_jsonl(cwd, "My Session"),
            local.session_jsonl(cwd, "My Session"),
        ),
        (
            node.journal(cwd, "My Session"),
            local.journal(cwd, "My Session"),
        ),
        (
            node.subagent_dir(cwd, "My Session"),
            local.subagent_dir(cwd, "My Session"),
        ),
        (node.writer_start_lock(cwd), local.writer_start_lock(cwd)),
    ] {
        assert_eq!(
            node_path.strip_prefix(&root).unwrap(),
            local_path.strip_prefix(local.root()).unwrap(),
            "a node store lays out the same tree a local store does"
        );
        assert!(
            node_path.starts_with(&partition),
            "{node_path:?} left the node's partition"
        );
    }

    let hub_only = hub_state_dir(state_dir);
    assert_eq!(hub_only, state_dir.join("hub"));
    assert!(
        !hub_only.starts_with(&partition) && !hub_only.starts_with(&root),
        "hub-only state never sits inside a node's tree"
    );
}

/// Only a node key names a partition. Anything that is not a pinned Noise
/// fingerprint is refused rather than folded into a directory, so no value can
/// climb out of `<state-dir>/nodes` or land in another node's tree — and one
/// key spells one partition whatever case it was written in.
#[test]
fn only_a_node_fingerprint_names_a_partition() {
    let tmp = tempfile::tempdir().unwrap();
    let bad = [
        String::new(),
        "../../escape".to_string(),
        "sha256:".to_string(),
        "sha256:abc".to_string(),
        format!("sha256:{}", "zz".repeat(32)),
        "a1".repeat(32),
        "sha256-6f1d".to_string(),
        format!("sha256-{}", "a1".repeat(32)),
    ];
    for value in &bad {
        assert!(
            node_partition(value).is_err(),
            "{value:?} named a partition"
        );
        assert!(
            SessionStore::for_node(tmp.path(), value).is_err(),
            "{value:?} named a store root"
        );
    }

    let upper = format!("sha256:{}", "AB".repeat(32));
    assert_eq!(
        node_partition(&upper).unwrap(),
        format!("sha256-{}", "ab".repeat(32)),
        "one key, one partition, whatever case it was written in"
    );
}

/// A session tree the TUI wrote is read and restored by the hub's node store:
/// the snapshot, the transcript records — a user turn's attachment references
/// included — and a sub-agent run whose transcript is named relative to the
/// session all come back from under the node's partition, entry for entry the
/// same as the local store restores.
#[test]
fn a_tui_session_tree_is_read_and_restored_by_a_node_store() {
    hrdr_test_support::with_test_env(|_| {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = "/home/me/proj";
        let local = SessionStore::new(tmp.path().join("tui-sessions"));
        let state_dir = tmp.path().join("hub-state");
        let node = SessionStore::for_node(&state_dir, &node_fingerprint("a1")).unwrap();

        write_session_with_run(&local, cwd, "shared", "Shared");

        // The session's folder, laid out under the hub's node partition. Its
        // absolute root changed and nothing stored inside names one.
        copy_tree(&local.cwd_dir(cwd), &node.cwd_dir(cwd));
        assert!(node.session_json(cwd, "shared").starts_with(node.root()));

        let via_local = crate::Session::load_in(&local, cwd, "shared", true).unwrap();
        let via_node = crate::Session::load_in(&node, cwd, "shared", true).unwrap();

        assert_eq!(via_node.state.name, "Shared");
        assert_eq!(via_node.state.messages.len(), 1);
        assert_eq!(
            via_node.state.transcript, via_local.state.transcript,
            "the same session, restored entry for entry"
        );
        let kinds: Vec<&crate::EntryKind> =
            via_node.state.transcript.iter().map(|e| &e.kind).collect();
        assert!(
            matches!(
                kinds.as_slice(),
                [
                    crate::EntryKind::User(u),
                    crate::EntryKind::Assistant(_),
                    crate::EntryKind::Tool { .. }
                ] if u == "audit the config"
            ),
            "folded from the node's own transcript file: {kinds:?}"
        );
        assert_eq!(
            via_node.state.transcript[0].attachments,
            vec![shot_ref()],
            "the user turn's attachment references survived the move"
        );

        // The run's transcript resolves through the node's tree, not the one
        // the TUI wrote it under.
        let dir = node.cwd_dir(cwd);
        let run = &via_node.state.subagent_runs[0];
        let run_jsonl = node.subagent_dir(cwd, "shared").join("000-explore.jsonl");
        assert!(
            run_jsonl.starts_with(node.root()) && run_jsonl.exists(),
            "the run's transcript moved with the session: {run_jsonl:?}"
        );
        let restored_run = run
            .load(&dir, true)
            .unwrap()
            .expect("the run's transcript still restores under the node's root");
        assert!(
            restored_run
                .state
                .transcript
                .iter()
                .any(|e| matches!(&e.kind, crate::EntryKind::Assistant(t) if t.contains("the layout is fine"))),
            "the sub-agent's own records folded: {:?}",
            restored_run.state.transcript
        );
    });
}

/// And the other way round: a tree the hub's node store wrote opens in a
/// local store, the same entries and the same run.
#[test]
fn a_hub_node_tree_is_read_and_restored_by_a_local_store() {
    hrdr_test_support::with_test_env(|_| {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = "/home/me/proj";
        let state_dir = tmp.path().join("hub-state");
        let node = SessionStore::for_node(&state_dir, &node_fingerprint("a1")).unwrap();
        let local = SessionStore::new(tmp.path().join("tui-sessions"));

        write_session_with_run(&node, cwd, "hub-written", "Hub Written");
        copy_tree(&node.cwd_dir(cwd), &local.cwd_dir(cwd));

        let from_node = crate::Session::load_in(&node, cwd, "hub-written", true).unwrap();
        let from_local = crate::Session::load_in(&local, cwd, "hub-written", true).unwrap();
        assert_eq!(from_local.state.name, "Hub Written");
        assert_eq!(
            from_local.state.transcript, from_node.state.transcript,
            "the same session, restored entry for entry"
        );
        assert_eq!(from_local.state.transcript[0].attachments, vec![shot_ref()]);
        assert!(
            crate::list_sessions_in(&local, true)
                .iter()
                .any(|m| m.id == "hub-written"),
            "the local picker lists the hub's session"
        );
        let dir = local.cwd_dir(cwd);
        let run = &from_local.state.subagent_runs[0];
        assert!(
            run.load(&dir, true).unwrap().is_some(),
            "the run's transcript resolves under the local root"
        );
    });
}

/// The node partition is what keeps two machines' sessions apart: the same
/// cwd and the same session id on two nodes are two sessions, each node reads
/// only its own, and neither reaches the local sessions directory.
#[test]
fn the_same_session_id_on_two_nodes_is_two_sessions() {
    hrdr_test_support::with_test_env(|_| {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("hub-state");
        let cwd = "/home/me/proj";
        let node_a = SessionStore::for_node(&state_dir, &node_fingerprint("a1")).unwrap();
        let node_b = SessionStore::for_node(&state_dir, &node_fingerprint("b2")).unwrap();
        assert_ne!(node_a.root(), node_b.root());

        write_session_with_run(&node_a, cwd, "shared", "On A");

        assert!(
            node_a.session_json(cwd, "shared").exists(),
            "node A's session landed in its own partition"
        );
        assert!(
            !node_b.session_json(cwd, "shared").exists(),
            "and not in node B's"
        );
        assert_eq!(
            crate::list_sessions_in(&node_b, true).len(),
            0,
            "node B lists nothing of node A's"
        );

        // Node B has its own session under the very same id and cwd.
        write_session_with_run(&node_b, cwd, "shared", "On B");
        let a = crate::Session::load_in(&node_a, cwd, "shared", true).unwrap();
        let b = crate::Session::load_in(&node_b, cwd, "shared", true).unwrap();
        assert_eq!(a.state.name, "On A");
        assert_eq!(b.state.name, "On B");
        // Both files sit under the one per-cwd slug, in different partitions.
        assert!(
            node_a.session_json(cwd, "shared").starts_with(
                state_dir
                    .join("nodes")
                    .join(node_partition(&node_fingerprint("a1")).unwrap())
            ),
            "node A's file lives in its own partition"
        );
        assert!(
            node_b.session_json(cwd, "shared").starts_with(
                state_dir
                    .join("nodes")
                    .join(node_partition(&node_fingerprint("b2")).unwrap())
            ),
            "node B's file lives in its own"
        );
        assert!(
            !SessionStore::at_default()
                .session_json(cwd, "shared")
                .exists()
        );
    });
}

/// A transcript under a node's partition recovers from a torn tail the way a
/// TUI's own does: the records written whole still fold, the half-written line
/// costs only itself, and the next append starts a line of its own instead of
/// gluing onto the fragment.
#[test]
fn a_torn_tail_in_a_node_stores_transcript_keeps_the_whole_records() {
    hrdr_test_support::with_test_env(|_| {
        use crate::transcript_log::{
            Record,
            TranscriptLog,
            read_records,
        };

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("hub-state");
        let node = SessionStore::for_node(&state_dir, &node_fingerprint("a1")).unwrap();
        let cwd = "/home/me/proj";
        crate::Session::new(store_state(cwd, "Torn"))
            .save_in(&node, "torn", true)
            .unwrap();

        let path = node.session_jsonl(cwd, "torn");
        let mut log = TranscriptLog::append(&path).unwrap();
        log.write_stamped(
            &Record::Steered {
                text: "audit the config".into(),
                attachments: Vec::new(),
            },
            crate::EventStamp {
                seq: 1,
                at_ms: 1_000,
            },
        );
        log.write_stamped(
            &Record::Text {
                chunk: "on it".into(),
            },
            crate::EventStamp {
                seq: 2,
                at_ms: 1_100,
            },
        );
        drop(log);

        // The machine died mid-write: a fragment with no newline of its own.
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(br#"{"t":"text","chunk":"half an ans"#);
        std::fs::write(&path, bytes).unwrap();

        let records = read_records(&path).unwrap();
        assert_eq!(
            records.len(),
            2,
            "the whole records before the torn line survive: {records:?}"
        );
        let loaded = crate::Session::load_in(&node, cwd, "torn", true).unwrap();
        assert!(
            loaded
                .state
                .transcript
                .iter()
                .any(|e| matches!(&e.kind, crate::EntryKind::Assistant(t) if t == "on it")),
            "and the session folds them: {:?}",
            loaded.state.transcript
        );

        // A later append is a line of its own; the fragment stays one broken
        // line rather than swallowing the record after it.
        let mut log = TranscriptLog::append(&path).unwrap();
        log.write_stamped(
            &Record::Text {
                chunk: " done".into(),
            },
            crate::EventStamp {
                seq: 3,
                at_ms: 1_200,
            },
        );
        drop(log);
        let records = read_records(&path).unwrap();
        assert_eq!(records.len(), 3, "{records:?}");
        assert!(
            matches!(records.last(), Some(Record::Text { chunk }) if chunk == " done"),
            "the record after the tear reads back: {records:?}"
        );
        let loaded = crate::Session::load_in(&node, cwd, "torn", true).unwrap();
        assert!(
            loaded
                .state
                .transcript
                .iter()
                .any(|e| matches!(&e.kind, crate::EntryKind::Assistant(t) if t == "on it done")),
            "the reply picks up where the tear cut it: {:?}",
            loaded.state.transcript
        );
    });
}

/// Retention compresses an idle session inside a node's partition to `.zst`
/// and both sides still read it: the snapshot loads and the transcript is
/// resolved and folded from its compressed copy.
#[test]
fn a_compressed_session_in_a_node_partition_still_loads() {
    hrdr_test_support::with_test_env(|_| {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("hub-state");
        let node = SessionStore::for_node(&state_dir, &node_fingerprint("a1")).unwrap();
        let cwd = "/home/me/proj";

        let mut state = store_state(cwd, "Idle");
        state.transcript = Vec::new();
        crate::Session {
            version: 2,
            created: 1,
            updated: 1,
            state,
        }
        .save_in(&node, "idle", true)
        .unwrap();
        let transcript = node.session_jsonl(cwd, "idle");
        let mut log = crate::transcript_log::TranscriptLog::append(&transcript).unwrap();
        log.write_stamped(
            &crate::transcript_log::Record::Text {
                chunk: "kept through the sweep".into(),
            },
            crate::EventStamp {
                seq: 1,
                at_ms: 1_000,
            },
        );
        drop(log);

        crate::sweep_sessions_in(&node, Some(1), None);

        let compressed = node.cwd_dir(cwd).join("idle.json.zst");
        assert!(
            compressed.exists() && !node.session_json(cwd, "idle").exists(),
            "the sweep compressed the snapshot in the node's own partition"
        );
        let compressed_transcript = crate::transcript_log::compressed_transcript_path(&transcript);
        assert!(compressed_transcript.exists() && !transcript.exists());
        assert_eq!(
            crate::transcript_log::resolve_transcript_path(&transcript),
            Some(compressed_transcript.clone()),
            "the transcript resolves through its compressed copy"
        );

        let loaded = crate::Session::load_in(&node, cwd, "idle", true).unwrap();
        assert_eq!(loaded.state.name, "Idle");
        let folded = crate::transcript_log::read_transcript(&compressed_transcript);
        assert!(
            folded
                .iter()
                .any(|e| matches!(&e.kind, crate::EntryKind::Assistant(t) if t == "kept through the sweep")),
            "the compressed transcript still folds: {folded:?}"
        );
        // And the local store reads the same compressed tree.
        let local = SessionStore::new(node.root());
        assert_eq!(
            crate::Session::load_in(&local, cwd, "idle", true)
                .unwrap()
                .state
                .name,
            "Idle"
        );
    });
}

/// Every session entry point takes the store it is given: saving, loading,
/// listing, resolving, locking and forking all stay under that root and leave
/// the default sessions directory untouched.
#[test]
fn store_entry_points_write_read_and_lock_under_the_given_root() {
    hrdr_test_support::with_test_env(|_| {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        let cwd = "/home/me/proj";
        let default_store = SessionStore::at_default();

        let mut saved = crate::save_session_in(&store, &store_state(cwd, "Temp"), true)
            .unwrap()
            .expect("a saveable session");
        assert!(saved.first_save);
        // Release the mint's open-lock so the session can be opened here.
        drop(saved.open_lock.take());
        let path = store.session_json(cwd, &saved.id);
        assert!(path.starts_with(tmp.path()), "{path:?} escaped the root");
        assert!(
            !default_store.session_json(cwd, &saved.id).exists(),
            "the default sessions dir must not hold a store-rooted session"
        );
        assert!(!default_store.root().starts_with(tmp.path()));
        assert!(
            crate::list_sessions_in(&store, true)
                .iter()
                .any(|m| m.id == saved.id)
        );
        assert!(!crate::list_sessions(true).iter().any(|m| m.id == saved.id));
        assert_eq!(
            crate::resolve_session_in(&store, cwd, "Temp", true).map(|(id, _)| id),
            Some(saved.id.clone())
        );
        assert!(crate::resolve_session(cwd, "Temp", true).is_none());
        assert_eq!(
            crate::Session::load_in(&store, cwd, &saved.id, true)
                .unwrap()
                .state
                .name,
            "Temp"
        );

        // The open-lock and its listing live in the store's cwd directory.
        let (_, lock) = crate::Session::open_in(&store, cwd, &saved.id, true).unwrap();
        let lock_path = store.cwd_dir(cwd).join(format!(".{}.open.lock", saved.id));
        assert!(lock_path.exists());
        assert!(
            crate::list_live_session_locks_in(&store, cwd)
                .iter()
                .any(|lock| lock.session_id == saved.id)
        );
        assert!(
            crate::list_live_session_locks(cwd)
                .iter()
                .all(|lock| lock.session_id != saved.id)
        );
        let second = crate::acquire_session_lock_in(&store, cwd, &saved.id);
        assert!(second.is_err(), "the held lock must refuse a second holder");
        drop(lock);

        // Id minting reserves under the store's directory.
        let (next, reservation) = crate::unique_session_id_in(&store, cwd, "Temp");
        assert_eq!(next, "temp-2");
        assert!(store.cwd_dir(cwd).join(format!(".{next}.lock")).exists());
        drop(reservation);

        // Forking files the copy under the same root.
        let (fork_id, _, fork_lock) = crate::Session::fork_in(&store, cwd, &path, true).unwrap();
        assert!(store.session_json(cwd, &fork_id).starts_with(tmp.path()));
        drop(fork_lock);

        // A journal append lands beside the snapshot and replays on load.
        let journal_id = "journaled";
        crate::Session::new(store_state(cwd, "Journaled"))
            .save_in(&store, journal_id, true)
            .unwrap();
        crate::Session::append_journal_in(
            &store,
            cwd,
            journal_id,
            1,
            &crate::journal_anchor(&[crate::Message::user("hi")]),
            true,
            &[crate::Message::user("next")],
            true,
        )
        .unwrap();
        assert!(store.journal(cwd, journal_id).exists());
        assert_eq!(
            crate::Session::load_in(&store, cwd, journal_id, true)
                .unwrap()
                .state
                .messages
                .len(),
            2
        );
    });
}

/// A synthetic long cwd whose uncapped slug would exceed the filesystem's
/// per-component limit (`NAME_MAX`, 255 bytes), ending in `tail` so two of them
/// differ only well past the slug's cut.
fn long_cwd(tail: &str) -> String {
    let components = vec!["project-".repeat(7); 7].join("/");
    format!("/{}/{components}/x{tail}", "w".repeat(37))
}

/// A long cwd whose uncapped slug overflowed NAME_MAX still saves, lists,
/// resolves and loads through the store.
#[test]
fn a_long_cwd_round_trips_through_the_store() {
    hrdr_test_support::with_test_env(|_| {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        let cwd = long_cwd("one");
        // The cwd really is long enough that the uncapped slug would overflow
        // NAME_MAX, and the cap really bit.
        let plain = crate::paths::plain_cwd_slug_with(&cwd, cfg!(windows));
        assert!(
            plain.len() + 1 + CWD_SLUG_HASH_HEX_CHARS > 255,
            "the test cwd's uncapped slug still fits NAME_MAX"
        );
        assert!(plain.len() > CWD_SLUG_MAX_BYTES);
        let slug = cwd_slug(&cwd);
        assert!(slug.len() <= CWD_SLUG_MAX_BYTES);

        let mut saved = crate::save_session_in(&store, &store_state(&cwd, "Long"), true)
            .unwrap()
            .expect("a saveable session");
        assert!(saved.first_save);
        drop(saved.open_lock.take());
        let path = store.session_json(&cwd, &saved.id);
        assert!(path.exists(), "{path:?} was not written");
        assert!(path.starts_with(tmp.path()), "{path:?} escaped the root");
        let folder = path
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy();
        assert!(
            folder.len() <= CWD_SLUG_MAX_BYTES,
            "session folder name is {} bytes: {folder}",
            folder.len()
        );
        assert!(
            crate::list_sessions_in(&store, true)
                .iter()
                .any(|m| m.id == saved.id)
        );
        assert_eq!(
            crate::resolve_session_in(&store, &cwd, "Long", true).map(|(id, _)| id),
            Some(saved.id.clone())
        );
        assert_eq!(
            crate::Session::load_in(&store, &cwd, &saved.id, true)
                .unwrap()
                .state
                .name,
            "Long"
        );
    });
}

/// Two different long cwds that share the slug's readable prefix keep their
/// session folders apart.
#[test]
fn two_long_cwds_get_distinct_session_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(tmp.path());
    let a = long_cwd("one");
    let b = long_cwd("two");
    let a_dir = store.cwd_dir(&a);
    let b_dir = store.cwd_dir(&b);
    assert_ne!(a_dir, b_dir);
    for dir in [&a_dir, &b_dir] {
        let name = dir.file_name().unwrap().to_string_lossy();
        assert!(
            name.len() <= CWD_SLUG_MAX_BYTES,
            "folder name is {} bytes: {name}",
            name.len()
        );
    }
}

/// Retention sweeps only the root its store owns, leaving another root's
/// sessions alone.
#[test]
fn sweep_sessions_in_acts_only_on_the_given_root() {
    hrdr_test_support::with_test_env(|_| {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        let cwd = "/home/me/proj";
        let old = crate::Session {
            version: 2,
            created: 1,
            updated: 1,
            state: store_state(cwd, "Old"),
        };
        old.save_in(&store, "old", true).unwrap();
        let default_old = crate::Session {
            version: 2,
            created: 1,
            updated: 1,
            state: store_state(cwd, "DefaultOld"),
        };
        default_old
            .save_in(&SessionStore::at_default(), "default-old", true)
            .unwrap();

        crate::sweep_sessions_in(&store, Some(1), None);

        assert!(store.cwd_dir(cwd).join("old.json.zst").exists());
        assert!(!store.cwd_dir(cwd).join("old.json").exists());
        assert!(
            SessionStore::at_default()
                .session_json(cwd, "default-old")
                .exists(),
            "a sweep of one store must not compress another root's sessions"
        );
    });
}

/// A saved session claims its folder with the `cwd` marker, and the marker is
/// never listed as a session.
#[test]
fn a_saved_session_claims_its_folder_with_the_cwd_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(tmp.path());
    let cwd = "/home/me/proj";
    let mut saved = crate::save_session_in(&store, &store_state(cwd, "Marker"), true)
        .unwrap()
        .expect("a saveable session");
    drop(saved.open_lock.take());
    let dir = store.cwd_dir(cwd);
    assert_eq!(
        std::fs::read_to_string(dir.join(crate::paths::CWD_MARKER_FILE)).unwrap(),
        cwd
    );
    let listed = crate::list_sessions_in(&store, true);
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].id, saved.id);
    assert!(listed[0].error.is_none(), "the marker is not a session row");
}

/// Minting a session id claims the new folder too: the marker is written
/// before any session file exists, so a colliding cwd cannot take the folder
/// between the reservation and the first save.
#[test]
fn minting_a_session_id_claims_its_folder_with_the_cwd_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(tmp.path());
    let cwd = "/home/me/reserve";
    let (id, reservation) = crate::unique_session_id_in(&store, cwd, "First");
    assert_eq!(id, "first");
    let dir = store.cwd_dir(cwd);
    assert!(dir.is_dir(), "the folder was created for the reservation");
    assert_eq!(
        std::fs::read_to_string(dir.join(crate::paths::CWD_MARKER_FILE)).unwrap(),
        cwd
    );
    drop(reservation);
}

/// An old-scheme session folder (`<flatten>-<16 hex>`) is adopted when the
/// cwd is resolved: its session loads, the folder moves to the plain name with
/// the `cwd` marker, and the marker is never listed as a session.
#[test]
fn a_legacy_session_folder_is_adopted_and_listed() {
    let tmp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(tmp.path());
    let cwd = "/home/me/Proj";
    let legacy = tmp.path().join("home-me-proj-0123456789abcdef");
    std::fs::create_dir_all(&legacy).unwrap();
    let session = crate::Session {
        version: 2,
        created: 1,
        updated: 2,
        state: store_state(cwd, "Old"),
    };
    std::fs::write(
        legacy.join("old.json"),
        serde_json::to_string(&session).unwrap(),
    )
    .unwrap();
    // Not listed while it sits in the old folder: nothing resolved this cwd yet.
    assert!(crate::list_sessions_in(&store, true).is_empty());

    let loaded = crate::Session::load_in(&store, cwd, "old", true).unwrap();
    assert_eq!(loaded.state.name, "Old");
    assert!(!legacy.exists(), "the old folder moved");
    let plain = tmp.path().join("-home-me-Proj");
    assert!(plain.join("old.json").is_file());
    assert_eq!(
        std::fs::read_to_string(plain.join(crate::paths::CWD_MARKER_FILE)).unwrap(),
        // Windows folds the case the marker records.
        crate::paths::normalize_cwd(cwd, cfg!(windows))
    );
    let listed = crate::list_sessions_in(&store, true);
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].id, "old");
    assert!(listed[0].error.is_none(), "the marker is not a session row");
}
