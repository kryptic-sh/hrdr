use super::*;
use crate::Entry;
use crate::EntryKind;
use crate::MessageRole;
use std::path::{
    Path,
    PathBuf,
};

pub(super) use hrdr_test_support::with_test_env;

#[test]
fn child_transcript_dir_nests_under_session() {
    // Both paths below are derived from $XDG_DATA_HOME, and `with_test_env`
    // swaps that process-global for other tests. Derive them under its lock:
    // otherwise a swap can land between the two calls and they disagree.
    with_test_env(|_| {
        let dir = child_transcript_dir("/home/me/proj", "My Session");
        // sessions/<cwd-slug>/subagents/<sanitized-id>
        assert!(dir.ends_with("subagents/my-session"), "got {dir:?}");
        assert!(
            dir.to_string_lossy().contains("home-me-proj"),
            "keyed by cwd slug: {dir:?}"
        );
        // Shares the session's per-cwd directory.
        assert!(dir.starts_with(session_dir("/home/me/proj")));
    });
}

/// A saveable state: one user message, named, rooted at `cwd`.
pub(super) fn state(name: &str, cwd: &str) -> SessionState {
    SessionState {
        name: name.to_string(),
        model: "local://model".parse().unwrap(),
        base_url: "http://x/v1".to_string(),
        cwd: cwd.to_string(),
        messages: vec![Message::user("hi")],
        ..Default::default()
    }
}

/// `save_to_path` writes to an explicit file (creating parent dirs) and the
/// state round-trips back through `load_path` — the sub-agent snapshot
/// primitive. It carries **messages + metadata** (the model context, which
/// the jsonl cannot reconstruct); the sub-agent's *transcript* is its own
/// sibling jsonl, not this snapshot, so it is deliberately absent here.
#[test]
fn save_to_path_round_trips_through_load_path() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("subagents").join("000-probe.json");
    let mut s = state("Sub Agent", "/tmp/proj");
    // A snapshot taken with a live in-memory transcript still writes none of it
    // to the `.json`: the transcript is not part of the snapshot's serde shape.
    s.transcript = vec![Entry::now(EntryKind::Tool {
        id: "call_1".into(),
        name: "read".into(),
        args: "{\"path\":\"x\"}".into(),
        result: "ok".into(),
        ok: true,
        done: true,
    })];
    Session::new(s.clone())
        .save_to_path(&path, true)
        .expect("save_to_path writes the file and creates parent dirs");
    assert!(path.exists(), "the explicit-path file was written");

    let loaded = Session::load_path(&path, true).expect("round-trips back");
    assert_eq!(loaded.state.name, "Sub Agent");
    assert_eq!(loaded.state.cwd, "/tmp/proj");
    // Model context — what a relaunch resumes from — survives verbatim.
    assert_eq!(loaded.state.messages.len(), 1);
    assert_eq!(loaded.state.messages[0].role, MessageRole::User);
    // The transcript is NOT in the snapshot; no sibling jsonl exists here, so
    // it loads empty. (Its own round-trip is pinned by the transcript_log
    // tests and `roundtrip_audit::transcript_rebuilds_from_the_sibling_jsonl`.)
    assert!(
        loaded.state.transcript.is_empty(),
        "the transcript is the sibling jsonl's, not the snapshot's"
    );
}

/// A state too large to be loaded again is a failed save, and the file already
/// there is left as it was.
#[test]
fn a_session_file_over_the_load_limit_is_not_written() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("000-probe.json");
    let mut s = state("Sub Agent", "/tmp/proj");
    Session::new(s.clone()).save_to_path(&path, true).unwrap();
    let before = std::fs::read(&path).unwrap();

    s.messages = vec![Message::user("x".repeat(MAX_SESSION_FILE_BYTES as usize))];
    let err = Session::new(s).save_to_path(&path, true).unwrap_err();

    assert!(err.to_string().contains("limit"), "{err:#}");
    assert!(!err.to_string().contains("/compact"), "{err:#}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// The store's writer refuses the same, so a session that outgrows the limit
/// keeps the last file that can be resumed.
#[test]
fn a_session_over_the_load_limit_keeps_its_last_saved_file() {
    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::new(root.path());
    let mut s = state("Big", "/tmp/proj");
    let path = Session::new(s.clone())
        .save_in(&store, "sess-1", true)
        .unwrap();
    let before = std::fs::read(&path).unwrap();

    s.messages = vec![Message::user("x".repeat(MAX_SESSION_FILE_BYTES as usize))];
    let err = Session::new(s).save_in(&store, "sess-1", true).unwrap_err();

    assert!(err.to_string().contains("limit"), "{err:#}");
    assert!(err.to_string().contains("/compact"), "{err:#}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// Backdate a file's mtime by `secs_old` seconds.
pub(super) fn age_file(path: &Path, secs_old: u64) {
    let ts = hrdr_tools::unix_now().saturating_sub(secs_old);
    let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(ts);
    std::fs::set_times(path, std::fs::FileTimes::new().set_modified(mtime)).unwrap();
}

/// Save a session whose stored `created`/`updated` timestamps are backdated
/// by `secs_old` seconds (while its filesystem mtime remains fresh).
pub(super) fn save_aged_session(st: SessionState, id: &str, secs_old: u64) -> PathBuf {
    let ts = hrdr_tools::unix_now().saturating_sub(secs_old);
    Session {
        version: SESSION_VERSION,
        created: ts,
        updated: ts,
        state: st,
    }
    .save(id, true)
    .unwrap()
}

// ── save / load round-trip ────────────────────────────────────────────────

/// A state written to disk loads back identically — transcript entries with
/// their timestamps, usage counters, todos and all. This is the whole point
/// of the design: save is a serialize, load is an assignment.
#[test]
fn a_state_round_trips_through_a_file() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut st = state("Round Trip", &cwd);
        // Entry times persist as whole unix seconds; use one so the
        // comparison below isn't defeated by dropped sub-second precision.
        let t = crate::time_from_unix(1_700_000_000, jiff::Timestamp::now());
        st.transcript = vec![
            Entry::at(EntryKind::User("hi".into()), t),
            Entry::at(
                EntryKind::Reasoning {
                    text: "hmm".into(),
                    took_ms: Some(900),
                },
                t,
            ),
            Entry::at(EntryKind::Assistant("hello".into()), t),
            Entry::at(EntryKind::Stats("✓ 1 tok".into()), t),
        ];
        st.usage = SessionUsage {
            tokens_in: 10,
            tokens_out: 5,
            cost_usd: 0.25,
            cost_partial: false,
            last_prompt_tokens: Some(10),
            last_completion_tokens: Some(5),
            context_window: Some(1000),
            ..Default::default()
        };
        Session::new(st.clone()).save("round-trip", true).unwrap();

        let back = Session::load(&cwd, "round-trip", true).unwrap().state;
        // The transcript lives in the sibling jsonl, not the `.json`; `save`
        // wrote no jsonl here, so it comes back empty. Its own round-trip is
        // pinned by `roundtrip_audit::transcript_rebuilds_from_the_sibling_jsonl`.
        assert!(
            back.transcript.is_empty(),
            "transcript is not embedded in the .json"
        );
        assert_eq!(back.usage, st.usage, "token counters");
        assert_eq!(back.messages.len(), 1);
        assert_eq!(
            back.id.as_deref(),
            Some("round-trip"),
            "id from the filename"
        );
    });
}

#[test]
fn save_preserves_created_via_cache_without_rereading_the_file() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let st = state("Cache Created", &cwd);
        let original = Session {
            version: SESSION_VERSION,
            created: 1_700_000_000,
            updated: 1_700_000_000,
            state: st.clone(),
        };
        let path = original.save("cache-created", true).unwrap();
        assert_eq!(
            Session::load_path(&path, true).unwrap().created,
            1_700_000_000,
            "first save wrote the given created time"
        );

        // Remove the file: a save that fell back to re-reading the
        // previous file to preserve `created` would find nothing and
        // mint a fresh timestamp instead.
        std::fs::remove_file(&path).unwrap();

        // A brand-new `Session` (as every autosave builds via
        // `Session::new`) for the same state/id — its own `created` is
        // whatever `Session::new` mints; `save` must still recover the
        // ORIGINAL time from the cache, not the fresh one.
        let fresh = Session::new(st);
        assert_ne!(
            fresh.created, 1_700_000_000,
            "sanity: Session::new did not coincidentally mint the same time"
        );
        fresh.save("cache-created", true).unwrap();

        let back = Session::load_path(&path, true).unwrap();
        assert_eq!(
            back.created, 1_700_000_000,
            "the cached creation time survived even with the file gone"
        );
    });
}

/// The round journal's whole contract: rounds appended after a full save
/// come back on load, in order; a full save folds them in and drops the
/// journal; a journal that does not extend the file on disk — a stale one
/// left by a crash — is never replayed; and a torn last line ends the
/// replay at the last whole round.
#[test]
fn round_journal_replays_only_onto_the_history_it_extends() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join("proj").to_string_lossy().to_string();
        let mut st = state("rounds", &cwd);
        Session::new(st.clone()).save("rounds", true).unwrap();
        let base = st.messages.clone();
        let round = |text: &str| vec![Message::assistant(text)];

        Session::append_journal(
            &cwd,
            "rounds",
            base.len(),
            &journal_anchor(&base),
            true,
            &round("one"),
            true,
        )
        .unwrap();
        Session::append_journal(
            &cwd,
            "rounds",
            base.len(),
            &journal_anchor(&base),
            false,
            &round("two"),
            true,
        )
        .unwrap();
        let loaded = Session::load(&cwd, "rounds", true).unwrap();
        let texts: Vec<_> = loaded
            .state
            .messages
            .iter()
            .map(|m| m.content.clone().unwrap_or_default())
            .collect();
        assert_eq!(texts, ["hi", "one", "two"]);

        // A torn tail — a crash mid-append — ends the replay cleanly.
        let journal = journal_file(&session_dir(&cwd), "rounds");
        std::fs::OpenOptions::new()
            .append(true)
            .open(&journal)
            .unwrap()
            .write_all(b"{\"messages\":[{\"role\":\"assi")
            .unwrap();
        assert_eq!(
            Session::load(&cwd, "rounds", true)
                .unwrap()
                .state
                .messages
                .len(),
            3
        );

        // A full save folds the rounds in and drops the journal.
        st.messages = loaded.state.messages.clone();
        Session::new(st.clone()).save("rounds", true).unwrap();
        assert!(!journal.exists());

        // A stale journal for an older base is never replayed onto this one.
        Session::append_journal(
            &cwd,
            "rounds",
            base.len(),
            &journal_anchor(&base),
            true,
            &round("stale"),
            true,
        )
        .unwrap();
        assert_eq!(
            Session::load(&cwd, "rounds", true)
                .unwrap()
                .state
                .messages
                .len(),
            3
        );
    });
}

/// `mint_session` claims the id, the open-lock and the reservation WITHOUT
/// writing a file — the synchronous half of `save_session` a frontend needs
/// on the UI thread before the two-fsync write can go off-thread.
#[test]
fn mint_session_claims_without_writing() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let st = state("chat", &cwd);
        let Some(outcome) = mint_session(&st).unwrap() else {
            panic!("a saveable state mints");
        };
        assert_eq!(outcome.id, "chat");
        assert!(outcome.first_save, "the first mint reports first_save");
        assert!(
            outcome.open_lock.is_some(),
            "the open-lock is taken at mint time"
        );
        assert!(
            outcome.reservation.is_some(),
            "the id is reserved at mint time"
        );
        let dir = session_dir(&cwd);
        let lock = dir.join(".chat.lock");
        assert!(lock.exists(), "reservation lock written at mint");
        assert!(
            !dir.join("chat.json").exists(),
            "mint writes no session file"
        );

        // Holding the reservation blocks a second instance minting the same
        // id…
        let (second, _res2) = unique_session_id(&cwd, "chat");
        assert_eq!(second, "chat-2");
        // …and the write leaves the reservation lock in place — releasing it
        // is the Reservation guard's pid-guarded Drop, not `save`'s job
        // (a save that deleted the lock by path would delete a lock a second
        // instance had reclaimed).
        Session::new(st.persisted())
            .save(&outcome.id, true)
            .unwrap();
        assert!(lock.exists(), "save must not remove the reservation lock");
        // Dropping the outcome (with its reservation) releases it, and only
        // because the lock still names this process's pid.
        drop(outcome);
        assert!(!lock.exists(), "the reservation drop removed the lock");
    });
}

/// `mint_session` on a state that already has an id is a no-op write-wise:
/// the id comes back as-is, nothing is re-reserved.
#[test]
fn mint_session_on_an_ided_state_is_not_a_first_save() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut st = state("chat", &cwd);
        st.id = Some("chat".to_string());
        let Some(outcome) = mint_session(&st).unwrap() else {
            panic!("a saveable state mints");
        };
        assert_eq!(outcome.id, "chat");
        assert!(!outcome.first_save);
        assert!(outcome.open_lock.is_none(), "nothing new to lock");
        assert!(outcome.reservation.is_none(), "nothing new to reserve");
        let dir = session_dir(&cwd);
        assert!(
            !dir.join(".chat.lock").exists(),
            "no reservation lock created for an already-ided state"
        );
    });
}

#[test]
fn read_diagnostics_style_only_the_path_operand() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(r"read\diagnostics");
    std::fs::create_dir_all(&dir).unwrap();
    let missing = dir.join("missing.json");
    let broken = dir.join("broken.json");
    let json = r#"{"version":"C:\\reason\\unchanged"}"#;
    std::fs::write(&broken, json).unwrap();
    let json_reason = serde_json::from_str::<Session>(json)
        .unwrap_err()
        .to_string();
    assert!(json_reason.contains(r"\\reason"), "{json_reason}");
    let compressed = dir.join("broken.json.zst");
    std::fs::write(&compressed, b"not a zstd stream").unwrap();
    let mut decoded = String::new();
    let zstd_reason = zstd::stream::read::Decoder::new(std::fs::File::open(&compressed).unwrap())
        .unwrap()
        .read_to_string(&mut decoded)
        .unwrap_err()
        .to_string();
    let os_reason = std::fs::File::open(&missing).unwrap_err().to_string();
    let invalid_utf8 = dir.join("invalid-utf8.json");
    std::fs::write(&invalid_utf8, [0xff]).unwrap();
    let read_reason = std::fs::read_to_string(&invalid_utf8)
        .unwrap_err()
        .to_string();
    for style in [true, false] {
        for (path, context, reason) in [
            (&missing, "opening", &os_reason),
            (&broken, "parsing", &json_reason),
            (&compressed, "decompressing", &zstd_reason),
            (&invalid_utf8, "reading", &read_reason),
        ] {
            let expected = format!(
                "{context} {}: {reason}",
                hrdr_tools::display_path(path, style)
            );
            assert_eq!(
                format!("{:#}", Session::load_path(path, style).unwrap_err()),
                expected
            );
            let Err(OpenError::Load(err)) = Session::open_path(path, style) else {
                panic!("an invalid file must fail to load after taking its lock");
            };
            assert_eq!(format!("{err:#}"), expected);
            let id = session_id_from_path(path).unwrap();
            let lock = acquire_open_lock(&dir, &id).expect("load failure releases the open-lock");
            drop(lock);
            let err = Session::fork("raw\\cwd", path, style).unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                format!(
                    "reading {}: {expected}",
                    hrdr_tools::display_path(path, style)
                )
            );
        }
    }
}

// ── file size limit ────────────────────────────────────────────────────────

/// A session file exceeding `MAX_SESSION_FILE_BYTES` is rejected with a
/// clear error message mentioning the limit.
#[test]
fn load_path_rejects_oversized_file() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join("p");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.to_str().unwrap().to_string();
        Session::new(state("big", &cwd)).save("big", true).unwrap();
        let path = session_dir(&cwd).join("big.json");

        // Stretch the file past the limit by appending junk.
        let padding = " ".repeat(MAX_SESSION_FILE_BYTES as usize + 1);
        std::fs::write(&path, &padding).unwrap();
        let compressed = path.with_extension("json.zst");
        std::fs::write(
            &compressed,
            zstd::encode_all(padding.as_bytes(), 0).unwrap(),
        )
        .unwrap();

        for style in [true, false] {
            let err = Session::load_path(&path, style).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("100.0 MiB"),
                "error mentions size limit: {msg}"
            );
            assert!(
                msg.contains(&hrdr_tools::display_path(&path, style)),
                "error names the file: {msg}"
            );
            assert_eq!(
                Session::load_path(&compressed, style)
                    .unwrap_err()
                    .to_string(),
                format!(
                    "session file {} exceeds the {:.1} MiB limit",
                    hrdr_tools::display_path(&compressed, style),
                    MAX_SESSION_FILE_BYTES as f64 / (1024.0 * 1024.0)
                )
            );
        }
    });
}

/// A normal-sized session file loads without error (the limit is generous
/// and only blocks pathologically large files).
#[test]
fn load_path_accepts_small_file() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        Session::new(state("small", &cwd))
            .save("small", true)
            .unwrap();
        let loaded = Session::load(&cwd, "small", true).unwrap();
        assert_eq!(loaded.state.name, "small");
    });
}

// ── list_sessions ─────────────────────────────────────────────────────────

/// A session filed under a slug this version does not compute for its cwd
/// (here an old-style `DefaultHasher` suffix) is invisible: not listed, not
/// resolvable by id or name, and refused when opened by path — saving it
/// would land in `session_dir(cwd)` and split it across two folders. One in
/// its own folder still lists, resolves and opens.
#[test]
fn a_session_in_a_stale_slug_folder_is_not_listed_resolved_or_opened() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join("proj").to_string_lossy().into_owned();
        Session::new(state("Kept", &cwd))
            .save("kept", true)
            .unwrap();
        let saved = Session::new(state("Stale", &cwd))
            .save("stale", true)
            .unwrap();
        let stale_dir = sessions_dir().join("proj-0123456789abcdef");
        std::fs::create_dir_all(&stale_dir).unwrap();
        let stale = stale_dir.join("stale.json");
        std::fs::rename(&saved, &stale).unwrap();

        let ids: Vec<String> = list_sessions(true).into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["kept"]);

        assert!(resolve_session(&cwd, "stale", true).is_none());
        assert!(resolve_session(&cwd, "Stale", true).is_none());
        assert_eq!(resolve_session(&cwd, "Kept", true).unwrap().0, "kept");

        let shown_dir = hrdr_tools::display_path(&stale_dir, true);
        for _ in 0..2 {
            // Twice: a refusal must release the lock it took, or the
            // second open would report `Busy`.
            let Err(OpenError::Load(err)) = Session::open_path(&stale, true) else {
                panic!("a stale-folder session must be refused");
            };
            assert!(format!("{err:#}").contains(&shown_dir), "{err:#}");
            let Err(OpenError::Load(err)) = Session::open_path_tail_first(&stale, true, 1) else {
                panic!("a stale-folder session must be refused tail-first too");
            };
            assert!(format!("{err:#}").contains(&shown_dir), "{err:#}");
        }
        let kept = session_file_path(&cwd, "kept");
        assert!(Session::open_path(&kept, true).is_ok());
    });
}

/// `list_sessions` (via `collect_sessions`) caches parsed metadata per file
/// path, keyed by mtime — it backs `arg_completions` for `/resume`, which
/// runs on every keystroke, so re-parsing every session file's full
/// message history each time would be a per-key freeze. A listing right
/// after a rename (a fresh write, so the mtime moves) must still show the
/// new name, not a stale cached one from before the write.
#[test]
fn list_sessions_reflects_a_rename_despite_the_mtime_cache() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        Session::new(state("Before Rename", &cwd))
            .save("renamed", true)
            .unwrap();

        let first = list_sessions(true);
        assert!(
            first.iter().any(|m| m.name == "Before Rename"),
            "first listing sees the session: {first:?}"
        );

        // Overwrite the same file with a different name: a fresh write,
        // so its mtime moves and the cached entry must not be reused.
        Session::new(state("After Rename", &cwd))
            .save("renamed", true)
            .unwrap();

        let second = list_sessions(true);
        assert!(
            second.iter().any(|m| m.name == "After Rename"),
            "second listing sees the rename, not a stale cached entry: {second:?}"
        );
        assert!(
            !second.iter().any(|m| m.name == "Before Rename"),
            "the stale name is gone: {second:?}"
        );
    });
}

// ── resolve_session ───────────────────────────────────────────────────────

#[test]
fn resolve_session_returns_none_for_unknown_id() {
    assert!(resolve_session("/nonexistent/path/xyz", "no-such-session", true).is_none());
}

#[test]
fn resolve_session_exact_id_in_current_cwd() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.to_str().unwrap().to_string();
        Session::new(state("My Chat", &cwd))
            .save("my-chat", true)
            .unwrap();
        let (id, s) = resolve_session(&cwd, "my-chat", true).unwrap();
        assert_eq!(id, "my-chat");
        assert_eq!(s.state.name, "My Chat");
        assert_eq!(s.state.cwd, cwd);
    });
}

#[test]
fn resolve_session_case_insensitive_display_name_match() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join("proj");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.to_str().unwrap().to_string();
        Session::new(state("Work Session", &cwd))
            .save("work", true)
            .unwrap();
        let (id, s) = resolve_session(&cwd, "WORK SESSION", true).expect("case-insensitive match");
        assert_eq!(id, "work");
        assert_eq!(s.state.name, "Work Session");
    });
}

#[test]
fn resolve_session_current_cwd_preferred_over_other_cwd() {
    with_test_env(|tmp| {
        let cwd_a = tmp.path().join("a");
        let cwd_b = tmp.path().join("b");
        std::fs::create_dir(&cwd_a).unwrap();
        std::fs::create_dir(&cwd_b).unwrap();
        let a = cwd_a.to_str().unwrap().to_string();
        let b = cwd_b.to_str().unwrap().to_string();

        Session::new(state("Alpha A", &a))
            .save("alpha", true)
            .unwrap();
        Session::new(state("Alpha B", &b))
            .save("alpha", true)
            .unwrap();

        let (_, s) = resolve_session(&a, "alpha", true).unwrap();
        assert_eq!(
            s.state.name, "Alpha A",
            "current-cwd exact match takes precedence"
        );
        let (_, s) = resolve_session(&b, "alpha", true).unwrap();
        assert_eq!(s.state.name, "Alpha B");
    });
}

fn failed_turn() -> FailedTurn {
    FailedTurn {
        error: "chat endpoint returned 402: add credits".to_string(),
        failed_at_ms: 1_000,
        attempts: 3,
        next_try_at_ms: Some(601_000),
    }
}

/// A watcher reads it from the file under these names, and a resume, which has
/// nothing armed, drops it.
#[test]
fn a_failed_turn_is_in_the_file_and_gone_after_a_resume() {
    let mut saved = state("failed", "/repo");
    assert!(
        serde_json::to_value(&saved)
            .unwrap()
            .get("failed_turn")
            .is_none(),
        "absent while nothing failed"
    );
    saved.failed_turn = Some(failed_turn());
    let json = serde_json::to_value(&saved).unwrap();
    assert_eq!(
        json["failed_turn"],
        serde_json::json!({
            "error": "chat endpoint returned 402: add credits",
            "failed_at_ms": 1_000,
            "attempts": 3,
            "next_try_at_ms": 601_000,
        })
    );
    let read: SessionState = serde_json::from_value(json).unwrap();
    assert_eq!(read.failed_turn, saved.failed_turn);
    assert_eq!(read.restored().failed_turn, None);
}

// ── fork ──────────────────────────────────────────────────────────────────

#[test]
fn forking_a_busy_session_clears_restart_markers() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join("busy-fork");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.to_str().unwrap().to_string();

        let mut busy = state("busy-parent", &cwd);
        busy.messages = vec![Message::user("working on a build")];
        busy.turn_in_progress = true;
        busy.failed_turn = Some(failed_turn());
        busy.active_background_tasks = vec![PersistedBackgroundTask {
            id: 9,
            kind: "watch".to_string(),
            label: "ci".to_string(),
            command_type: None,
            last_log: None,
            repeat: None,
        }];
        // And a delegated run, whose pointer names a transcript under the
        // source's sub-agent dir — a dir the fork does not own.
        busy.subagent_runs = vec![PersistedSubagentRun {
            spawn_bg_id: 1,
            label: "sub-task".to_string(),
            transcript_dir: SessionRelativePath::parse("subagents/busy").unwrap(),
            transcript_stem: "000-sub-task".to_string(),
            ..Default::default()
        }];
        let saved = crate::save_session(&busy, false)
            .expect("save busy session")
            .expect("saveable");
        let source_path = session_file_path(&cwd, &saved.id);

        let (_fork_id, forked, _fork_lock) =
            Session::fork(&cwd, &source_path, false).expect("fork busy session");
        assert!(
            !forked.state.turn_in_progress,
            "fork must not inherit turn_in_progress"
        );
        assert_eq!(forked.state.failed_turn, None, "nothing retries in a fork");
        assert!(
            forked.state.active_background_tasks.is_empty(),
            "fork must not inherit active_background_tasks"
        );
        assert!(
            forked.state.subagent_runs.is_empty(),
            "fork must not inherit sub-agent pointers: its dir is new, and its own \
             first run would reuse the 000- stem of the copied one"
        );
        // The source owned a subagent run; the fork carries no `SubagentId`s.
        assert_eq!(busy.subagent_runs.len(), 1);
        assert!(forked.state.subagent_runs.is_empty());

        let restored = forked.state.restored();
        assert_eq!(
            restored.messages.len(),
            1,
            "restoring a fork must not inject a false restart notice"
        );
        assert!(
            !restored
                .transcript
                .iter()
                .any(|e| matches!(e.kind, crate::EntryKind::Notice(_))),
            "restoring a fork must not append a false restart notice"
        );
    });
}

/// The copied history says that the watch is listening, but its reports go to the
/// source's process, so the copy has to be told.
#[test]
fn a_fork_is_told_that_the_watches_of_its_source_do_not_listen_in_it() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join("watch-fork");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.to_str().unwrap().to_string();
        let task = |id, command: Option<&str>| PersistedBackgroundTask {
            id,
            kind: "command".to_string(),
            label: format!("watch: {id}"),
            command_type: Some("watch".to_string()),
            last_log: None,
            repeat: command.map(|command| hrdr_tools::RepeatSpec::Command(command.to_string())),
        };
        let mut source = state("listening-parent", &cwd);
        source.messages = vec![Message::user("listen for messages")];
        source.active_background_tasks =
            vec![task(5, Some("mail listen --box main")), task(6, None)];
        let saved = crate::save_session(&source, false)
            .expect("save the source")
            .expect("saveable");

        let (fork_id, forked, _lock) =
            Session::fork(&cwd, &session_file_path(&cwd, &saved.id), false).expect("fork");
        let on_disk = Session::load_path(&session_file_path(&cwd, &fork_id), false)
            .expect("the fork is saved");
        for fork in [forked, on_disk] {
            let restored = fork.state.restored();
            assert_eq!(restored.messages.len(), 2, "one notice");
            let told = restored.messages[1].content.as_deref().unwrap_or_default();
            assert!(
                told.contains("not listening in this session")
                    && told.contains("#5 `mail listen --box main`"),
                "{told}"
            );
            assert!(!told.contains("#6"), "only repeating watches: {told}");
        }
    });
}

#[test]
fn fork_clears_acp_session_binding_so_fork_never_reattaches_parent_session() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join("acp-fork");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.to_str().unwrap().to_string();

        let mut parent = state("acp parent", &cwd);
        parent.acp_session = Some(PersistedAcpSession {
            provider: "agy".to_string(),
            session_id: "sess-parent".to_string(),
            reported_cost: Default::default(),
        });
        let saved = crate::save_session(&parent, true)
            .expect("save parent session")
            .expect("saveable");
        let source_path = session_file_path(&cwd, &saved.id);

        let (fork_id, forked, _fork_lock) =
            Session::fork(&cwd, &source_path, true).expect("fork ACP session");
        assert_eq!(
            forked.state.acp_session, None,
            "forked session in memory must clear acp_session"
        );

        let reloaded_fork = Session::load(&cwd, &fork_id, true).expect("reload forked session");
        assert_eq!(
            reloaded_fork.state.acp_session, None,
            "forked session on disk must not carry parent's acp_session"
        );

        let reloaded_parent =
            Session::load_path(&source_path, true).expect("reload parent session");
        assert_eq!(
            reloaded_parent.state.acp_session,
            Some(PersistedAcpSession {
                provider: "agy".to_string(),
                session_id: "sess-parent".to_string(),
                reported_cost: Default::default(),
            }),
            "parent session keeps its acp_session untouched"
        );
    });
}

/// A fork carries the source's transcript including its canonical stamps, so
/// reopening the fork's log reports the same highest sequence and a continued
/// agent starts above it. A compressed source transcript is carried too.
#[test]
fn fork_carries_stamped_transcripts_and_continues_above_the_highest_sequence() {
    use crate::transcript_log::{
        EndStatus,
        Record,
        TranscriptLog,
    };
    with_test_env(|tmp| {
        let cwd = tmp.path().join("p");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.to_str().unwrap().to_string();
        let sdir = session_dir(&cwd);

        Session::new(state("Orig", &cwd))
            .save("orig", true)
            .unwrap();
        let source_path = session_file_path(&cwd, "orig");
        {
            let mut log = TranscriptLog::create(&sdir, "orig").unwrap();
            log.write_stamped(
                &Record::Text {
                    chunk: "kept".into(),
                },
                crate::EventStamp {
                    seq: 12,
                    at_ms: 1_000,
                },
            );
            log.flush();
            log.write_framing(&Record::End {
                status: EndStatus::Ok,
                bytes: 4,
                ts: 1,
            });
        }
        let (new_id, _forked, _lock) = Session::fork(&cwd, &source_path, true).unwrap();
        let fork_jsonl = sdir.join(format!("{new_id}.jsonl"));
        let reopened = TranscriptLog::append(&fork_jsonl).unwrap();
        assert_eq!(reopened.highest_seq(), Some(12));
        drop(reopened);

        // Continuing the fork's log seeds above 12 and writes 13.
        let mut continued = TranscriptLog::append(&fork_jsonl).unwrap();
        let source = crate::StampSource::new();
        source.seed_above(continued.highest_seq().expect("fork carries stamps"));
        let next = source.stamp(crate::AgentEvent::Text("fresh".into()));
        assert_eq!(next.stamp().expect("stamped").seq, 13);
        let event = next.event().clone();
        let rec = crate::transcript_log::from_event(&event).expect("canonical record");
        continued.write_stamped(&rec, next.stamp().expect("stamped"));
        continued.flush();
        drop(continued);
        assert_eq!(
            TranscriptLog::append(&fork_jsonl).unwrap().highest_seq(),
            Some(13)
        );

        // A compressed source transcript is copied as .jsonl.zst, and reopening
        // the fork still reports the persisted sequence.
        Session::new(state("Packed", &cwd))
            .save("packed", true)
            .unwrap();
        let packed_path = session_file_path(&cwd, "packed");
        let packed_jsonl = sdir.join("packed.jsonl");
        {
            let mut log = TranscriptLog::create(&sdir, "packed").unwrap();
            log.write_stamped(
                &Record::Text {
                    chunk: "compressed".into(),
                },
                crate::EventStamp {
                    seq: 21,
                    at_ms: 2_000,
                },
            );
            log.flush();
        }
        let packed_zst = sdir.join("packed.jsonl.zst");
        std::fs::write(
            &packed_zst,
            zstd::encode_all(&std::fs::read(&packed_jsonl).unwrap()[..], 3).unwrap(),
        )
        .unwrap();
        std::fs::remove_file(&packed_jsonl).unwrap();
        let (packed_fork_id, _forked, _lock) = Session::fork(&cwd, &packed_path, true).unwrap();
        let fork_zst = sdir.join(format!("{packed_fork_id}.jsonl.zst"));
        assert!(
            fork_zst.exists(),
            "the compressed transcript is carried over"
        );
        let fork_plain = sdir.join(format!("{packed_fork_id}.jsonl"));
        let reopened_zst = TranscriptLog::append(&fork_plain).unwrap();
        assert_eq!(reopened_zst.highest_seq(), Some(21));
    });
}

/// Forking copies the source's on-disk snapshot into a NEW, independently
/// locked session: a distinct id, a `" (fork)"` name, the content copied —
/// while the SOURCE file and its held open-lock are left untouched.
#[test]
fn fork_copies_content_into_a_new_locked_session_leaving_the_source_alone() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join("p");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.to_str().unwrap().to_string();
        let sdir = session_dir(&cwd);

        // A source session with real content, pinned by a user rename.
        let mut src = state("Orig", &cwd);
        src.named_by_user = true;
        src.messages = vec![Message::user("keep me"), Message::assistant("sure")];
        Session::new(src).save("orig", true).unwrap();
        let source_path = session_file_path(&cwd, "orig");
        // Give the source a real display transcript too, as a busy live
        // session would have: a sibling `orig.jsonl` the fork must carry.
        let mut log = crate::transcript_log::TranscriptLog::create(&sdir, "orig").unwrap();
        log.write_stamped(
            &crate::transcript_log::from_event(&crate::AgentEvent::Text(
                "the conversation so far".into(),
            ))
            .unwrap(),
            crate::EventStamp {
                seq: 4,
                at_ms: 1_700_000_000_000,
            },
        );
        log.flush();
        assert!(sdir.join("orig.jsonl").exists());

        // The other instance holds the source's open-lock.
        let _source_held = acquire_open_lock(&sdir, "orig").unwrap();
        let source_open_lock = sdir.join(".orig.open.lock");
        assert!(source_open_lock.exists());

        let (new_id, forked, fork_lock) = Session::fork(&cwd, &source_path, true).unwrap();

        // Distinct id, forked name, content copied.
        assert_ne!(new_id, "orig", "fork gets a fresh id");
        assert!(
            forked.state.name.ends_with(" (fork)"),
            "forked name ends with ' (fork)': {}",
            forked.state.name
        );
        assert_eq!(forked.state.name, "Orig (fork)");
        assert_eq!(
            forked.state.messages.len(),
            2,
            "conversation copied from the source"
        );
        // The fork's display transcript came along with the jsonl: the same
        // fold the source's pane renders, not an empty conversation.
        assert!(
            !forked.state.transcript.is_empty(),
            "fork carries the source's display transcript"
        );
        assert!(
            forked.state.transcript.iter().any(|e| matches!(
                &e.kind,
                EntryKind::Assistant(s) if s == "the conversation so far"
            )),
            "forked transcript folds the source's records: {:?}",
            forked.state.transcript
        );
        assert_eq!(forked.state.id.as_deref(), Some(new_id.as_str()));
        // A fork starts auto-named: it does not inherit the source's pin, so
        // `session_rename` can rename it.
        assert!(
            !forked.state.named_by_user,
            "a fork starts auto-named rather than inheriting the source's pin"
        );

        // The fork holds its OWN open-lock, and a fresh open of it is Busy.
        assert!(
            sdir.join(format!(".{new_id}.open.lock")).exists(),
            "fork's open-lock file was created"
        );
        let fork_path = session_file_path(&cwd, &new_id);
        match Session::open_path(&fork_path, true) {
            Err(OpenError::Busy { pid, .. }) => assert_eq!(pid, std::process::id()),
            other => panic!("fork lock is not real — expected Busy, got {other:?}"),
        }

        // The SOURCE file and its open-lock are untouched.
        assert!(source_open_lock.exists(), "source open-lock left intact");
        let reloaded = Session::load_path(&source_path, true).unwrap();
        assert_eq!(reloaded.state.name, "Orig", "source file not renamed");
        assert_eq!(reloaded.state.messages.len(), 2, "source content unchanged");
        assert!(
            reloaded.state.named_by_user,
            "the source keeps its user-named pin"
        );

        drop(fork_lock);
        // Once the fork lock is released, the fork opens cleanly.
        Session::open_path(&fork_path, true).expect("fork opens once its lock is freed");
    });
}

/// Two forks of the same source get different ids (no collision) and each
/// holds its own lock.
#[test]
fn forking_twice_yields_distinct_ids() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join("p");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.to_str().unwrap().to_string();
        Session::new(state("Orig", &cwd))
            .save("orig", true)
            .unwrap();
        let source_path = session_file_path(&cwd, "orig");

        let (id1, _s1, _l1) = Session::fork(&cwd, &source_path, true).unwrap();
        let (id2, _s2, _l2) = Session::fork(&cwd, &source_path, true).unwrap();
        assert_ne!(id1, id2, "a second fork does not collide with the first");
    });
}

// ── corrupt session listing ───────────────────────────────────────────────

/// A session file that cannot be parsed is still listed (with an error
/// message) rather than silently skipped.
#[test]
fn corrupt_session_file_is_listed_with_error() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join("p");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.to_str().unwrap().to_string();

        // Write a valid session.
        Session::new(state("good", &cwd))
            .save("good", true)
            .unwrap();

        // Write an unparseable file next to it.
        let dir = session_dir(&cwd);
        std::fs::write(dir.join("corrupt.json"), "not valid json").unwrap();

        let all = list_sessions(true);
        assert_eq!(all.len(), 2, "both valid and corrupt are listed");
        let good = all.iter().find(|m| m.id == "good").unwrap();
        assert!(good.error.is_none(), "valid session has no error");
        let bad = all.iter().find(|m| m.id == "corrupt").unwrap();
        assert!(
            bad.error.is_some(),
            "corrupt session carries an error message"
        );
        assert!(bad.name.is_empty(), "corrupt entry has no name");
        assert!(bad.cwd.is_empty(), "corrupt entry has no cwd");
    });
}

// ── attachments: blobs beside the session ─────────────────────────────────

use hrdr_llm::media::{
    Attachment,
    MediaType,
};

/// A PNG whose bytes are decided by `tag`, so two calls with different tags
/// are genuinely different content (and different digests).
fn png_bytes(tag: u8, pad: usize) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.extend(std::iter::repeat_n(tag, pad));
    v
}

fn png(tag: u8, name: &str) -> Attachment {
    Attachment::new(png_bytes(tag, 64), MediaType::Png, name).expect("a valid png")
}

/// The state `state()` builds, with `attachments` on its one user message.
fn state_with(name: &str, cwd: &str, attachments: Vec<Attachment>) -> SessionState {
    let mut st = state(name, cwd);
    st.messages[0].attachments = attachments;
    st
}

fn blobs_in(cwd: &str) -> Vec<String> {
    let dir = crate::attachment_store::blob_dir_in(&session_dir(cwd));
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

/// How every dialect renders one message's attachments — the thing that
/// actually goes on the wire, and so the thing a resume has to reproduce.
/// Asserting on this rather than on the struct is the point: a resumed
/// attachment that is "equal" but renders differently is still a regression.
fn rendered(m: &Message) -> Vec<serde_json::Value> {
    m.attachments
        .iter()
        .map(|a| {
            serde_json::json!({
                "anthropic": a.anthropic_block(),
                "responses": a.responses_item(),
                "openai": a.openai_part(),
            })
        })
        .collect()
}

#[test]
fn session_write_path_style_errors() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join(r"raw\cwd").display().to_string();
        let session = Session::new(state("write diagnostics", &cwd));
        let dir = session_dir(&cwd);
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::fs::write(&dir, "blocked").unwrap();
        let blocked = tmp.path().join(r"blocked\parent");
        std::fs::create_dir_all(blocked.parent().unwrap()).unwrap();
        std::fs::write(&blocked, "blocked").unwrap();
        let explicit = blocked.join("child/session.json");
        for style in [true, false] {
            assert_eq!(
                session.save("write", style).unwrap_err().to_string(),
                format!(
                    "creating the session directory for {}",
                    hrdr_tools::display_path(Path::new(&cwd), style)
                )
            );
            assert_eq!(
                session
                    .save_to_path(&explicit, style)
                    .unwrap_err()
                    .to_string(),
                format!(
                    "creating {}",
                    hrdr_tools::display_path(explicit.parent().unwrap(), style)
                )
            );
        }
        let cwd = tmp.path().join(r"target\cwd").display().to_string();
        let mut st = state("target", &cwd);
        st.id = Some("write".into());
        let path = session_file_path(&cwd, "write");
        std::fs::create_dir_all(&path).unwrap();
        let session = Session::new(st.clone());
        for style in [true, false] {
            let expected = format!("writing {}", hrdr_tools::display_path(&path, style));
            assert_eq!(
                session.save("write", style).unwrap_err().to_string(),
                expected
            );
            assert_eq!(
                session.save_to_path(&path, style).unwrap_err().to_string(),
                expected
            );
            assert_eq!(
                save_session(&st, style)
                    .err()
                    .expect("save must fail")
                    .to_string(),
                expected
            );
            assert!(path.is_dir());
        }
        st.messages[0].attachments = vec![png(2, "blocked.png")];
        let blobs = crate::attachment_store::blob_dir(&path);
        std::fs::write(&blobs, "blocked").unwrap();
        let session = Session::new(st.clone());
        for style in [true, false] {
            let expected = format!("creating {}", hrdr_tools::display_path(&blobs, style));
            assert_eq!(
                session.save("write", style).unwrap_err().to_string(),
                expected
            );
            assert_eq!(
                session.save_to_path(&path, style).unwrap_err().to_string(),
                expected
            );
            assert_eq!(
                save_session(&st, style)
                    .err()
                    .expect("blob save must fail")
                    .to_string(),
                expected
            );
            assert_eq!(std::fs::read_to_string(&blobs).unwrap(), "blocked");
        }
    });
}

#[test]
fn session_write_path_style_preserves_payload_and_target() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join(r"raw\cwd").display().to_string();
        let st = state_with("identity", &cwd, vec![png(9, r"raw\image.png")]);
        let session = Session::new(st.clone());
        let refs = crate::attachment_store::attachment_refs(&st.messages);
        let expected = serde_json::to_value(session.body(session.created, refs.clone())).unwrap();
        let path = session_file_path(&cwd, "identity");
        let explicit = tmp.path().join(r"raw\child").join("snapshot.json");
        for style in [true, false] {
            assert_eq!(session.save("identity", style).unwrap(), path);
            session.save_to_path(&explicit, style).unwrap();
            for target in [&path, &explicit] {
                let actual: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(target).unwrap()).unwrap();
                assert_eq!(actual, expected);
                let loaded = Session::load_path(target, style).unwrap();
                assert_eq!(loaded.state.cwd, cwd);
                assert_eq!(
                    serde_json::to_value(&loaded.state.messages).unwrap(),
                    serde_json::to_value(&st.messages).unwrap()
                );
                assert_eq!(
                    rendered(&loaded.state.messages[0]),
                    rendered(&st.messages[0])
                );
                assert_eq!(
                    crate::attachment_store::attachment_refs(&loaded.state.messages),
                    refs
                );
            }
        }
    });
}

/// The whole point of the slice: bytes attached before a save are the same
/// bytes, rendering the same blocks, after a resume.
#[test]
fn attachments_survive_a_save_and_resume() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let pdf = Attachment::new(b"%PDF-1.7 body".to_vec(), MediaType::Pdf, "report.pdf").unwrap();
        let st = state_with("Chat", &cwd, vec![png(1, "shot.png"), pdf]);
        let before = rendered(&st.messages[0]);
        let raw: Vec<Vec<u8>> = st.messages[0]
            .attachments
            .iter()
            .map(|a| a.bytes().to_vec())
            .collect();

        Session::new(st).save("att", true).unwrap();
        let back = Session::load(&cwd, "att", true).unwrap();

        let m = &back.state.messages[0];
        assert!(back.state.attachment_losses.is_empty(), "nothing was lost");
        assert_eq!(m.attachments.len(), 2);
        assert_eq!(
            m.attachments
                .iter()
                .map(|a| a.bytes().to_vec())
                .collect::<Vec<_>>(),
            raw,
            "the bytes come back identical"
        );
        assert_eq!(
            m.attachments
                .iter()
                .map(|a| a.media_type())
                .collect::<Vec<_>>(),
            vec![MediaType::Png, MediaType::Pdf],
        );
        assert_eq!(
            m.attachments
                .iter()
                .map(|a| a.filename())
                .collect::<Vec<_>>(),
            vec!["shot.png", "report.pdf"],
        );
        assert_eq!(rendered(m), before, "every dialect renders it as before");
        // And the text is untouched — nothing was lost, so nothing is annotated.
        assert_eq!(m.content.as_deref(), Some("hi"));
        assert_eq!(blobs_in(&cwd).len(), 2, "one blob per distinct attachment");
    });
}

/// Content addressing: the same image on two messages is one file, and both
/// messages get it back.
#[test]
fn one_image_on_two_messages_is_stored_once() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut st = state_with("Chat", &cwd, vec![png(7, "first.png")]);
        // A second user turn attaching byte-identical content under another name.
        let mut second = Message::user("again");
        second.attachments = vec![png(7, "second.png")];
        st.messages.push(second);

        Session::new(st).save("dup", true).unwrap();
        assert_eq!(blobs_in(&cwd).len(), 1, "identical bytes → one blob");

        let back = Session::load(&cwd, "dup", true).unwrap();
        assert!(back.state.attachment_losses.is_empty());
        let names: Vec<&str> = back
            .state
            .messages
            .iter()
            .flat_map(|m| m.attachments.iter().map(|a| a.filename()))
            .collect();
        assert_eq!(
            names,
            vec!["first.png", "second.png"],
            "both messages resolve the shared blob, each keeping its own name"
        );
        for m in &back.state.messages {
            assert_eq!(m.attachments[0].bytes(), &png_bytes(7, 64)[..]);
        }
    });
}

/// The regression that matters: a conversation with no attachments writes
/// exactly the file it wrote before the blob store existed — no extra key,
/// and no `blobs/` directory.
#[test]
fn a_session_without_attachments_writes_the_same_file() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let path = Session::new(state("Chat", &cwd))
            .save("plain", true)
            .unwrap();

        let json = std::fs::read_to_string(&path).unwrap();
        assert!(
            !json.contains("attachments"),
            "no attachment key is written: {json}"
        );
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "base_url",
                "created",
                "cwd",
                "goal",
                "messages",
                "model",
                "name",
                "named_by_user",
                "read_only",
                "todos",
                "updated",
                "usage",
                "version",
            ],
            "the on-disk shape is unchanged"
        );
        assert!(
            !crate::attachment_store::blob_dir(&path).exists(),
            "no blob directory is created for a session with nothing to store"
        );
    });
}

/// A blob deleted behind the session's back. The attachment is dropped — and
/// BOTH readers are told: the user, through the returned loss list (the TUI
/// prints one line per entry), and the model, through the message text, which
/// still carries the "--- Attached files ---" block naming the file.
#[test]
fn a_missing_blob_is_reported_not_swallowed() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut st = state_with("Chat", &cwd, vec![png(3, "gone.png")]);
        st.messages[0].content =
            Some("what is this\n\n--- Attached files ---\nImage 1: gone.png\n".into());
        let path = Session::new(st).save("lost", true).unwrap();

        // Delete the one blob, by name, exactly as a `rm` on the store would.
        let blobs = blobs_in(&cwd);
        assert_eq!(blobs.len(), 1);
        std::fs::remove_file(crate::attachment_store::blob_dir(&path).join(&blobs[0])).unwrap();

        let back = Session::load(&cwd, "lost", true).unwrap();
        let m = &back.state.messages[0];
        assert!(
            m.attachments.is_empty(),
            "the attachment is dropped, not resurrected empty"
        );
        assert_eq!(
            back.state.attachment_losses,
            vec![crate::AttachmentLoss {
                filename: "gone.png".into(),
                reason: crate::AttachmentLossReason::Missing,
            }],
            "the loss is surfaced for the user"
        );
        let text = m.content.as_deref().unwrap();
        assert!(
            text.contains("--- Attachments unavailable ---")
                && text.contains("gone.png: its stored copy is missing"),
            "the message itself stops claiming an image it no longer has: {text}"
        );

        // Saving again records no reference for it, so a second resume has
        // nothing left to lose and does not annotate the text twice.
        Session::new(back.state.clone()).save("lost", true).unwrap();
        let again = Session::load(&cwd, "lost", true).unwrap();
        assert!(again.state.attachment_losses.is_empty());
        assert_eq!(again.state.messages[0].content.as_deref(), Some(text));
    });
}

/// A blob whose bytes were corrupted is never handed to a model as an image:
/// the digest check catches it and it is reported like any other loss.
#[test]
fn a_corrupt_blob_is_never_rendered() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let path = Session::new(state_with("Chat", &cwd, vec![png(5, "bad.png")]))
            .save("corrupt", true)
            .unwrap();
        let name = blobs_in(&cwd).remove(0);
        // Still a valid PNG header, still the right length — only the checksum
        // can tell. Overwritten in place, as filesystem damage would.
        std::fs::write(
            crate::attachment_store::blob_dir(&path).join(&name),
            png_bytes(6, 64),
        )
        .unwrap();

        let back = Session::load(&cwd, "corrupt", true).unwrap();
        assert_eq!(
            back.state.attachment_losses,
            vec![crate::AttachmentLoss {
                filename: "bad.png".into(),
                reason: crate::AttachmentLossReason::Corrupt,
            }]
        );
        assert!(
            back.state.messages[0].attachments.is_empty(),
            "nothing to render, so nothing reaches a request body"
        );
        assert!(rendered(&back.state.messages[0]).is_empty());
    });
}

/// Retention's purge takes the purged session's blobs with it — but a blob
/// the surviving session also references is not the purged session's to
/// delete, and stays.
#[test]
fn purging_a_session_collects_only_its_own_blobs() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let month = 30 * 24 * 60 * 60;

        // Auto-named and old → purged. Holds a shared image and one of its own.
        let mut doomed = state_with("doomed", &cwd, vec![png(1, "shared.png")]);
        let mut only_mine = Message::user("mine");
        only_mine.attachments = vec![png(2, "only-mine.png")];
        doomed.messages.push(only_mine);
        save_aged_session(doomed, "doomed", month + 1000);

        // User-named → survives the purge (it is compressed instead), and
        // references the same image bytes as the doomed one.
        let mut keeper = state_with("keeper", &cwd, vec![png(1, "shared.png")]);
        keeper.named_by_user = true;
        save_aged_session(keeper, "keeper", month + 1000);

        let shared = crate::attachment_ref(&png(1, "x.png")).sha256;
        let orphan = crate::attachment_ref(&png(2, "x.png")).sha256;
        assert_eq!(blobs_in(&cwd), {
            let mut v = vec![shared.clone(), orphan.clone()];
            v.sort();
            v
        });

        // Age the blobs past the GC's grace window so the orphan is collected.
        let blob_dir = crate::attachment_store::blob_dir_in(&session_dir(&cwd));
        age_file(&blob_dir.join(&shared), month + 1000);
        age_file(&blob_dir.join(&orphan), month + 1000);

        sweep_sessions(Some(7 * 24 * 60 * 60), Some(month));

        assert!(
            !session_file_path(&cwd, "doomed").exists(),
            "the auto-named session was purged"
        );
        assert_eq!(
            blobs_in(&cwd),
            vec![shared.clone()],
            "the purged session's own blob is collected; the shared one is not"
        );
        // And the survivor still resolves it.
        let kept = Session::load(&cwd, "keeper", true).unwrap();
        assert!(kept.state.attachment_losses.is_empty());
        assert_eq!(
            kept.state.messages[0].attachments[0].bytes(),
            &png_bytes(1, 64)[..],
            "the shared blob still serves the session that survived"
        );
    });
}

// ── attachments: the blob store's cross-process lock ──────────────────────

/// A contended lock must degrade, never abort: losing the user's attachment
/// (or their whole session file) would be far worse than the race the lock
/// closes. The save waits out its acquire budget, gives up, and writes.
#[test]
fn a_save_with_attachments_waits_for_the_lock_then_writes_anyway() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let dir = session_dir(&cwd);
        std::fs::create_dir_all(&dir).unwrap();
        let _held = crate::attachment_store::lock_blob_store(&dir).unwrap();

        let started = std::time::Instant::now();
        Session::new(state_with("Chat", &cwd, vec![png(1, "shot.png")]))
            .save("att", true)
            .unwrap();
        let elapsed = started.elapsed();

        // A timing assertion, and deliberately a loose one: an acquire that
        // never succeeds sleeps `LOCK_ACQUIRE_ATTEMPTS` × `LOCK_RETRY_DELAY`
        // (≈5s in `store_lock`) before giving up, while a save that never
        // tried for the lock returns in milliseconds. Two seconds sits far
        // from both ends, so neither a loaded runner (which only ever makes
        // the contended case slower) nor a fast one can cross it.
        assert!(
            elapsed >= std::time::Duration::from_secs(2),
            "the save contended for the blob lock, taking {elapsed:?}"
        );
        assert!(
            session_file_path(&cwd, "att").exists(),
            "the session file still landed"
        );
        assert_eq!(
            blobs_in(&cwd),
            vec![crate::attachment_ref(&png(1, "shot.png")).sha256],
            "and so did its blob"
        );
    });
}

/// The overwhelmingly common save — no attachments at all, once per tool
/// round — contributes nothing to the GC's mark set and must not pay for the
/// lock. Nothing in the filesystem can show a lock that was never taken, so
/// the observable is time: this save cannot have waited on the held lock.
#[test]
fn a_save_without_attachments_does_not_take_the_lock() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let dir = session_dir(&cwd);
        std::fs::create_dir_all(&dir).unwrap();
        let _held = crate::attachment_store::lock_blob_store(&dir).unwrap();

        let started = std::time::Instant::now();
        Session::new(state("Chat", &cwd))
            .save("plain", true)
            .unwrap();
        let elapsed = started.elapsed();

        // The same timing assertion from the other side (see the note there):
        // one second is a fifth of the ≈5s a contended acquire would burn, and
        // twenty times what writing a one-message session costs.
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "no lock was waited on, taking {elapsed:?}"
        );
        assert!(session_file_path(&cwd, "plain").exists());
    });
}

/// A sub-agent's snapshot goes through `save_to_path`, which owns a second
/// copy of the guard — and locks the store beside the file it is writing, not
/// the file itself. Same contract as `save`: it waits, then writes regardless.
#[test]
fn save_to_path_locks_the_blob_store_beside_the_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("subagents").join("child");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    let _held = crate::attachment_store::lock_blob_store(&dir).unwrap();

    let started = std::time::Instant::now();
    Session::new(state_with("Child", "/tmp", vec![png(3, "shot.png")]))
        .save_to_path(&path, true)
        .unwrap();
    let elapsed = started.elapsed();

    // Timing again, and for the same reason (see the note in
    // `a_save_with_attachments_waits_for_the_lock_then_writes_anyway`): it is
    // the only way to tell a lock that was taken from one that was not.
    assert!(
        elapsed >= std::time::Duration::from_secs(2),
        "it contended for the store beside the file, taking {elapsed:?}"
    );
    assert!(path.exists(), "the snapshot still landed");
    assert!(
        crate::attachment_store::blob_dir(&path)
            .join(crate::attachment_ref(&png(3, "shot.png")).sha256)
            .exists(),
        "and so did its blob"
    );
}

/// A session file the sweep cannot parse may reference anything, so the GC
/// refuses to run at all rather than guess.
#[test]
fn an_unreadable_session_stops_the_blob_gc() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let month = 30 * 24 * 60 * 60;
        save_aged_session(
            state_with("doomed", &cwd, vec![png(1, "a.png")]),
            "doomed",
            month + 1000,
        );
        let digest = crate::attachment_ref(&png(1, "a.png")).sha256;
        std::fs::write(session_dir(&cwd).join("broken.json"), "not valid json").unwrap();

        age_file(
            &crate::attachment_store::blob_dir_in(&session_dir(&cwd)).join(&digest),
            month + 1000,
        );

        sweep_sessions(None, Some(month));

        assert!(!session_file_path(&cwd, "doomed").exists(), "still purged");
        assert_eq!(
            blobs_in(&cwd),
            vec![digest],
            "the blob is kept: a session we cannot read might need it"
        );
    });
}

/// The main session jsonl has no `Record::Start` lines, so tail-first resume
/// used to fold the whole file. `Record::Steered` boundaries make it skip the
/// older turns, and the prefix read reassembles the rest.
#[test]
fn load_path_tail_first_skips_older_turns_on_main_jsonl() {
    use crate::transcript_log::{
        Record,
        TranscriptLog,
        read_transcript,
        read_transcript_prefix,
    };

    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let id = "tail-first-main";
        let json_path = session_file_path(&cwd, id);
        Session::new(state("Tail First", &cwd))
            .save(id, true)
            .unwrap();
        let jsonl = session_transcript_path(&cwd, id);
        let mut log = TranscriptLog::append(&jsonl).unwrap();
        for turn in 0..6u64 {
            log.write_stamped(
                &Record::Steered {
                    text: format!("prompt turn {turn}"),
                    attachments: Vec::new(),
                },
                crate::EventStamp {
                    seq: turn * 2 + 1,
                    at_ms: 1_700_000_000_000 + turn as i64 * 1_000,
                },
            );
            log.write_stamped(
                &Record::Text {
                    chunk: format!("reply turn {turn}"),
                },
                crate::EventStamp {
                    seq: turn * 2 + 2,
                    at_ms: 1_700_000_000_500 + turn as i64 * 1_000,
                },
            );
        }
        log.flush();
        drop(log);

        let file_len = std::fs::metadata(&jsonl).unwrap().len();
        let (session, backfill) = Session::load_path_tail_first(&json_path, true, 2).unwrap();
        let backfill = backfill.expect("older turns are skipped and backfilled");
        assert_eq!(backfill.path, jsonl);
        assert!(
            backfill.end_offset > 0 && backfill.end_offset < file_len,
            "end_offset {} should lie inside the {file_len}-byte file",
            backfill.end_offset
        );

        let mut expected = Vec::new();
        for turn in 4..6u64 {
            expected.push(EntryKind::User(format!("prompt turn {turn}")));
            expected.push(EntryKind::Assistant(format!("reply turn {turn}")));
        }
        assert_eq!(
            session
                .state
                .transcript
                .iter()
                .map(|e| e.kind.clone())
                .collect::<Vec<_>>(),
            expected,
            "only the newest 2 turns are folded"
        );

        let mut combined = read_transcript_prefix(&jsonl, backfill.end_offset).unwrap();
        combined.extend(session.state.transcript.iter().cloned());
        let full = read_transcript(&jsonl);
        let kinds = |entries: &[Entry]| -> Vec<EntryKind> {
            entries.iter().map(|e| e.kind.clone()).collect()
        };
        let stamps = |entries: &[Entry]| -> Vec<(Option<u64>, Option<i64>)> {
            entries.iter().map(|e| (e.seq, e.first_at_ms)).collect()
        };
        assert_eq!(kinds(&combined), kinds(&full));
        assert_eq!(stamps(&combined), stamps(&full));
    });
}

#[test]
fn saved_session_is_read_only_reads_plain_and_compressed_files_and_rejects_missing_or_unreadable() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join("cwd").display().to_string();
        let dir = session_dir(&cwd);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!saved_session_is_read_only(&cwd, "missing"));

        std::fs::write(
            dir.join("plain.json"),
            r#"{"version":2,"created":0,"updated":0,"read_only":true}"#,
        )
        .unwrap();
        assert!(saved_session_is_read_only(&cwd, "plain"));

        std::fs::write(
            dir.join("writable.json"),
            r#"{"version":2,"created":0,"updated":0,"read_only":false}"#,
        )
        .unwrap();
        assert!(!saved_session_is_read_only(&cwd, "writable"));

        let compressed = zstd::encode_all(
            br#"{"version":2,"created":0,"updated":0,"read_only":true}"#.as_slice(),
            3,
        )
        .unwrap();
        std::fs::write(dir.join("packed.json.zst"), compressed).unwrap();
        assert!(saved_session_is_read_only(&cwd, "packed"));

        std::fs::write(dir.join("invalid-utf8.json"), [0xff, 0xfe]).unwrap();
        assert!(!saved_session_is_read_only(&cwd, "invalid-utf8"));
        std::fs::write(dir.join("bad-zstd.json.zst"), b"not a zstd stream").unwrap();
        assert!(!saved_session_is_read_only(&cwd, "bad-zstd"));
    });
}

/// The rebirth continuation marker is a serde-defaulted one-shot field: a
/// normal save writes no key, an older file loads it as absent, a state with
/// the note round-trips it, and adopting the session consumes it.
#[test]
fn continuation_marker_is_optional_and_consumed_on_adoption() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();

    let mut st = state("rebirth", &cwd);
    let normal = serde_json::to_string(&st).unwrap();
    assert!(
        !normal.contains("continuation"),
        "a normal save writes no continuation key: {normal}"
    );

    st.continuation = Some("pick up the deploy".to_string());
    let with_note = serde_json::to_string(&st).unwrap();
    assert!(
        with_note.contains("\"continuation\":\"pick up the deploy\""),
        "the note is written when set: {with_note}"
    );
    let loaded: SessionState = serde_json::from_str(&with_note).unwrap();
    assert_eq!(loaded.continuation.as_deref(), Some("pick up the deploy"));
    let adopted = loaded.restored();
    assert_eq!(
        adopted.continuation, None,
        "adopting consumes the marker so it cannot replay"
    );

    let old: SessionState = serde_json::from_str(r#"{"model":"local://model"}"#).unwrap();
    assert_eq!(
        old.continuation, None,
        "an older file without the key loads as absent"
    );
}

// ── golden durable-format fixtures ───────────────────────────────────────

/// A session file in the shape hrdr writes today: one named, cleanly shut down
/// session with one user message and one delegated run whose transcript dir and
/// cwd are stored session-relative.
///
/// The pair with [`GOLDEN_LEGACY_SESSION`] is the durable format's record: the
/// two differ only in the run's two locations, so the writer is pinned byte for
/// byte and the shape written before runs stored session-relative paths stays
/// readable. A deliberate format change updates both files in the same change;
/// a change that edits one without noticing the other is what these tests catch.
const GOLDEN_SESSION: &str = include_str!("golden/session.json");

/// The same session as a build before runs stored session-relative paths wrote
/// it: `transcript_dir` absolute under the writer's sessions directory and
/// `cwd` absolute under the session's working directory.
const GOLDEN_LEGACY_SESSION: &str = include_str!("golden/legacy-session.json");

/// The fixture's bytes as a session file has them: every text file ends with a
/// newline, a session snapshot the writer produces does not.
fn golden_bytes(fixture: &'static str) -> &'static str {
    fixture
        .strip_suffix('\n')
        .expect("the golden fixture ends with a newline")
}

/// The current writer reproduces the golden file byte for byte, whether it
/// serializes a session or saves one through the store, and the golden file
/// loads back with the state it records.
#[test]
fn the_session_writer_writes_the_golden_file_byte_for_byte() {
    with_test_env(|_| {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::new(root.path());
        let golden = golden_bytes(GOLDEN_SESSION);
        let cwd = "/home/dev/project";
        let path = store.session_json(cwd, "sess-1");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, golden).unwrap();

        let session = Session::load_path(&path, true).expect("the golden file loads");
        assert_eq!(session.version, SESSION_VERSION);
        assert_eq!(session.created, 1_700_000_000);
        assert_eq!(session.updated, 1_700_000_600);
        assert_eq!(session.state.name, "Golden session");
        assert_eq!(session.state.cwd, cwd);
        assert_eq!(session.state.messages.len(), 1);
        let run = &session.state.subagent_runs[0];
        assert_eq!(run.transcript_stem, "003-explore");
        assert_eq!(
            run.transcript_dir,
            SessionRelativePath::subagent_dir("sess-1"),
            "the run's transcript directory is stored session-relative"
        );
        assert_eq!(run.cwd, SessionRelativePath::parse("src").unwrap());
        assert_eq!(
            run.legacy_paths,
            LegacyRunPaths::default(),
            "nothing in the current shape is a legacy location"
        );

        assert_eq!(
            serde_json::to_string(&session).unwrap(),
            golden,
            "a loaded session serializes to the same bytes"
        );
        session
            .save_in(&store, "sess-1", true)
            .expect("the store saves the session");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            golden,
            "the store's writer writes the golden bytes"
        );
    });
}

/// A session file written before runs stored session-relative paths still
/// loads: its absolute locations are migrated relative to the session that
/// owns them, and saving it back writes exactly the current golden bytes — no
/// location of the writing machine survives.
#[test]
fn the_legacy_session_golden_file_loads_and_migrates_its_run_paths() {
    let legacy = golden_bytes(GOLDEN_LEGACY_SESSION);
    assert!(
        legacy.contains(r#""transcript_dir":"/home/dev/.local/share/hrdr/sessions/"#),
        "the fixture carries the absolute transcript directory an old writer stored"
    );
    assert!(
        legacy.contains(r#""cwd":"/home/dev/project/src""#),
        "the fixture carries the absolute cwd an old writer stored"
    );

    let tmp = tempfile::tempdir().unwrap();
    // The file's stem is the session id the migration falls back to.
    let path = tmp.path().join("sess-1.json");
    std::fs::write(&path, legacy).unwrap();

    let session = Session::load_path(&path, true).expect("the legacy file still loads");
    let run = &session.state.subagent_runs[0];
    assert_eq!(
        run.transcript_dir,
        SessionRelativePath::subagent_dir("sess-1"),
        "a legacy transcript dir outside this session's tree lands in its own sub-agent dir"
    );
    assert_eq!(
        run.cwd,
        SessionRelativePath::parse("src").unwrap(),
        "a legacy cwd under the session's working directory keeps its suffix"
    );
    assert_eq!(
        run.legacy_paths,
        LegacyRunPaths::default(),
        "the read consumed both legacy locations"
    );
    assert_eq!(
        serde_json::to_string(&session).unwrap(),
        golden_bytes(GOLDEN_SESSION),
        "the migrated session is exactly a file the current writer produces"
    );
}
