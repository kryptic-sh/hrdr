use super::super::lock::STALE_LOCK_AGE_SECS;
use super::super::tests::{
    age_file,
    save_aged_session,
    state,
    with_test_env,
};
use super::super::*;
use super::*;
use std::collections::HashSet;
use std::time::SystemTime;

// ── retention: compress / purge sweep ─────────────────────────────────────

#[test]
fn compress_then_load_round_trips_and_preserves_mtime() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut st = state("Chat", &cwd);
        st.named_by_user = true;
        Session::new(st).save("rt", true).unwrap();
        let json = session_file_path(&cwd, "rt");
        age_file(&json, 100_000);
        let before = std::fs::metadata(&json).unwrap().modified().unwrap();

        compress_session_file(&json).unwrap();

        let zst = json.with_extension("json.zst");
        assert!(!json.exists(), "plaintext removed");
        assert!(zst.exists(), "compressed written");
        let after = std::fs::metadata(&zst).unwrap().modified().unwrap();
        assert_eq!(
            before
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            after
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            "compression preserves mtime (the purge clock)"
        );
        // Decodes transparently; id is derived without the `.json.zst` tail.
        let loaded = Session::load_path(&zst, true).unwrap();
        assert_eq!(loaded.state.name, "Chat");
        assert!(loaded.state.named_by_user);
        assert_eq!(loaded.state.id.as_deref(), Some("rt"));
    });
}

#[test]
fn sweep_compresses_idle_and_purges_old_auto_named() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let week = 7 * 24 * 60 * 60;
        let month = 30 * 24 * 60 * 60;

        // (a) auto-named, older than a month → purged.
        save_aged_session(state("old-auto", &cwd), "old-auto", month + 1000);
        // (b) user-named, older than a month → kept, but compressed.
        let mut named = state("kept", &cwd);
        named.named_by_user = true;
        save_aged_session(named, "old-named", month + 1000);
        // (c) auto-named, older than a week but not a month → compressed only.
        save_aged_session(state("weekish", &cwd), "weekish", week + 1000);
        // (d) fresh → untouched.
        Session::new(state("fresh", &cwd))
            .save("fresh", true)
            .unwrap();

        sweep_sessions(Some(week), Some(month));

        let p = |id: &str| session_file_path(&cwd, id);
        let z = |id: &str| p(id).with_extension("json.zst");
        assert!(
            !p("old-auto").exists() && !z("old-auto").exists(),
            "old auto-named session purged"
        );
        assert!(
            !p("old-named").exists() && z("old-named").exists(),
            "old user-named session kept but compressed"
        );
        assert!(
            !p("weekish").exists() && z("weekish").exists(),
            "week-old session compressed, not purged"
        );
        assert!(
            p("fresh").exists() && !z("fresh").exists(),
            "fresh session untouched"
        );
        assert_eq!(
            Session::load_path(&z("old-named"), true)
                .unwrap()
                .state
                .name,
            "kept"
        );
    });
}

#[test]
fn sweep_policy_purge_named_sessions_controls_user_named_purge() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let week = 7 * 24 * 60 * 60;
        let month = 30 * 24 * 60 * 60;

        let mut named_keep = state("named-keep", &cwd);
        named_keep.named_by_user = true;
        save_aged_session(named_keep, "named-keep", month + 1000);

        // purge_named_sessions: false → kept, but compressed.
        sweep_sessions_with_policy(&RetentionPolicy {
            session_compress_after: Some(week),
            session_purge_after: Some(month),
            subagent_compress_after: None,
            subagent_purge_after: None,
            purge_named_sessions: false,
            keep_recent: 0,
            command_purge_after: None,
        });

        let p = |id: &str| session_file_path(&cwd, id);
        let z = |id: &str| p(id).with_extension("json.zst");
        assert!(
            !p("named-keep").exists() && z("named-keep").exists(),
            "user-named session kept and compressed when purge_named_sessions is false"
        );

        // purge_named_sessions: true → expired user-named session is purged.
        sweep_sessions_with_policy(&RetentionPolicy {
            session_compress_after: Some(week),
            session_purge_after: Some(month),
            subagent_compress_after: None,
            subagent_purge_after: None,
            purge_named_sessions: true,
            keep_recent: 0,
            command_purge_after: None,
        });
        assert!(
            !p("named-keep").exists() && !z("named-keep").exists(),
            "user-named session purged when purge_named_sessions is true"
        );
    });
}

#[test]
fn sweep_policy_keep_recent_protects_across_cwds_and_still_compresses() {
    with_test_env(|tmp| {
        let cwd_a = tmp.path().join("proj-a").to_string_lossy().to_string();
        let cwd_b = tmp.path().join("proj-b").to_string_lossy().to_string();
        let week = 7 * 24 * 60 * 60;
        let month = 30 * 24 * 60 * 60;

        // Five expired sessions spread across two cwds, ordered newest to oldest:
        // s1 (month+100, cwd_a), s2 (month+200, cwd_b), s3 (month+300, cwd_a),
        // s4 (month+400, cwd_b), s5 (month+500, cwd_a).
        save_aged_session(state("s1", &cwd_a), "s1", month + 100);
        save_aged_session(state("s2", &cwd_b), "s2", month + 200);
        save_aged_session(state("s3", &cwd_a), "s3", month + 300);
        save_aged_session(state("s4", &cwd_b), "s4", month + 400);
        save_aged_session(state("s5", &cwd_a), "s5", month + 500);

        // keep_recent: 2 protects s1 and s2 globally, purges s3..s5, and
        // still compresses s1 and s2 since they are older than compress_after.
        sweep_sessions_with_policy(&RetentionPolicy {
            session_compress_after: Some(week),
            session_purge_after: Some(month),
            subagent_compress_after: None,
            subagent_purge_after: None,
            purge_named_sessions: false,
            keep_recent: 2,
            command_purge_after: None,
        });

        let p = |cwd: &str, id: &str| session_file_path(cwd, id);
        let z = |cwd: &str, id: &str| p(cwd, id).with_extension("json.zst");

        assert!(
            !p(&cwd_a, "s1").exists() && z(&cwd_a, "s1").exists(),
            "most recent session s1 protected from purge and compressed"
        );
        assert!(
            !p(&cwd_b, "s2").exists() && z(&cwd_b, "s2").exists(),
            "second most recent session s2 (different cwd) protected and compressed"
        );
        assert!(
            !p(&cwd_a, "s3").exists() && !z(&cwd_a, "s3").exists(),
            "s3 beyond keep_recent purged"
        );
        assert!(
            !p(&cwd_b, "s4").exists() && !z(&cwd_b, "s4").exists(),
            "s4 beyond keep_recent purged"
        );
        assert!(
            !p(&cwd_a, "s5").exists() && !z(&cwd_a, "s5").exists(),
            "s5 beyond keep_recent purged"
        );

        // keep_recent: 0 disables the floor and purges the remaining expired ones.
        sweep_sessions_with_policy(&RetentionPolicy {
            session_compress_after: Some(week),
            session_purge_after: Some(month),
            subagent_compress_after: None,
            subagent_purge_after: None,
            purge_named_sessions: false,
            keep_recent: 0,
            command_purge_after: None,
        });
        assert!(
            !p(&cwd_a, "s1").exists() && !z(&cwd_a, "s1").exists(),
            "s1 purged once keep_recent is 0"
        );
        assert!(
            !p(&cwd_b, "s2").exists() && !z(&cwd_b, "s2").exists(),
            "s2 purged once keep_recent is 0"
        );
    });
}

#[test]
fn sweep_policy_keep_recent_dedups_by_session_id_and_ignores_foreign_files() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let week = 7 * 24 * 60 * 60;
        let month = 30 * 24 * 60 * 60;

        // Three expired valid sessions: s1 (newest), s2, s3 (oldest).
        let s1_json = save_aged_session(state("s1", &cwd), "s1", month + 100);
        // Also place a stale compressed sibling for s1 so both `.json` and
        // `.json.zst` exist simultaneously — must count as ONE keep_recent slot.
        let s1_bytes = std::fs::read(&s1_json).unwrap();
        let s1_zst = s1_json.with_extension("json.zst");
        std::fs::write(&s1_zst, zstd::stream::encode_all(&s1_bytes[..], 3).unwrap()).unwrap();

        save_aged_session(state("s2", &cwd), "s2", month + 200);
        save_aged_session(state("s3", &cwd), "s3", month + 300);

        // A foreign/unsanitized `.json` file (uppercase stem fails
        // `id == sanitize_name(&id)`) with a brand-new `updated` timestamp
        // must NOT consume a `keep_recent` slot.
        let foreign = session_dir(&cwd).join("FOREIGN.json");
        let fresh_ts = hrdr_tools::unix_now();
        std::fs::write(
            &foreign,
            serde_json::to_string(&Session {
                version: SESSION_VERSION,
                created: fresh_ts,
                updated: fresh_ts,
                state: state("foreign", &cwd),
            })
            .unwrap(),
        )
        .unwrap();

        sweep_sessions_with_policy(&RetentionPolicy {
            session_compress_after: Some(week),
            session_purge_after: Some(month),
            subagent_compress_after: None,
            subagent_purge_after: None,
            purge_named_sessions: false,
            keep_recent: 2,
            command_purge_after: None,
        });

        let p = |id: &str| session_file_path(&cwd, id);
        let z = |id: &str| p(id).with_extension("json.zst");
        assert!(
            !p("s1").exists() && z("s1").exists(),
            "s1 protected across .json/.json.zst identity and compressed"
        );
        assert!(
            !p("s2").exists() && z("s2").exists(),
            "s2 protected (neither foreign file nor duplicate s1 files stole its slot)"
        );
        assert!(
            !p("s3").exists() && !z("s3").exists(),
            "s3 beyond keep_recent purged"
        );
        assert!(foreign.exists(), "foreign file left untouched");
    });
}

#[test]
fn save_drops_a_stale_compressed_copy() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut st = state("Chat", &cwd);
        st.named_by_user = true;
        Session::new(st.clone()).save("resume", true).unwrap();
        let json = session_file_path(&cwd, "resume");
        compress_session_file(&json).unwrap();
        assert!(json.with_extension("json.zst").exists());
        // Resuming then autosaving rewrites plaintext and drops the stale `.zst`.
        Session::new(st).save("resume", true).unwrap();
        assert!(json.exists(), "plaintext rewritten");
        assert!(
            !json.with_extension("json.zst").exists(),
            "stale compressed copy dropped"
        );
    });
}

#[test]
fn open_path_locks_a_compressed_session_under_its_real_id() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut st = state("Chat", &cwd);
        st.named_by_user = true;
        Session::new(st).save("resume", true).unwrap();
        let json = session_file_path(&cwd, "resume");
        compress_session_file(&json).unwrap();
        let zst = json.with_extension("json.zst");
        let dir = session_dir(&cwd);
        let (_, lock) = Session::open_path(&zst, true).unwrap();
        // The lock is keyed on the real id — the name every other actor uses —
        // not the file_stem of the compressed path.
        assert!(dir.join(".resume.open.lock").exists());
        assert!(!dir.join(".resume-json.open.lock").exists());
        // A second open of the same session now contends on the same name.
        assert!(matches!(
            Session::open_path(&zst, true),
            Err(OpenError::Busy { .. })
        ));
        drop(lock);
    });
}

#[test]
fn sweep_skips_a_session_held_by_a_live_lock() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let month = 30 * 24 * 60 * 60;
        let json = save_aged_session(state("busy", &cwd), "busy", month + 1000);
        // A live instance holds the open-lock; the sweep must not touch it.
        let _lock = acquire_open_lock(&session_dir(&cwd), "busy").unwrap();
        sweep_sessions(Some(month / 4), Some(month));
        assert!(json.exists(), "a busy session is skipped");
        assert!(!json.with_extension("json.zst").exists());
    });
}

#[test]
fn sweep_skips_a_session_file_whose_id_does_not_round_trip_through_sanitize() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let month = 30 * 24 * 60 * 60;
        // A fresh auto-named session sharing the directory, plus the
        // `subagents/` dir with a marker — the sibling data the escape would
        // wipe. The crafted file below is a zstd-compressed serialized aged
        // `Session` (`state("crafted", &cwd)`), so it parses as a valid
        // auto-named session past the purge threshold.
        Session::new(state("kept", &cwd))
            .save("kept", true)
            .unwrap();
        let dir = session_dir(&cwd);
        let subagents = dir.join("subagents");
        std::fs::create_dir_all(&subagents).unwrap();
        let marker = subagents.join("marker.txt");
        std::fs::write(&marker, "keep me").unwrap();

        // `..json.zst` reads back id `".."` (see `session_id_from_path`).
        // Without the round-trip guard the purge would delete derived data
        // via `subagents/..` — which resolves to the session dir itself and
        // wipes every session in this cwd. It must instead be skipped whole.
        let old_ts = hrdr_tools::unix_now().saturating_sub(month + 1000);
        let aged = Session {
            version: SESSION_VERSION,
            created: old_ts,
            updated: old_ts,
            state: state("crafted", &cwd),
        };
        let src = serde_json::to_vec(&aged).unwrap();
        let crafted = dir.join("..json.zst");
        std::fs::write(&crafted, zstd::encode_all(&src[..], 3).unwrap()).unwrap();

        sweep_sessions(Some(month / 4), Some(month));

        assert!(
            crafted.exists(),
            "the crafted file is skipped, never purged"
        );
        assert!(
            session_file_path(&cwd, "kept").exists(),
            "every real session file survives"
        );
        assert!(marker.exists(), "the subagents dir is not wiped");
    });
}

#[test]
fn sweep_purges_derived_data_beside_an_old_auto_named_session() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let month = 30 * 24 * 60 * 60;
        // A genuine hrdr-written session (sanitized id) old enough to purge,
        // with the sibling transcript and the subagents dir it owns — both
        // must go with it, so the round-trip guard is not too broad.
        save_aged_session(state("gone", &cwd), "gone", month + 1000);
        let transcript = session_transcript_path(&cwd, "gone");
        std::fs::write(&transcript, "transcript").unwrap();
        let sub = child_transcript_dir(&cwd, "gone");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("sub.jsonl"), "sub").unwrap();

        sweep_sessions(Some(month / 4), Some(month));

        assert!(
            !session_file_path(&cwd, "gone").exists(),
            "old auto-named session purged"
        );
        assert!(!transcript.exists(), "sibling jsonl purged with it");
        assert!(!sub.exists(), "subagents dir purged with it");
    });
}

#[test]
fn sweep_acts_on_old_stored_updated_even_with_fresh_mtime() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let week = 7 * 24 * 60 * 60;
        let month = 30 * 24 * 60 * 60;

        // Both files are freshly written (fresh mtime), but their stored
        // `updated` timestamps are past the purge/compress thresholds.
        let doomed = save_aged_session(state("doomed", &cwd), "doomed", month + 1000);
        let idle = save_aged_session(state("idle", &cwd), "idle", week + 1000);

        sweep_sessions(Some(week), Some(month));

        assert!(
            !doomed.exists() && !doomed.with_extension("json.zst").exists(),
            "old stored `updated` is purged despite fresh mtime"
        );
        assert!(
            !idle.exists() && idle.with_extension("json.zst").exists(),
            "old stored `updated` is compressed despite fresh mtime"
        );
    });
}

#[test]
fn sweep_spares_fresh_stored_updated_even_with_old_mtime() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let week = 7 * 24 * 60 * 60;
        let month = 30 * 24 * 60 * 60;

        let path = Session::new(state("fresh-updated", &cwd))
            .save("fresh-updated", true)
            .unwrap();
        age_file(&path, month + 1000);

        sweep_sessions(Some(week), Some(month));

        assert!(
            path.exists(),
            "fresh stored `updated` is never purged despite old mtime"
        );
        assert!(
            !path.with_extension("json.zst").exists(),
            "fresh stored `updated` is never compressed despite old mtime"
        );
    });
}

#[test]
fn sweep_skips_sessions_with_missing_or_zero_updated() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let week = 7 * 24 * 60 * 60;
        let month = 30 * 24 * 60 * 60;
        let dir = session_dir(&cwd);
        std::fs::create_dir_all(&dir).unwrap();

        // Explicit `updated: 0`.
        let zero_path = dir.join("zero-updated.json");
        let zero_session = Session {
            version: SESSION_VERSION,
            created: 0,
            updated: 0,
            state: state("zero", &cwd),
        };
        std::fs::write(&zero_path, serde_json::to_string(&zero_session).unwrap()).unwrap();
        age_file(&zero_path, month + 1000);

        // Missing `updated` key altogether.
        let missing_path = dir.join("missing-updated.json");
        let mut val = serde_json::to_value(&zero_session).unwrap();
        val.as_object_mut().unwrap().remove("updated");
        std::fs::write(&missing_path, serde_json::to_string(&val).unwrap()).unwrap();
        age_file(&missing_path, month + 1000);

        sweep_sessions(Some(week), Some(month));

        assert!(
            zero_path.exists() && !zero_path.with_extension("json.zst").exists(),
            "zero `updated` is skipped rather than compressed or purged"
        );
        assert!(
            missing_path.exists() && !missing_path.with_extension("json.zst").exists(),
            "missing `updated` is skipped rather than compressed or purged"
        );
    });
}

#[test]
fn sweep_skips_pass_when_sweep_lock_is_held_by_live_owner() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let week = 7 * 24 * 60 * 60;
        let month = 30 * 24 * 60 * 60;

        let doomed = save_aged_session(state("doomed", &cwd), "doomed", month + 1000);
        let idle = save_aged_session(state("idle", &cwd), "idle", week + 1000);

        let base = sessions_dir();
        let held = acquire_sweep_lock(&base).expect("first sweep lock acquires");
        assert!(sweep_lock_path(&base).exists());

        // Second sweep pass skips immediately while the live lock is held.
        sweep_sessions(Some(week), Some(month));
        assert!(doomed.exists(), "held .sweep.lock skips purge");
        assert!(
            idle.exists() && !idle.with_extension("json.zst").exists(),
            "held .sweep.lock skips compression"
        );
        assert!(
            sweep_lock_path(&base).exists(),
            "skipped pass leaves live .sweep.lock intact"
        );

        // Once released, the next pass runs and cleans up its own lock.
        drop(held);
        assert!(!sweep_lock_path(&base).exists());
        sweep_sessions(Some(week), Some(month));
        assert!(!doomed.exists(), "purge runs once .sweep.lock is free");
        assert!(
            !idle.exists() && idle.with_extension("json.zst").exists(),
            "compression runs once .sweep.lock is free"
        );
        assert!(
            !sweep_lock_path(&base).exists(),
            "completed sweep removes .sweep.lock"
        );
    });
}

#[test]
fn sweep_reaps_stale_sweep_lock_and_cleans_up_on_completion() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let week = 7 * 24 * 60 * 60;
        let month = 30 * 24 * 60 * 60;

        // Dead PID + expired timestamp.
        let doomed = save_aged_session(state("doomed-dead", &cwd), "doomed-dead", month + 1000);
        let base = sessions_dir();
        let lock_path = sweep_lock_path(&base);
        let old_ts = hrdr_tools::unix_now().saturating_sub(STALE_LOCK_AGE_SECS + 60);
        std::fs::write(&lock_path, format!("4294967294 {old_ts}")).unwrap();

        sweep_sessions(Some(week), Some(month));
        assert!(!doomed.exists(), "stale dead-PID .sweep.lock was reaped");
        assert!(
            !lock_path.exists(),
            ".sweep.lock removed after sweep completion"
        );

        // Unparseable lock aged past STALE_LOCK_AGE_SECS.
        let doomed2 = save_aged_session(
            state("doomed-corrupt", &cwd),
            "doomed-corrupt",
            month + 1000,
        );
        std::fs::write(&lock_path, "corrupt").unwrap();
        age_file(&lock_path, STALE_LOCK_AGE_SECS + 60);

        sweep_sessions(Some(week), Some(month));
        assert!(
            !doomed2.exists(),
            "expired unparseable .sweep.lock was reaped"
        );
        assert!(
            !lock_path.exists(),
            ".sweep.lock removed after sweep completion"
        );
    });
}

#[test]
fn sweep_compresses_loads_and_purges_main_session_jsonl() {
    use crate::transcript_log::{
        Record,
        TranscriptLog,
    };

    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let week = 7 * 24 * 60 * 60;
        let month = 30 * 24 * 60 * 60;

        // 1. Plaintext .json + .jsonl aged past compress_after: both compress.
        let json_path = save_aged_session(state("with-log", &cwd), "with-log", week + 600);
        let jsonl_path = session_transcript_path(&cwd, "with-log");
        let jsonl_zst = jsonl_path.with_extension("jsonl.zst");
        {
            let mut w = TranscriptLog::append(&jsonl_path).unwrap();
            w.write_stamped(
                &Record::Steered {
                    text: "hello from jsonl".into(),
                    attachments: Vec::new(),
                },
                crate::EventStamp {
                    seq: 1,
                    at_ms: 1_000,
                },
            );
            w.write_stamped(
                &Record::Text {
                    chunk: "reply from jsonl".into(),
                },
                crate::EventStamp {
                    seq: 2,
                    at_ms: 1_100,
                },
            );
        }

        // 2. Pre-compressed .json.zst with an uncompressed sibling .jsonl:
        //    sweep must still compress the sibling .jsonl.
        let pre_json = save_aged_session(state("pre-zst", &cwd), "pre-zst", week + 600);
        compress_session_file(&pre_json).unwrap();
        let pre_json_zst = pre_json.with_extension("json.zst");
        assert!(pre_json_zst.exists() && !pre_json.exists());
        let pre_jsonl = session_transcript_path(&cwd, "pre-zst");
        let pre_jsonl_zst = pre_jsonl.with_extension("jsonl.zst");
        {
            let mut w = TranscriptLog::append(&pre_jsonl).unwrap();
            w.write_stamped(
                &Record::Steered {
                    text: "pre-compressed session".into(),
                    attachments: Vec::new(),
                },
                crate::EventStamp {
                    seq: 1,
                    at_ms: 1_000,
                },
            );
        }

        sweep_sessions(Some(week), Some(month));

        let json_zst = json_path.with_extension("json.zst");
        assert!(!json_path.exists() && json_zst.exists());
        assert!(
            !jsonl_path.exists() && jsonl_zst.exists(),
            "main session .jsonl compressed alongside .json"
        );
        assert!(
            !pre_jsonl.exists() && pre_jsonl_zst.exists(),
            "uncompressed sibling .jsonl compressed even when .json.zst already existed"
        );

        // Session::load_path transparently loads the transcript from .jsonl.zst.
        let loaded = Session::load_path(&json_zst, true).unwrap();
        assert!(
            loaded
                .state
                .transcript
                .iter()
                .any(|e| matches!(&e.kind, crate::EntryKind::User(s) if s == "hello from jsonl")),
            "load_path restores transcript from .jsonl.zst: {:?}",
            loaded.state.transcript
        );
        assert!(
            loaded.state.transcript.iter().any(
                |e| matches!(&e.kind, crate::EntryKind::Assistant(s) if s == "reply from jsonl")
            ),
            "load_path restores assistant text from .jsonl.zst"
        );

        // Purge removes both .json.zst and .jsonl.zst.
        sweep_sessions(Some(week), Some(week));
        assert!(!json_zst.exists(), ".json.zst purged");
        assert!(!jsonl_zst.exists(), ".jsonl.zst purged alongside session");
        assert!(!pre_json_zst.exists(), "pre-zst .json.zst purged");
        assert!(!pre_jsonl_zst.exists(), "pre-zst .jsonl.zst purged");
    });
}

#[test]
fn ended_subagent_transcripts_wait_for_parent_open_lock_before_sweep() {
    use crate::transcript_log::{
        EndStatus,
        Record,
        TranscriptLog,
    };

    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let dir = session_dir(&cwd);
        let _ = save_aged_session(state("parent-live", &cwd), "parent-live", 60);
        let parent_lock = acquire_open_lock(&dir, "parent-live").unwrap();

        let sub_dir = dir.join("subagents").join("parent-live");
        let now = hrdr_tools::unix_now();
        let day = 24 * 60 * 60;
        let week = 7 * day;

        // Ended 2 days ago: past 24h compress, under 7d purge.
        {
            let mut t = TranscriptLog::create(&sub_dir, "000-compress-me").unwrap();
            t.write_framing(&Record::Start {
                model: "m".into(),
                label: "c".into(),
                prompt: "p".into(),
                ts: now.saturating_sub(2 * day + 100),
                attachments: Vec::new(),
            });
            t.write_framing(&Record::End {
                status: EndStatus::Ok,
                bytes: 0,
                ts: now.saturating_sub(2 * day),
            });
        }
        let comp_snap = sub_dir.join("000-compress-me.json");
        std::fs::write(&comp_snap, "{}").unwrap();
        // Ended 10 days ago (plaintext): past 7d purge, with sibling .json snapshot.
        {
            let mut t = TranscriptLog::create(&sub_dir, "001-purge-plain").unwrap();
            t.write_framing(&Record::Start {
                model: "m".into(),
                label: "p".into(),
                prompt: "p".into(),
                ts: now.saturating_sub(10 * day + 100),
                attachments: Vec::new(),
            });
            t.write_framing(&Record::End {
                status: EndStatus::Ok,
                bytes: 0,
                ts: now.saturating_sub(10 * day),
            });
        }
        let plain_snap = sub_dir.join("001-purge-plain.json");
        std::fs::write(&plain_snap, "{}").unwrap();
        // Ended 10 days ago (already compressed .jsonl.zst): past 7d purge,
        // with sibling .json snapshot.
        let old_zst_plain = sub_dir.join("002-purge-zst.jsonl");
        {
            let mut t = TranscriptLog::create(&sub_dir, "002-purge-zst").unwrap();
            t.write_framing(&Record::Start {
                model: "m".into(),
                label: "z".into(),
                prompt: "p".into(),
                ts: now.saturating_sub(10 * day + 100),
                attachments: Vec::new(),
            });
            t.write_framing(&Record::End {
                status: EndStatus::Ok,
                bytes: 0,
                ts: now.saturating_sub(10 * day),
            });
        }
        let old_zst = compress_file_zst(&old_zst_plain).unwrap();
        let zst_snap = sub_dir.join("002-purge-zst.json");
        std::fs::write(&zst_snap, "{}").unwrap();
        assert!(old_zst.exists());

        let policy = RetentionPolicy {
            session_compress_after: None,
            session_purge_after: None,
            subagent_compress_after: Some(day),
            subagent_purge_after: Some(week),
            purge_named_sessions: false,
            keep_recent: 0,
            command_purge_after: None,
        };

        // While the parent session's open-lock is held, ended sub-agent
        // transcripts are left untouched (a live parent may still retain
        // and steer them after Record::End).
        sweep_sessions_with_policy(&policy);

        let comp_plain = sub_dir.join("000-compress-me.jsonl");
        let comp_zst = sub_dir.join("000-compress-me.jsonl.zst");
        assert!(
            comp_plain.exists() && !comp_zst.exists() && comp_snap.exists(),
            "ended sub-agent transcript spared while parent lock is held"
        );
        assert!(
            sub_dir.join("001-purge-plain.jsonl").exists() && plain_snap.exists(),
            "ended plaintext sub-agent spared while parent lock is held"
        );
        assert!(
            old_zst.exists() && zst_snap.exists(),
            "ended .jsonl.zst sub-agent spared while parent lock is held"
        );

        // Once the parent session closes and releases its open-lock, the
        // next sweep compresses and purges expired transcripts as usual.
        drop(parent_lock);
        sweep_sessions_with_policy(&policy);

        assert!(
            !comp_plain.exists() && comp_zst.exists(),
            "ended sub-agent transcript compressed once parent lock is free"
        );
        assert!(
            comp_snap.exists(),
            "snapshot kept while transcript survives"
        );
        assert!(
            !sub_dir.join("001-purge-plain.jsonl").exists() && !plain_snap.exists(),
            "ended plaintext sub-agent and its sibling .json snapshot purged"
        );
        assert!(
            !old_zst.exists() && !zst_snap.exists(),
            "ended .jsonl.zst sub-agent and its sibling .json snapshot purged"
        );
        assert!(sub_dir.exists(), "dir kept while 000-compress-me remains");

        // Now purge the remaining compressed transcript too — its sibling
        // .json snapshot is purged and the empty dir is removed.
        sweep_sessions_with_policy(&RetentionPolicy {
            session_compress_after: None,
            session_purge_after: None,
            subagent_compress_after: Some(day),
            subagent_purge_after: Some(day),
            purge_named_sessions: false,
            keep_recent: 0,
            command_purge_after: None,
        });
        assert!(
            !comp_zst.exists() && !comp_snap.exists(),
            "remaining sub-agent transcript and sibling .json snapshot purged"
        );
        assert!(!sub_dir.exists(), "empty sub-agent dir cleaned up");
    });
}

/// A second hrdr process sweeping with an empty `keep` set cannot see the
/// live parent's in-memory retained stems, so the parent's open-lock must
/// protect ended, past-threshold sub-agent transcripts until the parent
/// session closes.
#[test]
fn a_peer_sweep_with_empty_keep_set_spares_ended_transcripts_of_an_open_session() {
    use crate::transcript_log::{
        EndStatus,
        Record,
        TranscriptLog,
    };

    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let dir = session_dir(&cwd);
        let sid = "parent-peer-open";
        let _ = save_aged_session(state(sid, &cwd), sid, 60);
        let parent_lock = acquire_open_lock(&dir, sid).unwrap();

        let sub_dir = dir.join("subagents").join(sid);
        let now = hrdr_tools::unix_now();
        let day = 24 * 60 * 60;
        let week = 7 * day;

        // Ended 2 days ago: past compress threshold, under purge threshold.
        {
            let mut t = TranscriptLog::create(&sub_dir, "000-retained-compress").unwrap();
            t.write_framing(&Record::Start {
                model: "m".into(),
                label: "c".into(),
                prompt: "p".into(),
                ts: now.saturating_sub(2 * day + 100),
                attachments: Vec::new(),
            });
            t.write_framing(&Record::End {
                status: EndStatus::Ok,
                bytes: 0,
                ts: now.saturating_sub(2 * day),
            });
        }
        let comp_plain = sub_dir.join("000-retained-compress.jsonl");
        let comp_zst = sub_dir.join("000-retained-compress.jsonl.zst");
        let comp_snap = sub_dir.join("000-retained-compress.json");
        std::fs::write(&comp_snap, "{}").unwrap();

        // Ended 10 days ago: past purge threshold.
        {
            let mut t = TranscriptLog::create(&sub_dir, "001-retained-purge").unwrap();
            t.write_framing(&Record::Start {
                model: "m".into(),
                label: "p".into(),
                prompt: "p".into(),
                ts: now.saturating_sub(10 * day + 100),
                attachments: Vec::new(),
            });
            t.write_framing(&Record::End {
                status: EndStatus::Ok,
                bytes: 0,
                ts: now.saturating_sub(10 * day),
            });
        }
        let purge_plain = sub_dir.join("001-retained-purge.jsonl");
        let purge_snap = sub_dir.join("001-retained-purge.json");
        std::fs::write(&purge_snap, "{}").unwrap();

        let policy = RetentionPolicy {
            session_compress_after: None,
            session_purge_after: None,
            subagent_compress_after: Some(day),
            subagent_purge_after: Some(week),
            purge_named_sessions: false,
            keep_recent: 0,
            command_purge_after: None,
        };
        let empty_keep = HashSet::new();

        // Peer sweep with empty `keep` while parent open-lock is held:
        // both ended transcripts and their snapshots must remain untouched.
        sweep_sessions_with_policy_keeping(&policy, &empty_keep);
        assert!(
            comp_plain.exists() && !comp_zst.exists() && comp_snap.exists(),
            "peer sweep leaves ended compress-eligible transcript and snapshot untouched while parent open-lock is held"
        );
        assert!(
            purge_plain.exists() && purge_snap.exists(),
            "peer sweep leaves ended purge-eligible transcript and snapshot untouched while parent open-lock is held"
        );

        // Drop the parent open-lock: the next sweep compresses/purges them.
        drop(parent_lock);
        sweep_sessions_with_policy_keeping(&policy, &empty_keep);
        assert!(
            !comp_plain.exists() && comp_zst.exists() && comp_snap.exists(),
            "compress-eligible transcript compressed once parent open-lock is released"
        );
        assert!(
            !purge_plain.exists() && !purge_snap.exists(),
            "purge-eligible transcript and sibling snapshot purged once parent open-lock is released"
        );
    });
}

#[test]
fn sweep_subagents_respects_parent_open_lock_for_interrupted_transcripts() {
    use crate::transcript_log::{
        Record,
        TranscriptLog,
    };

    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let dir = session_dir(&cwd);
        let _ = save_aged_session(state("parent-open", &cwd), "parent-open", 60);
        let parent_lock = acquire_open_lock(&dir, "parent-open").unwrap();

        let sub_dir = dir.join("subagents").join("parent-open");
        let now = hrdr_tools::unix_now();
        let day = 24 * 60 * 60;
        let week = 7 * day;

        // Interrupted (no End), 2 days old.
        {
            let mut t = TranscriptLog::create(&sub_dir, "000-inflight").unwrap();
            t.write_framing(&Record::Start {
                model: "m".into(),
                label: "i".into(),
                prompt: "p".into(),
                ts: now.saturating_sub(2 * day),
                attachments: Vec::new(),
            });
        }
        let inflight = sub_dir.join("000-inflight.jsonl");
        let inflight_zst = sub_dir.join("000-inflight.jsonl.zst");

        // While parent open-lock is held, interrupted transcript must be skipped.
        sweep_sessions_with_policy(&RetentionPolicy {
            session_compress_after: None,
            session_purge_after: None,
            subagent_compress_after: Some(day),
            subagent_purge_after: Some(week),
            purge_named_sessions: false,
            keep_recent: 0,
            command_purge_after: None,
        });
        assert!(
            inflight.exists() && !inflight_zst.exists(),
            "interrupted transcript spared while parent session is open"
        );

        // Once parent open-lock is released, it is compressed and then purgeable.
        drop(parent_lock);
        sweep_sessions_with_policy(&RetentionPolicy {
            session_compress_after: None,
            session_purge_after: None,
            subagent_compress_after: Some(day),
            subagent_purge_after: Some(week),
            purge_named_sessions: false,
            keep_recent: 0,
            command_purge_after: None,
        });
        assert!(
            !inflight.exists() && inflight_zst.exists(),
            "interrupted transcript compressed once parent lock is free"
        );

        sweep_sessions_with_policy(&RetentionPolicy {
            session_compress_after: None,
            session_purge_after: None,
            subagent_compress_after: Some(day),
            subagent_purge_after: Some(day),
            purge_named_sessions: false,
            keep_recent: 0,
            command_purge_after: None,
        });
        assert!(
            !inflight_zst.exists(),
            "interrupted transcript purged once parent lock is free"
        );
        assert!(!sub_dir.exists(), "empty dir removed after purge");
    });
}

/// A transcript whose run this process still holds is not the sweep's, even
/// with an `End` frame: a steered stretch appends after that frame, so
/// compressing it would unlink the plaintext the writer still holds — and the
/// stretch would be lost.
#[test]
fn a_retained_runs_transcript_is_not_compressed() {
    use crate::transcript_log::{
        EndStatus,
        Record,
        TranscriptLog,
    };

    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let dir = session_dir(&cwd);
        let sub_dir = dir.join("subagents").join("parent-retained");
        let now = hrdr_tools::unix_now();
        let day = 24 * 60 * 60;
        // Settled two days ago: past the 24 h compress threshold.
        {
            let mut t = TranscriptLog::create(&sub_dir, "000-held").unwrap();
            t.write_framing(&Record::Start {
                model: "m".into(),
                label: "c".into(),
                prompt: "p".into(),
                ts: now.saturating_sub(2 * day + 100),
                attachments: Vec::new(),
            });
            t.write_framing(&Record::End {
                status: EndStatus::Ok,
                bytes: 0,
                ts: now.saturating_sub(2 * day),
            });
        }
        let plain = sub_dir.join("000-held.jsonl");
        let compressed = sub_dir.join("000-held.jsonl.zst");
        let policy = RetentionPolicy {
            session_compress_after: None,
            session_purge_after: None,
            subagent_compress_after: Some(day),
            subagent_purge_after: Some(7 * day),
            purge_named_sessions: false,
            keep_recent: 0,
            command_purge_after: None,
        };
        let keep = HashSet::from([sub_dir.join("000-held")]);

        sweep_sessions_with_policy_keeping(&policy, &keep);
        assert!(
            plain.exists() && !compressed.exists(),
            "a held run's transcript keeps the plaintext its writer still holds"
        );

        // The same file with nothing held behind it: the sweep acts.
        sweep_sessions_with_policy(&policy);
        assert!(
            !plain.exists() && compressed.exists(),
            "with no run behind it the same transcript is compressed"
        );
    });
}

/// The purge side of the same guard: past `subagent_purge_after` the file and
/// its sibling snapshot stay while the process still holds the run, and go
/// once nothing does.
#[test]
fn a_retained_runs_transcript_is_not_purged() {
    use crate::transcript_log::{
        EndStatus,
        Record,
        TranscriptLog,
    };

    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let dir = session_dir(&cwd);
        let sub_dir = dir.join("subagents").join("parent-retained");
        let now = hrdr_tools::unix_now();
        let day = 24 * 60 * 60;
        // Settled ten days ago: past the 7 d purge threshold.
        {
            let mut t = TranscriptLog::create(&sub_dir, "000-held").unwrap();
            t.write_framing(&Record::Start {
                model: "m".into(),
                label: "c".into(),
                prompt: "p".into(),
                ts: now.saturating_sub(10 * day + 100),
                attachments: Vec::new(),
            });
            t.write_framing(&Record::End {
                status: EndStatus::Ok,
                bytes: 0,
                ts: now.saturating_sub(10 * day),
            });
        }
        let plain = sub_dir.join("000-held.jsonl");
        let snapshot = sub_dir.join("000-held.json");
        std::fs::write(&snapshot, "{}").unwrap();
        let policy = RetentionPolicy {
            session_compress_after: None,
            session_purge_after: None,
            subagent_compress_after: Some(day),
            subagent_purge_after: Some(7 * day),
            purge_named_sessions: false,
            keep_recent: 0,
            command_purge_after: None,
        };
        let keep = HashSet::from([sub_dir.join("000-held")]);

        sweep_sessions_with_policy_keeping(&policy, &keep);
        assert!(
            plain.exists() && snapshot.exists(),
            "a held run's transcript and its snapshot survive the purge window"
        );

        // Nothing holds it any more: the next pass purges both.
        sweep_sessions_with_policy(&policy);
        assert!(
            !plain.exists() && !snapshot.exists(),
            "with no run behind it the same transcript is purged"
        );
    });
}

/// The GC is exclusive. While a peer holds the store lock it may be mid-save
/// — writing a blob, not yet the session file that names it — so a mark set
/// built now can miss a live digest. The collection is skipped whole.
#[test]
fn the_blob_gc_skips_a_locked_store() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let blobs = crate::attachment_store::blob_dir_in(dir);
    std::fs::create_dir_all(&blobs).unwrap();
    let orphan = "a".repeat(64);
    std::fs::write(blobs.join(&orphan), b"x").unwrap();
    // Far past the sweep's grace window, so the lock is the only thing that
    // can spare it — and a lock is what a live peer holds.
    age_file(&blobs.join(&orphan), 30 * 24 * 60 * 60);

    let held = crate::attachment_store::lock_blob_store(dir).unwrap();
    collect_blob_garbage(dir);
    assert!(
        blobs.join(&orphan).exists(),
        "no sweeping while the store is locked"
    );

    // …and the same call collects it once the store is free, so the test
    // above is passing on the lock and not on a sweep that never works.
    drop(held);
    collect_blob_garbage(dir);
    assert!(
        !blobs.join(&orphan).exists(),
        "an unlocked store is collected as before"
    );
}

/// A sub-agent transcript written before interaction timestamps existed: a
/// `Start`/`End` pair carrying no `ts`.
fn legacy_transcript_text() -> &'static str {
    "{\"t\":\"start\",\"model\":\"m\",\"label\":\"l\",\"prompt\":\"p\"}\n\
     {\"t\":\"end\",\"status\":\"ok\",\"bytes\":0}\n"
}

/// A legacy transcript records no `ts`, so its age comes from the sibling
/// snapshot's `updated` — the sweep must act on it instead of skipping it
/// forever. A transcript that does carry `ts` still ages by that, whatever the
/// snapshot says.
#[test]
fn a_timestampless_subagent_transcript_ages_by_its_snapshot() {
    use crate::transcript_log::{
        EndStatus,
        Record,
        TranscriptLog,
    };

    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let dir = session_dir(&cwd);
        let sub_dir = dir.join("subagents").join("legacy-parent");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let now = hrdr_tools::unix_now();
        let day = 24 * 60 * 60;
        let week = 7 * day;

        // (a) Snapshot settled two days ago: past the compress threshold only.
        let comp = sub_dir.join("000-legacy-compress.jsonl");
        std::fs::write(&comp, legacy_transcript_text()).unwrap();
        let comp_snap = sub_dir.join("000-legacy-compress.json");
        std::fs::write(&comp_snap, format!("{{\"updated\":{}}}", now - 2 * day)).unwrap();
        // (b) Snapshot settled ten days ago: past the purge threshold.
        let purge = sub_dir.join("001-legacy-purge.jsonl");
        std::fs::write(&purge, legacy_transcript_text()).unwrap();
        let purge_snap = sub_dir.join("001-legacy-purge.json");
        std::fs::write(&purge_snap, format!("{{\"updated\":{}}}", now - 10 * day)).unwrap();
        // (c) Snapshot settled just now: under every threshold, left alone.
        let fresh = sub_dir.join("002-legacy-fresh.jsonl");
        std::fs::write(&fresh, legacy_transcript_text()).unwrap();
        let fresh_snap = sub_dir.join("002-legacy-fresh.json");
        std::fs::write(&fresh_snap, format!("{{\"updated\":{now}}}")).unwrap();
        // (d) Already-compressed transcript and snapshot, ten days old.
        let zst_plain = sub_dir.join("003-legacy-zst.jsonl");
        std::fs::write(&zst_plain, legacy_transcript_text()).unwrap();
        let zst_transcript = compress_file_zst(&zst_plain).unwrap();
        let zst_snap_plain = sub_dir.join("003-legacy-zst.json");
        std::fs::write(
            &zst_snap_plain,
            format!("{{\"updated\":{}}}", now - 10 * day),
        )
        .unwrap();
        let zst_snap = compress_file_zst(&zst_snap_plain).unwrap();
        // (e) A timestamped transcript settled two days ago whose snapshot was
        // updated just now: the stored `ts` wins over the snapshot.
        {
            let mut t = TranscriptLog::create(&sub_dir, "004-stamped").unwrap();
            t.write_framing(&Record::Start {
                model: "m".into(),
                label: "s".into(),
                prompt: "p".into(),
                ts: now.saturating_sub(2 * day + 100),
                attachments: Vec::new(),
            });
            t.write_framing(&Record::End {
                status: EndStatus::Ok,
                bytes: 0,
                ts: now.saturating_sub(2 * day),
            });
        }
        let stamped = sub_dir.join("004-stamped.jsonl");
        let stamped_snap = sub_dir.join("004-stamped.json");
        std::fs::write(&stamped_snap, format!("{{\"updated\":{now}}}")).unwrap();

        sweep_sessions_with_policy(&RetentionPolicy {
            session_compress_after: None,
            session_purge_after: None,
            subagent_compress_after: Some(day),
            subagent_purge_after: Some(week),
            purge_named_sessions: false,
            keep_recent: 0,
            command_purge_after: None,
        });

        let comp_zst = sub_dir.join("000-legacy-compress.jsonl.zst");
        assert!(
            !comp.exists() && comp_zst.exists() && comp_snap.exists(),
            "legacy transcript past compress_after, aged by its snapshot, is compressed"
        );
        assert!(
            !purge.exists() && !purge_snap.exists(),
            "legacy transcript past purge_after, aged by its snapshot, is purged with its snapshot"
        );
        assert!(
            fresh.exists() && !sub_dir.join("002-legacy-fresh.jsonl.zst").exists(),
            "legacy transcript with a fresh snapshot is left alone"
        );
        assert!(
            fresh_snap.exists(),
            "the fresh legacy transcript's snapshot is left alone too"
        );
        assert!(
            !zst_transcript.exists() && !zst_snap.exists(),
            "legacy .jsonl.zst transcript and its .json.zst snapshot past purge_after are purged"
        );
        assert!(
            !stamped.exists() && sub_dir.join("004-stamped.jsonl.zst").exists(),
            "a timestamped transcript still ages by its stored ts, not the snapshot"
        );
        assert!(
            stamped_snap.exists(),
            "the timestamped transcript's snapshot survives its compression"
        );
    });
}

/// With no snapshot to read a legacy transcript's age from, its own mtime is
/// the clock — including when the snapshot is present but unreadable.
#[test]
fn a_timestampless_subagent_transcript_without_a_snapshot_ages_by_its_mtime() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let dir = session_dir(&cwd);
        let sub_dir = dir.join("subagents").join("legacy-mtime-parent");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let day = 24 * 60 * 60;
        let week = 7 * day;

        // (a) No snapshot, mtime two days ago: past compress_after only.
        let comp = sub_dir.join("000-mtime-compress.jsonl");
        std::fs::write(&comp, legacy_transcript_text()).unwrap();
        age_file(&comp, 2 * day);
        // (b) Snapshot present but unreadable, mtime ten days ago.
        let purge = sub_dir.join("001-broken-snap.jsonl");
        std::fs::write(&purge, legacy_transcript_text()).unwrap();
        let purge_snap = sub_dir.join("001-broken-snap.json");
        std::fs::write(&purge_snap, "not a session snapshot").unwrap();
        age_file(&purge, 10 * day);
        // (c) No snapshot, fresh mtime: under every threshold.
        let fresh = sub_dir.join("002-mtime-fresh.jsonl");
        std::fs::write(&fresh, legacy_transcript_text()).unwrap();

        sweep_sessions_with_policy(&RetentionPolicy {
            session_compress_after: None,
            session_purge_after: None,
            subagent_compress_after: Some(day),
            subagent_purge_after: Some(week),
            purge_named_sessions: false,
            keep_recent: 0,
            command_purge_after: None,
        });

        assert!(
            !comp.exists() && sub_dir.join("000-mtime-compress.jsonl.zst").exists(),
            "legacy transcript with no snapshot is compressed on its mtime"
        );
        assert!(
            !purge.exists() && !purge_snap.exists(),
            "legacy transcript whose snapshot is unreadable is purged on its mtime"
        );
        assert!(
            fresh.exists() && !sub_dir.join("002-mtime-fresh.jsonl.zst").exists(),
            "a fresh legacy transcript is left alone"
        );
    });
}

/// A session snapshot written before `MessageOrigin` settled on its current
/// variants spells the origin with a name that no longer exists
/// (`"Steering"`, `"BackgroundResult"`). The sweep re-reads the session before
/// purging or compressing it, so a read that refused those names left the
/// snapshot and its plaintext `.jsonl` sitting there for good.
#[test]
fn an_unnamed_legacy_session_with_removed_origin_names_is_purged() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let now = hrdr_tools::unix_now();
        let day = 24 * 60 * 60;
        let week = 7 * day;
        let month = 30 * day;

        // Ten newer sessions fill `keep_recent`, so the legacy ones sit outside
        // the protection the policy computes.
        for i in 0..10 {
            let id = format!("recent-{i}");
            Session::new(state(&id, &cwd)).save(&id, true).unwrap();
        }

        // An old-format snapshot (pre-349feec origin names), unnamed, with a
        // plaintext transcript beside it.
        let write_legacy = |id: &str, age: u64| {
            let json_path = session_file_path(&cwd, id);
            let snapshot = serde_json::json!({
                "version": 2,
                "created": now.saturating_sub(age),
                "updated": now.saturating_sub(age),
                "name": "legacy",
                "named_by_user": false,
                "model": "local://model",
                "cwd": cwd,
                "messages": [
                    {"role": "user", "content": "steered mid-turn", "origin": "Steering"},
                    {"role": "user", "content": "bg report", "origin": "BackgroundResult"},
                ],
            });
            std::fs::write(&json_path, serde_json::to_string(&snapshot).unwrap()).unwrap();
            let jsonl_path = session_transcript_path(&cwd, id);
            std::fs::write(&jsonl_path, "{\"t\":\"steered\",\"text\":\"hi\"}\n").unwrap();
            (json_path, jsonl_path)
        };
        let (purge_json, purge_jsonl) = write_legacy("legacy-origin-purge", month + 10 * day);
        let (comp_json, comp_jsonl) = write_legacy("legacy-origin-compress", 10 * day);

        sweep_sessions_with_policy(&RetentionPolicy {
            session_compress_after: Some(week),
            session_purge_after: Some(month),
            subagent_compress_after: None,
            subagent_purge_after: None,
            purge_named_sessions: false,
            keep_recent: 10,
            command_purge_after: None,
        });

        assert!(
            !purge_json.exists() && !purge_jsonl.exists(),
            "legacy-origin unnamed session past purge_after is purged with its plaintext .jsonl"
        );
        assert!(
            !comp_json.exists() && comp_json.with_extension("json.zst").exists(),
            "legacy-origin session past compress_after only is compressed"
        );
        assert!(
            !comp_jsonl.exists() && comp_jsonl.with_extension("jsonl.zst").exists(),
            "legacy-origin session's plaintext .jsonl is compressed alongside its snapshot"
        );
    });
}

/// The legacy flat layout — snapshots and `subagents/` directly under the
/// sessions root — is no longer swept: retention visits the per-cwd session
/// directories only.
#[test]
fn sweep_leaves_the_legacy_flat_layout_alone() {
    use crate::transcript_log::{
        EndStatus,
        Record,
        TranscriptLog,
    };

    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let now = hrdr_tools::unix_now();
        let day = 24 * 60 * 60;
        let week = 7 * day;
        let month = 30 * day;
        let old = month + 10 * day;

        let write_run = |dir: &Path, stem: &str| {
            let mut t = TranscriptLog::create(dir, stem).unwrap();
            t.write_framing(&Record::Start {
                model: "m".into(),
                label: stem.into(),
                prompt: "p".into(),
                ts: now.saturating_sub(old),
                attachments: Vec::new(),
            });
            t.write_framing(&Record::End {
                status: EndStatus::Ok,
                bytes: 0,
                ts: now.saturating_sub(old),
            });
        };

        // Flat layout: an old snapshot at the root and an ended sub-agent
        // transcript under the root's own `subagents/`.
        let root = crate::sessions_dir();
        std::fs::create_dir_all(&root).unwrap();
        let flat = root.join("flat-old.json");
        let aged = Session {
            version: SESSION_VERSION,
            created: now.saturating_sub(old),
            updated: now.saturating_sub(old),
            state: state("flat-old", &cwd),
        };
        std::fs::write(&flat, serde_json::to_string(&aged).unwrap()).unwrap();
        let flat_sub = root.join("subagents").join("flat-old");
        write_run(&flat_sub, "000-flat-run");
        let flat_transcript = flat_sub.join("000-flat-run.jsonl");

        // The per-cwd layout, at the same ages: this is what the sweep does act
        // on, so an untouched flat file is the layout and not a sweep that never
        // ran.
        let cwd_session = save_aged_session(state("cwd-old", &cwd), "cwd-old", old);
        let cwd_sub = session_dir(&cwd).join("subagents").join("cwd-old");
        write_run(&cwd_sub, "000-run");
        let cwd_transcript = cwd_sub.join("000-run.jsonl");

        sweep_sessions_with_policy(&RetentionPolicy {
            session_compress_after: Some(week),
            session_purge_after: Some(month),
            subagent_compress_after: Some(week),
            subagent_purge_after: Some(month),
            purge_named_sessions: false,
            keep_recent: 0,
            command_purge_after: None,
        });

        assert!(
            !cwd_session.exists(),
            "the sweep ran: the per-cwd snapshot past purge_after is purged"
        );
        assert!(
            !cwd_transcript.exists(),
            "and its per-cwd sub-agent transcript with it"
        );
        assert!(
            flat.exists(),
            "a snapshot in the legacy flat layout is not swept"
        );
        assert!(
            flat_transcript.exists(),
            "nor is a sub-agent transcript under the root's own `subagents/`"
        );
    });
}
