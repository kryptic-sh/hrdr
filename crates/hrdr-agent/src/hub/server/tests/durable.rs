//! Tests for the hub's durable per-node session store (`--state-dir`).

use std::path::Path;
use std::time::{
    Duration,
    Instant,
};

use hrdr_transcript::Record;

use super::*;
use crate::EntryKind;
use crate::Session;
use crate::SessionStore;
use crate::hub::server::durable::{
    HubDurableStore,
    hub_event_record,
};

/// The hub session id a registration and node fingerprint derive, so a test
/// reads the file the hub wrote under the name the hub knows it by.
fn durable_hub_session_id(fingerprint: &str, session_id: &str) -> String {
    derive_hub_session_id(fingerprint, session_id)
}

/// Queue every event of `transcript` through the store, stamped with its own
/// sequence from 1 and a unix second each.
fn record_events(
    store: &HubDurableStore,
    hub_session_id: &str,
    events: impl IntoIterator<Item = HubEvent>,
) {
    for (index, event) in events.into_iter().enumerate() {
        let seq = index as u64 + 1;
        let Some(record) = hub_event_record(&event) else {
            continue;
        };
        store.record_transcript(hub_session_id, seq, 1_700_000_000 + seq, record);
    }
}

/// The hub's session record and transcript land in that node's partition in
/// the shared session format: the session loader, the listing and the
/// transcript readers open them the way they open a local session's files.
#[test]
fn a_node_session_and_its_transcript_are_written_in_the_node_partition() {
    let state_dir = tempfile::tempdir().expect("create state dir");
    let fp = node_fingerprint(&InstallKey::generate());
    let registration = sample_registration("sess-durable");
    let hub_session_id = durable_hub_session_id(&fp, &registration.session_id);

    let store = HubDurableStore::open(state_dir.path()).expect("open durable store");
    store.record_session(&fp, &hub_session_id, &registration);
    record_events(
        &store,
        &hub_session_id,
        [
            HubEvent::UserMessage {
                text: "hello".to_string(),
            },
            HubEvent::Notice {
                message: "noted".to_string(),
            },
            HubEvent::ToolStart {
                id: "t1".to_string(),
                name: "shell".to_string(),
                args: r#"{"command":["ls"]}"#.to_string(),
            },
            HubEvent::ToolEnd {
                id: "t1".to_string(),
                name: "shell".to_string(),
                result: "ok".to_string(),
                ok: true,
            },
        ],
    );
    drop(store);

    let node_store = SessionStore::for_node(state_dir.path(), &fp).expect("node partition");
    let json = node_store.session_json(&registration.cwd, &hub_session_id);
    let session = Session::load_path(&json, false).expect("the shared loader reads the snapshot");
    assert_eq!(session.state.name, registration.session_name);
    assert_eq!(session.state.cwd, registration.cwd);
    assert_eq!(session.state.model.to_string(), "openai://gpt-5");
    // The file stem is the sanitized (length-capped) id; the full hub session
    // id rides in the snapshot's `hub_id`, so a reader of the tree recovers it.
    assert_eq!(
        session.state.hub_id.as_deref(),
        Some(hub_session_id.as_str())
    );
    assert_eq!(
        json.file_stem().and_then(|stem| stem.to_str()),
        Some(crate::sanitize_name(&hub_session_id).as_str())
    );
    let listed = crate::list_sessions_in(&node_store, false);
    assert!(
        listed
            .iter()
            .any(|meta| meta.path == json && meta.name == registration.session_name),
        "{listed:?}"
    );

    let jsonl = node_store.session_jsonl(&registration.cwd, &hub_session_id);
    let records = crate::transcript_log::read_records(&jsonl).expect("read hub transcript");
    assert_eq!(
        records,
        vec![
            Record::Steered {
                text: "hello".to_string(),
                attachments: Vec::new(),
            },
            Record::Notice {
                msg: "noted".to_string(),
            },
            Record::ToolStart {
                id: "t1".to_string(),
                name: "shell".to_string(),
                args: r#"{"command":["ls"]}"#.to_string(),
            },
            Record::ToolEnd {
                id: "t1".to_string(),
                name: "shell".to_string(),
                result: "ok".to_string(),
                ok: true,
            },
        ]
    );
    // Every line carries the hub's own stream stamp as the canonical
    // `(seq, at_ms)`: the hub sequence, and its unix seconds in milliseconds.
    let raw = std::fs::read_to_string(&jsonl).expect("read raw transcript");
    let stamps: Vec<(u64, i64)> = raw
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("record line json"))
        .map(|line| {
            (
                line["seq"].as_u64().expect("record line carries seq"),
                line["at_ms"].as_i64().expect("record line carries at_ms"),
            )
        })
        .collect();
    assert_eq!(
        stamps,
        vec![
            (1, 1_700_000_001_000),
            (2, 1_700_000_002_000),
            (3, 1_700_000_003_000),
            (4, 1_700_000_004_000),
        ]
    );
    // The shared fold reads the hub's transcript into the entries a TUI resume
    // would render.
    let entries = crate::transcript_log::read_transcript(&jsonl);
    assert!(
        entries
            .iter()
            .any(|entry| matches!(&entry.kind, EntryKind::User(text) if text == "hello")),
        "{entries:?}"
    );
    assert!(
        entries
            .iter()
            .any(|entry| matches!(&entry.kind, EntryKind::Tool { id, .. } if id == "t1")),
        "{entries:?}"
    );
}

/// A delta line the writer holds buffered lands when the session is flushed.
#[test]
fn a_buffered_delta_line_lands_when_the_session_is_flushed() {
    let state_dir = tempfile::tempdir().expect("create state dir");
    let fp = node_fingerprint(&InstallKey::generate());
    let registration = sample_registration("sess-delta");
    let hub_session_id = durable_hub_session_id(&fp, &registration.session_id);
    let node_store = SessionStore::for_node(state_dir.path(), &fp).expect("node partition");

    let store = HubDurableStore::open(state_dir.path()).expect("open durable store");
    store.record_session(&fp, &hub_session_id, &registration);
    // A small delta opens the transcript writer's buffered line instead of
    // writing a line of its own.
    store.record_transcript(
        &hub_session_id,
        1,
        1_700_000_001,
        Record::Text {
            chunk: "hi".to_string(),
        },
    );
    store.flush_session(&hub_session_id);
    drop(store);

    let jsonl = node_store.session_jsonl(&registration.cwd, &hub_session_id);
    assert_eq!(
        crate::transcript_log::read_records(&jsonl).expect("read hub transcript"),
        vec![Record::Text {
            chunk: "hi".to_string(),
        }]
    );
}

/// A session that moved working directory writes where it moved to, and the
/// snapshot under the cwd it left goes, so a listing over the partition names
/// the session once.
#[test]
fn a_moved_cwd_writes_to_the_new_directory_and_drops_the_old_record() {
    let state_dir = tempfile::tempdir().expect("create state dir");
    let fp = node_fingerprint(&InstallKey::generate());
    let registration = sample_registration("sess-moved");
    let hub_session_id = durable_hub_session_id(&fp, &registration.session_id);
    let node_store = SessionStore::for_node(state_dir.path(), &fp).expect("node partition");
    let moved = HubSessionRegistration {
        cwd: "/tmp/moved".to_string(),
        ..sample_registration("sess-moved")
    };

    // One store handle sees both registrations, as a running hub does.
    let store = HubDurableStore::open(state_dir.path()).expect("open durable store");
    store.record_session(&fp, &hub_session_id, &registration);
    store.record_transcript(
        &hub_session_id,
        1,
        1_700_000_001,
        Record::Text {
            chunk: "hi".to_string(),
        },
    );
    store.record_session(&fp, &hub_session_id, &moved);
    store.record_transcript(
        &hub_session_id,
        2,
        1_700_000_002,
        Record::Notice {
            msg: "moved".to_string(),
        },
    );
    drop(store);

    let moved_json = node_store.session_json(&moved.cwd, &hub_session_id);
    let snapshot = Session::load_path(&moved_json, false).expect("the moved snapshot is readable");
    assert_eq!(snapshot.state.cwd, "/tmp/moved");
    assert_eq!(
        snapshot.state.hub_id.as_deref(),
        Some(hub_session_id.as_str())
    );
    let old_json = node_store.session_json(&registration.cwd, &hub_session_id);
    assert!(
        !old_json.exists(),
        "the snapshot of the cwd the session left is gone: {}",
        old_json.display()
    );
    let listed = crate::list_sessions_in(&node_store, false);
    assert_eq!(
        listed
            .iter()
            .filter(|meta| meta.name == registration.session_name)
            .count(),
        1,
        "{listed:?}"
    );
    assert_eq!(
        crate::transcript_log::read_records(&node_store.session_jsonl(&moved.cwd, &hub_session_id))
            .expect("read moved transcript"),
        vec![Record::Notice {
            msg: "moved".to_string(),
        }]
    );
    assert_eq!(
        crate::transcript_log::read_records(
            &node_store.session_jsonl(&registration.cwd, &hub_session_id)
        )
        .expect("read the earlier transcript"),
        vec![Record::Text {
            chunk: "hi".to_string(),
        }],
        "the transcript written before the move stays where it was written"
    );
}

/// A restarted hub's own stream counts from 1 again, so the transcript's line
/// stamps continue above what the same `.jsonl` already holds: one file never
/// repeats a canonical sequence.
#[test]
fn a_restart_continues_the_transcript_sequence_above_the_persisted_one() {
    let state_dir = tempfile::tempdir().expect("create state dir");
    let fp = node_fingerprint(&InstallKey::generate());
    let registration = sample_registration("sess-restart");
    let hub_session_id = durable_hub_session_id(&fp, &registration.session_id);
    let node_store = SessionStore::for_node(state_dir.path(), &fp).expect("node partition");
    let jsonl = node_store.session_jsonl(&registration.cwd, &hub_session_id);

    // First hub process: two events, hub sequences 1 and 2.
    let store = HubDurableStore::open(state_dir.path()).expect("open durable store");
    store.record_session(&fp, &hub_session_id, &registration);
    record_events(
        &store,
        &hub_session_id,
        [
            HubEvent::Notice {
                message: "before".to_string(),
            },
            HubEvent::Notice {
                message: "still before".to_string(),
            },
        ],
    );
    drop(store);

    // Second hub process: a fresh store and its own sequence from 1 again.
    let store = HubDurableStore::open(state_dir.path()).expect("reopen durable store");
    store.record_session(&fp, &hub_session_id, &registration);
    record_events(
        &store,
        &hub_session_id,
        [
            HubEvent::Notice {
                message: "after".to_string(),
            },
            HubEvent::Notice {
                message: "still after".to_string(),
            },
        ],
    );
    drop(store);

    let raw = std::fs::read_to_string(&jsonl).expect("read raw transcript");
    let seqs: Vec<u64> = raw
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("record line json"))
        .map(|line| line["seq"].as_u64().expect("record line carries seq"))
        .collect();
    assert_eq!(seqs, vec![1, 2, 3, 4], "no sequence repeats in one file");
    assert_eq!(
        crate::transcript_log::read_records(&jsonl).expect("read hub transcript"),
        vec![
            Record::Notice {
                msg: "before".to_string(),
            },
            Record::Notice {
                msg: "still before".to_string(),
            },
            Record::Notice {
                msg: "after".to_string(),
            },
            Record::Notice {
                msg: "still after".to_string(),
            },
        ]
    );
}

/// Two nodes with the same session id and cwd keep two sessions: each node has
/// its own partition, and a restart appends to its own transcript.
#[test]
fn the_same_session_id_on_two_nodes_stays_two_sessions() {
    let state_dir = tempfile::tempdir().expect("create state dir");
    let fp_a = node_fingerprint(&InstallKey::generate());
    let fp_b = node_fingerprint(&InstallKey::generate());
    assert_ne!(fp_a, fp_b);
    let registration = sample_registration("same-slug");
    let id_a = durable_hub_session_id(&fp_a, &registration.session_id);
    let id_b = durable_hub_session_id(&fp_b, &registration.session_id);

    let store = HubDurableStore::open(state_dir.path()).expect("open durable store");
    store.record_session(&fp_a, &id_a, &registration);
    store.record_session(&fp_b, &id_b, &registration);
    store.record_transcript(
        &id_a,
        1,
        1_700_000_001,
        Record::Notice {
            msg: "from a".to_string(),
        },
    );
    store.record_transcript(
        &id_b,
        1,
        1_700_000_001,
        Record::Notice {
            msg: "from b".to_string(),
        },
    );
    drop(store);

    let store_a = SessionStore::for_node(state_dir.path(), &fp_a).expect("partition a");
    let store_b = SessionStore::for_node(state_dir.path(), &fp_b).expect("partition b");
    let jsonl_a = store_a.session_jsonl(&registration.cwd, &id_a);
    let jsonl_b = store_b.session_jsonl(&registration.cwd, &id_b);
    assert_eq!(
        crate::transcript_log::read_records(&jsonl_a).expect("read a"),
        vec![Record::Notice {
            msg: "from a".to_string(),
        }]
    );
    assert_eq!(
        crate::transcript_log::read_records(&jsonl_b).expect("read b"),
        vec![Record::Notice {
            msg: "from b".to_string(),
        }]
    );

    // A second hub process re-registers node a's session: the earlier line
    // stays and the new one lands after it.
    let store = HubDurableStore::open(state_dir.path()).expect("reopen durable store");
    store.record_session(&fp_a, &id_a, &registration);
    store.record_transcript(
        &id_a,
        2,
        1_700_000_002,
        Record::Notice {
            msg: "from a again".to_string(),
        },
    );
    drop(store);
    assert_eq!(
        crate::transcript_log::read_records(&jsonl_a).expect("read a after restart"),
        vec![
            Record::Notice {
                msg: "from a".to_string(),
            },
            Record::Notice {
                msg: "from a again".to_string(),
            },
        ]
    );
    assert_eq!(
        crate::transcript_log::read_records(&jsonl_b).expect("read b after restart"),
        vec![Record::Notice {
            msg: "from b".to_string(),
        }]
    );
}

/// An event the store has no session record for is dropped rather than written
/// somewhere invented, and a session registration writes only its own record.
#[test]
fn an_event_for_an_unknown_session_writes_nothing() {
    let state_dir = tempfile::tempdir().expect("create state dir");
    let store = HubDurableStore::open(state_dir.path()).expect("open durable store");
    store.record_transcript(
        "hs_unknown",
        1,
        1_700_000_001,
        Record::Notice {
            msg: "orphan".to_string(),
        },
    );
    drop(store);
    let mut entries = std::fs::read_dir(state_dir.path())
        .expect("list state dir")
        .map(|entry| entry.expect("dir entry").file_name());
    assert!(
        entries.next().is_none(),
        "nothing is written for an unknown session"
    );
}

/// A state directory that is relative or unwritable is refused, so the hub
/// fails to start instead of dropping every write on the floor.
#[test]
fn a_relative_state_dir_is_refused() {
    let err = HubDurableStore::open(Path::new("hub-state"))
        .err()
        .expect("relative state dir");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    assert!(err.to_string().contains("absolute path"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_read_only_state_dir_is_refused() {
    use std::os::unix::fs::PermissionsExt as _;

    let state_dir = tempfile::tempdir().expect("create state dir");
    let path = state_dir.path().join("read-only");
    std::fs::create_dir(&path).expect("create read-only dir");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o500))
        .expect("make the state dir read-only");
    let err = HubDurableStore::open(&path)
        .err()
        .expect("read-only state dir");
    assert!(err.to_string().contains("not writable"), "{err}");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
        .expect("restore the state dir permissions");
}

/// The hub refuses an invalid state dir before it accepts a connection.
#[tokio::test]
async fn the_hub_refuses_an_invalid_state_dir_before_it_accepts_connections() {
    let mut config = config_allowing_nodes(
        HubHttpAuth::Bearer("tok".to_string()),
        [node_fingerprint(&InstallKey::generate())],
    );
    config.state_dir = Some(Path::new("hub-state").to_path_buf());
    let err = match HubServer::start(InstallKey::generate(), config).await {
        Ok(_) => panic!("a relative state dir must be refused"),
        Err(err) => err,
    };
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    assert!(err.to_string().contains("absolute path"), "{err}");
}

/// A state dir another local user could write to, or a symlink standing in for
/// one, is refused: the records and transcripts under it are owner-only.
#[cfg(unix)]
#[test]
fn a_writable_or_linked_state_dir_is_refused() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().expect("create root");
    let shared = root.path().join("shared");
    std::fs::create_dir(&shared).expect("create shared dir");
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o770))
        .expect("make the dir group-writable");
    let err = HubDurableStore::open(&shared)
        .err()
        .expect("a group-writable state dir is refused");
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
    assert!(
        err.to_string().contains("group- or world-writable"),
        "{err}"
    );
    assert!(err.to_string().contains("chmod 700"), "{err}");

    // A plain `mkdir` at the umask default is not writable by others, so it is
    // accepted as the operator left it.
    let owner = root.path().join("owner");
    std::fs::create_dir(&owner).expect("create owner dir");
    std::fs::set_permissions(&owner, std::fs::Permissions::from_mode(0o755))
        .expect("make the dir owner-writable only");
    drop(HubDurableStore::open(&owner).expect("a 0755 state dir is usable"));

    let link = root.path().join("link");
    std::os::unix::fs::symlink(&owner, &link).expect("link the state dir");
    let err = HubDurableStore::open(&link)
        .err()
        .expect("a symlinked state dir is refused");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    assert!(err.to_string().contains("symlink"), "{err}");

    // A link to a path that is not there gets the same diagnostic, not the raw
    // `EEXIST` a create under it would raise.
    let dangling = root.path().join("dangling");
    std::os::unix::fs::symlink(root.path().join("missing"), &dangling)
        .expect("link a path that is not there");
    let err = HubDurableStore::open(&dangling)
        .err()
        .expect("a dangling symlink is refused");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    assert!(
        err.to_string().contains("must be a real directory"),
        "{err}"
    );
}

/// The state directory, the session's own folder and the files in it are
/// owner-only on unix.
#[cfg(unix)]
#[test]
fn the_state_dir_and_its_files_are_owner_only_on_unix() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().expect("create root");
    let state_dir = root.path().join("state");
    let fp = node_fingerprint(&InstallKey::generate());
    let registration = sample_registration("sess-perms");
    let hub_session_id = durable_hub_session_id(&fp, &registration.session_id);

    let store = HubDurableStore::open(&state_dir).expect("open durable store");
    store.record_session(&fp, &hub_session_id, &registration);
    store.record_transcript(
        &hub_session_id,
        1,
        1_700_000_001,
        Record::Notice {
            msg: "private".to_string(),
        },
    );
    drop(store);

    let mode = |path: &Path| {
        std::fs::metadata(path)
            .unwrap_or_else(|err| panic!("stat {}: {err}", path.display()))
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode(&state_dir), 0o700, "the state dir is owner-only");
    let node_store = SessionStore::for_node(&state_dir, &fp).expect("node partition");
    assert_eq!(
        mode(&node_store.cwd_dir(&registration.cwd)),
        0o700,
        "the session's own folder is owner-only"
    );
    assert_eq!(
        mode(&node_store.session_json(&registration.cwd, &hub_session_id)),
        0o600,
        "the session record is owner-only"
    );
    assert_eq!(
        mode(&node_store.session_jsonl(&registration.cwd, &hub_session_id)),
        0o600,
        "the transcript is owner-only"
    );
}

/// Wait for `path` to hold a record against `deadline`, returning what it
/// holds, so a test reads the file the hub's writer thread is still producing.
fn wait_for_records(state_dir: &Path, path: &Path, deadline: Instant) -> Vec<Record> {
    loop {
        if let Ok(records) = crate::transcript_log::read_records(path)
            && !records.is_empty()
        {
            return records;
        }
        if Instant::now() >= deadline {
            panic!(
                "the hub wrote no records to {} (the state dir holds {:?})",
                path.display(),
                files_under(state_dir)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Every file under `root`, for a failure message that says what the hub wrote
/// instead of only what the test looked for.
fn files_under(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                found.push(path.display().to_string());
            }
        }
    }
    found.sort();
    found
}

/// A node that connects to a hub with a state directory writes its session
/// record and transcript there, under its own node partition.
#[tokio::test]
async fn a_connected_node_writes_its_session_and_transcript_into_the_state_dir() {
    let state_dir = tempfile::tempdir().expect("create state dir");
    let hub_key = InstallKey::generate();
    let node_key = InstallKey::generate();
    let fp = node_fingerprint(&node_key);
    let token = generate_hub_bearer_token();
    let mut config = config_allowing_nodes(HubHttpAuth::Bearer(token), [fp.clone()]);
    config.state_dir = Some(state_dir.path().to_path_buf());
    let server = HubServer::start(hub_key, config)
        .await
        .expect("start hub server");
    let client_cfg = HubClientConfig {
        addr: server.node_addr().to_string(),
        hub_fingerprint: server.hub_fingerprint().to_string(),
        hub_public_key: server.hub_public_key_b64().to_string(),
        hub_noise_public_key: server.hub_noise_public_key_b64().to_string(),
    };
    let node = HubClient::start(node_key, client_cfg, sample_registration("sess-live"));
    wait_until_connected(&node).await;

    let hub_session_id = durable_hub_session_id(&fp, "sess-live");
    let node_store = SessionStore::for_node(state_dir.path(), &fp).expect("node partition");
    node.send_event(HubEvent::Notice {
        message: "from the node".to_string(),
    });
    // A small text delta is buffered by the transcript writer: it reaches the
    // file only because the turn's end flushes the session.
    node.send_event(HubEvent::TextDelta {
        text: "hi".to_string(),
    });
    node.send_event(HubEvent::TurnEnd { error: None });

    let jsonl = node_store.session_jsonl("/tmp/demo", &hub_session_id);
    // The hub reports every event accepted before its writer thread has them on
    // disk, so a failure here says the events never reached the hub at all.
    timeout(Duration::from_secs(5), async {
        loop {
            if server.metrics().events_accepted >= 3 {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the hub should accept every event");
    let deadline = Instant::now() + Duration::from_secs(5);
    let records = wait_for_records(state_dir.path(), &jsonl, deadline);
    assert_eq!(
        records,
        vec![
            Record::Notice {
                msg: "from the node".to_string(),
            },
            Record::Text {
                chunk: "hi".to_string(),
            },
        ]
    );
    let json = node_store.session_json("/tmp/demo", &hub_session_id);
    let session = Session::load_path(&json, false).expect("the registered session record");
    assert_eq!(session.state.name, "demo-session");
    drop(node);
    server.shutdown(Duration::from_secs(5)).await;
}

/// One upload for the state-level tests, naming its own session and child.
fn event_upload(
    epoch: &str,
    seq: u64,
    session_id: &str,
    child_id: Option<&str>,
    event: HubEvent,
) -> HubEventUpload {
    HubEventUpload {
        seq,
        ts: unix_now_secs(),
        session_id: session_id.to_string(),
        producer_epoch: epoch.to_string(),
        event,
        child_id: child_id.map(str::to_string),
        truncated: false,
    }
}

/// A child session's events reach its replay ring but write nothing: child
/// transcripts are not persisted yet, so only the parent's files appear.
#[test]
fn a_child_event_writes_no_durable_files() {
    let state_dir = tempfile::tempdir().expect("create state dir");
    let mut state = test_hub_state();
    state.durable = Some(Arc::new(
        HubDurableStore::open(state_dir.path()).expect("open durable store"),
    ));
    let fp = node_fingerprint(&state.install_key);
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let parent_id = state
        .register_session(sample_registration("sess-child"), &fp, 1, tx)
        .expect("register parent");
    state.register_child(
        &parent_id,
        1,
        HubChildRegistration {
            child_id: "child-1".to_string(),
            label: "Explore".to_string(),
            provider: "anthropic".to_string(),
            model: "claude-x".to_string(),
            run_state: HubRunState::Running,
        },
    );
    let child_id = derive_child_hub_session_id(&fp, "sess-child", "child-1");

    state.record_event(
        event_upload(
            "client-1",
            1,
            "sess-child",
            Some("child-1"),
            HubEvent::Notice {
                message: "from the child".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    state.record_event(
        event_upload(
            "client-1",
            2,
            "sess-child",
            None,
            HubEvent::Notice {
                message: "from the parent".to_string(),
            },
        ),
        &parent_id,
        1,
    );
    let (child_replay, parent_replay, child_replay_events) = {
        let sessions = state.sessions.lock().unwrap();
        let child = sessions.get(&child_id).expect("child record");
        let parent = sessions.get(&parent_id).expect("parent record");
        (
            child.replay.len(),
            parent.replay.len(),
            child
                .replay
                .iter()
                .map(|stored| stored.envelope.event.clone())
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(child_replay, 1, "the child event reached its ring");
    assert_eq!(
        child_replay_events,
        vec![HubEvent::Notice {
            message: "from the child".to_string(),
        }]
    );
    assert_eq!(parent_replay, 1, "the parent event reached its ring");

    drop(state);
    let node_store = SessionStore::for_node(state_dir.path(), &fp).expect("node partition");
    let parent_json = node_store.session_json("/tmp/demo", &parent_id);
    let parent_jsonl = node_store.session_jsonl("/tmp/demo", &parent_id);
    let parent_marker = node_store
        .cwd_dir("/tmp/demo")
        .join(hrdr_tools::CWD_MARKER_FILE);
    assert_eq!(
        files_under(state_dir.path()),
        {
            let mut expected = vec![
                parent_marker.display().to_string(),
                parent_json.display().to_string(),
                parent_jsonl.display().to_string(),
            ];
            expected.sort();
            expected
        },
        "only the parent session's record and transcript are written"
    );
    assert_eq!(
        crate::transcript_log::read_records(&parent_jsonl).expect("read parent transcript"),
        vec![Record::Notice {
            msg: "from the parent".to_string(),
        }],
        "the child's event is not appended to the parent's transcript"
    );
}

/// A write the store drops is counted, and the live stream goes on without it:
/// the event still reaches the session's replay ring.
#[test]
fn a_dropped_durable_write_is_counted() {
    let mut state = test_hub_state();
    state.durable = Some(Arc::new(HubDurableStore::closed_for_test()));
    let fp = node_fingerprint(&state.install_key);
    let (tx, _rx) = mpsc::channel(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let parent_id = state
        .register_session(sample_registration("sess-drop"), &fp, 1, tx)
        .expect("register session");
    state.record_event(
        event_upload(
            "client-1",
            1,
            "sess-drop",
            None,
            HubEvent::Notice {
                message: "dropped".to_string(),
            },
        ),
        &parent_id,
        1,
    );

    let metrics = state.metrics.snapshot();
    assert_eq!(
        metrics.durable_writes_dropped, 2,
        "the session record and the transcript record were both dropped"
    );
    assert_eq!(metrics.events_accepted, 1, "the event was still accepted");
    let sessions = state.sessions.lock().unwrap();
    let parent = sessions.get(&parent_id).expect("session record");
    assert_eq!(parent.replay.len(), 1, "the live ring still holds it");
}
