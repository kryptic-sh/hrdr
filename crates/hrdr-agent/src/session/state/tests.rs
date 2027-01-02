use super::super::tests::{
    state,
    with_test_env,
};
use super::super::*;
use super::*;
use crate::Entry;
use crate::EntryKind;

/// A run recorded at spawn is still there after the session file is written
/// and read back — the pointer, not just a label, so a resume can find its
/// transcript.
#[test]
fn a_recorded_subagent_run_survives_a_save_and_load() {
    with_test_env(|_tmp| {
        let mut st = state("runs", "/home/me/proj");
        st.subagent_runs = vec![PersistedSubagentRun {
            spawn_bg_id: 2,
            label: "sub-task".into(),
            transcript_dir: SessionRelativePath::parse("subagents/abc").unwrap(),
            transcript_stem: "003-sub-task".into(),
            cwd: SessionRelativePath::default(),
            ..Default::default()
        }];
        Session::new(st.clone()).save("runs", true).unwrap();
        let loaded = Session::load_path(&session_dir("/home/me/proj").join("runs.json"), true)
            .expect("the session file loads");
        assert_eq!(
            loaded.state.subagent_runs, st.subagent_runs,
            "the run's pointer is in the file, not just in memory"
        );
    });
}

/// A run's profile is part of what was recorded — the switcher labels a
/// restored sub-agent's row with it — and it is written only when there is one:
/// a plain sub-agent's run carries no `profile` key, and a file written before
/// the field existed still reads, with the plain sub-agent's `None`.
#[test]
fn a_recorded_subagents_profile_survives_a_save_and_load() {
    with_test_env(|_tmp| {
        let mut st = state("runs", "/home/me/proj");
        st.subagent_runs = vec![PersistedSubagentRun {
            spawn_bg_id: 2,
            label: "audit the auth module".into(),
            profile: Some("explorer".into()),
            ..Default::default()
        }];
        Session::new(st.clone()).save("runs", true).unwrap();
        let loaded = Session::load_path(&session_dir("/home/me/proj").join("runs.json"), true)
            .expect("the session file loads");
        assert_eq!(
            loaded.state.subagent_runs[0].profile.as_deref(),
            Some("explorer")
        );

        // The same session without the field — a file written before it was
        // recorded — reads as a run with no profile.
        let mut value = serde_json::to_value(Session::new(st)).unwrap();
        value["subagent_runs"][0]
            .as_object_mut()
            .unwrap()
            .remove("profile")
            .expect("the field is in the file");
        let older = serde_json::from_value::<Session>(value).expect("an older file still loads");
        assert_eq!(older.state.subagent_runs[0].profile, None);

        // A run spawned with no profile writes no `profile` key at all, so a
        // plain sub-agent's record is byte-for-byte what it was before.
        let plain = SessionState {
            subagent_runs: vec![PersistedSubagentRun {
                spawn_bg_id: 3,
                label: "fix the build".into(),
                ..Default::default()
            }],
            ..state("runs", "/home/me/proj")
        };
        let value = serde_json::to_value(Session::new(plain)).unwrap();
        assert!(
            !value["subagent_runs"][0]
                .as_object()
                .unwrap()
                .contains_key("profile"),
            "a run with no profile carries no profile key: {}",
            value["subagent_runs"][0]
        );
    });
}

/// A run's transcript is resolved from its **dir + stem**, so a `.json` and the
/// `.json.zst` retention may have compressed it to both resolve, and a purged
/// one resolves to nothing rather than to a path that is not there.
#[test]
fn a_runs_transcript_resolves_plain_compressed_or_not_at_all() {
    with_test_env(|tmp| {
        let session_dir = tmp.path();
        let dir = session_dir.join("subagents/session-id");
        std::fs::create_dir_all(&dir).unwrap();
        let run = PersistedSubagentRun {
            transcript_dir: SessionRelativePath::parse("subagents/session-id").unwrap(),
            transcript_stem: "000-explore".into(),
            ..Default::default()
        };
        assert_eq!(
            run.resolve_transcript(session_dir),
            None,
            "nothing written yet"
        );

        let json = dir.join("000-explore.json");
        std::fs::write(&json, b"{}").unwrap();
        assert_eq!(run.resolve_transcript(session_dir), Some(json.clone()));

        // Retention compressed it: the plain file is gone, the `.zst` is it.
        let zst = dir.join("000-explore.json.zst");
        std::fs::write(&zst, b"not really zstd").unwrap();
        std::fs::remove_file(&json).unwrap();
        assert_eq!(
            run.resolve_transcript(session_dir),
            Some(zst),
            "a compressed transcript is still the run's transcript"
        );

        // Both gone: purged, and the row must say so rather than point at air.
        std::fs::remove_file(dir.join("000-explore.json.zst")).unwrap();
        assert_eq!(run.resolve_transcript(session_dir), None);
        assert!(
            matches!(run.load(session_dir, true), Ok(None)),
            "a purged run loads as gone, not as an error"
        );
    });
}

/// A run that crashed mid-run never wrote its `.json` — the snapshot is
/// saved only when a run settles — but its `.jsonl` is appended as it goes.
/// The restore folds that and shows what the run had emitted; "gone" is kept
/// for a run with neither file, and for a snapshot whose jsonl is missing and
/// whose folded transcript is empty.
#[test]
fn a_run_that_crashed_mid_run_restores_from_its_jsonl() {
    with_test_env(|tmp| {
        let session_dir = tmp.path();
        let dir = session_dir.join("subagents/session-id");
        std::fs::create_dir_all(&dir).unwrap();
        let run = PersistedSubagentRun {
            transcript_dir: SessionRelativePath::parse("subagents/session-id").unwrap(),
            transcript_stem: "000-explore".into(),
            ..Default::default()
        };
        assert!(
            matches!(run.load(session_dir, true), Ok(None)),
            "no file at all is gone, not an error"
        );

        // The crash trail: a start frame and one text record, and no snapshot.
        let jsonl = dir.join("000-explore.jsonl");
        let mut body = String::new();
        for record in [
            crate::transcript_log::Record::Start {
                model: "local://model".into(),
                label: "explorer".into(),
                prompt: "audit the auth module".into(),
                ts: 0,
                attachments: Vec::new(),
            },
            crate::transcript_log::Record::Text {
                chunk: "the token leak is in auth.rs:42".into(),
            },
        ] {
            body.push_str(&serde_json::to_string(&record).unwrap());
            body.push('\n');
        }
        std::fs::write(&jsonl, body).unwrap();

        let restored = run
            .load(session_dir, true)
            .expect("the jsonl reads")
            .expect("a crashed run keeps the history it emitted");
        assert!(
            restored.state.transcript.iter().any(|e| matches!(
                &e.kind,
                crate::EntryKind::Assistant(t) if t.contains("auth.rs:42")
            )),
            "the run's own output is shown: {:?}",
            restored.state.transcript
        );

        // A snapshot whose jsonl is gone and whose transcript is empty shows
        // nothing: that is gone, not an empty pane claiming a history.
        std::fs::remove_file(&jsonl).unwrap();
        Session::new(SessionState {
            name: "explorer".into(),
            ..Default::default()
        })
        .save_to_path(&dir.join("000-explore.json"), true)
        .unwrap();
        assert!(
            matches!(run.load(session_dir, true), Ok(None)),
            "a history-less snapshot is gone"
        );
    });
}

/// Async endpoint/catalog warnings are `Notice` entries, which `persisted()`
/// strips — so they never persist and cannot accrete a fresh copy across
/// save/resume cycles (the Task 6 diagnostics invariant).
#[test]
fn async_warning_notices_do_not_persist_or_accrete() {
    let t = crate::time_from_unix(1_700_000_000, jiff::Timestamp::now());
    let mut s = state("Chat", "/tmp/p");
    s.transcript = vec![
        Entry::at(EntryKind::User("hi".into()), t),
        Entry::at(
            EntryKind::Notice("Showing built-in ChatGPT models.".into()),
            t,
        ),
    ];
    // Save strips the async-warning Notice; the User entry is kept.
    let saved = s.persisted();
    let notices = |st: &SessionState| {
        st.transcript
            .iter()
            .filter(|e| matches!(e.kind, EntryKind::Notice(_)))
            .count()
    };
    assert_eq!(notices(&saved), 0, "async warnings are not persisted");
    assert_eq!(
        saved
            .transcript
            .iter()
            .filter(|e| matches!(e.kind, EntryKind::User(_)))
            .count(),
        1
    );
    // Resume restores `saved`; a fresh warning is added at runtime and it is
    // re-saved — still no accreted warnings.
    let mut resumed = saved.clone();
    resumed.transcript.push(Entry::at(
        EntryKind::Notice("Showing built-in ChatGPT models.".into()),
        t,
    ));
    assert_eq!(
        notices(&resumed.persisted()),
        0,
        "warnings do not accrete across resume cycles"
    );
}

/// A restored entry gets its render hash rebuilt. It is derived state, so it is
/// not persisted — and a zeroed one makes the renderer's cache key
/// `(index, content_hash, …)` degenerate: the content half becomes a constant
/// across the whole restored transcript, leaving only the index to tell two
/// entries apart. Any future path that shifts an index without clearing the cache
/// would then render one restored message as another.
#[test]
fn restoring_rebuilds_the_render_hashes() {
    let t = crate::time_from_unix(1_700_000_000, jiff::Timestamp::now());
    // As they arrive from serde: content present, hash zeroed.
    let mut first = Entry::at(EntryKind::User("first".into()), t);
    first.content_hash = 0;
    let mut second = Entry::at(EntryKind::User("second".into()), t);
    second.content_hash = 0;
    let raw = SessionState {
        transcript: vec![first, second],
        ..Default::default()
    };
    let st = raw.restored();
    assert!(
        st.transcript.iter().all(|e| e.content_hash != 0),
        "every restored entry carries its own hash again"
    );
    assert_ne!(
        st.transcript[0].content_hash, st.transcript[1].content_hash,
        "and different content still hashes differently — which is the whole \
         point of the cache key"
    );
    assert_eq!(
        st.transcript[0].content_hash,
        Entry::at(EntryKind::User("first".into()), t).content_hash,
        "a restored entry hashes exactly like a freshly built one"
    );
}

/// A tool call left running at save time is settled on restore — nothing can
/// finish it now, and a running block would spin its spinner forever.
#[test]
fn restoring_settles_an_unfinished_tool_call() {
    let running = Entry::tool_running("c1", "bash", "{}");
    let st = SessionState {
        transcript: vec![running],
        ..Default::default()
    }
    .restored();
    let EntryKind::Tool { ok, done, .. } = &st.transcript[0].kind else {
        panic!("not a tool");
    };
    assert!(*done && !*ok, "settled as finished-and-failed");
}

/// Only conversations with a user message are worth saving.
#[test]
fn is_saveable_requires_a_user_message() {
    assert!(!SessionState::default().is_saveable());
    let assistant_only = SessionState {
        messages: vec![Message::assistant("hi")],
        ..Default::default()
    };
    assert!(!assistant_only.is_saveable());
    assert!(state("x", "/tmp/x").is_saveable());
}

/// `sync_from` pulls in the agent-owned mirrors and derives a name when the
/// session hasn't got one yet, following the configured naming policy.
#[test]
fn sync_from_refreshes_the_agent_owned_mirrors() {
    // `Cwd` names after the working directory even when a user message exists.
    let mut st = SessionState::default();
    st.sync_from(
        vec![Message::user("first line")],
        vec![],
        None,
        "/tmp/p".into(),
        SessionNaming::Cwd,
        Some(PersistedAcpSession {
            provider: "agy".into(),
            session_id: "sess-1".into(),
            reported_cost: Default::default(),
        }),
    );
    assert_eq!(st.cwd, "/tmp/p");
    assert_eq!(st.messages.len(), 1);
    assert_eq!(st.name, "p", "Cwd names after the working directory");
    assert_eq!(
        st.acp_session,
        Some(PersistedAcpSession {
            provider: "agy".into(),
            session_id: "sess-1".into(),
            reported_cost: Default::default(),
        })
    );

    // `Msg` names from the first user turn.
    let mut st = SessionState::default();
    st.sync_from(
        vec![Message::user("first line")],
        vec![],
        None,
        "/tmp/p".into(),
        SessionNaming::Msg,
        None,
    );
    assert_eq!(
        st.name, "first line",
        "Msg names derived from the first user message"
    );

    // An existing name is never overwritten (a `/rename` must stick).
    st.name = "Kept".into();
    st.sync_from(
        vec![Message::user("other")],
        vec![],
        None,
        "/tmp/p".into(),
        SessionNaming::Msg,
        None,
    );
    assert_eq!(st.name, "Kept");

    // No conversation-derived name → the default is the cwd's basename.
    st.name = String::new();
    st.sync_from(
        vec![],
        vec![],
        None,
        "/tmp/my-proj".into(),
        SessionNaming::Msg,
        None,
    );
    assert_eq!(st.name, "my-proj", "default name is the cwd basename");

    // Both policies fall back to `untitled` for a bare root cwd.
    let mut st = SessionState::default();
    st.sync_from(
        vec![Message::user("first line")],
        vec![],
        None,
        "/".into(),
        SessionNaming::Cwd,
        None,
    );
    assert_eq!(st.name, "untitled", "Cwd with no basename");
    let mut st = SessionState::default();
    st.sync_from(vec![], vec![], None, "/".into(), SessionNaming::Msg, None);
    assert_eq!(st.name, "untitled", "Msg with no message and no basename");
}

#[test]
fn acp_session_binding_round_trips_and_is_omitted_when_none() {
    let without = SessionState::default();
    let json_without = serde_json::to_string(&Session::new(without)).unwrap();
    assert!(
        !json_without.contains("acp_session"),
        "acp_session must be omitted when None: {json_without}"
    );
    let parsed_without = serde_json::from_str::<Session>(&json_without).unwrap();
    assert_eq!(parsed_without.state.acp_session, None);

    let binding = PersistedAcpSession {
        provider: "agy".to_string(),
        session_id: "acp-sess-42".to_string(),
        reported_cost: Default::default(),
    };
    let with = SessionState {
        acp_session: Some(binding.clone()),
        ..Default::default()
    };
    let json_with = serde_json::to_string(&Session::new(with)).unwrap();
    assert!(
        json_with.contains("acp_session"),
        "acp_session must be serialized when Some: {json_with}"
    );
    let parsed_with = serde_json::from_str::<Session>(&json_with).unwrap();
    assert_eq!(parsed_with.state.acp_session, Some(binding));
}

#[cfg(test)]
mod roundtrip_audit {
    use super::*;

    /// The audit: a `SessionState` with every field populated, encoded to the
    /// session file's JSON and decoded back, must come out identical — except for
    /// the transcript, which is no longer embedded in the `.json` (it lives in the
    /// sibling `<id>.jsonl`; see `transcript_rebuilds_from_the_sibling_jsonl`).
    ///
    /// This is the load-bearing property of the design ("save is a serialize,
    /// load is an assignment"), so it gets an explicit test rather than trust.
    #[test]
    fn state_to_json_to_state_is_lossless_except_for_the_transcript() {
        let t = crate::time_from_unix(1_700_000_000, jiff::Timestamp::now());
        let mut assistant = Message::assistant("hello");
        assistant.reasoning_content = Some("secret thoughts".into());

        let state = SessionState {
            name: "Chat".into(),
            named_by_user: true, // round-trips through the file like any other field
            read_only: true,     // ditto — a revive reads the run's scope back off it
            jailed: true,        // ditto — a jailed conversation stays marked on resume
            id: Some("chat".into()), // NOT persisted: it is the file name
            profile: Some("explorer".into()), // round-trips as the profile name
            hub_id: None,        // persisted when set; this audit has no hub conversation
            model: "go://m".parse().unwrap(),
            base_url: "http://x/v1".into(),
            cwd: "/tmp/p".into(),
            messages: vec![Message::user("hi"), assistant],
            todos: vec![hrdr_tools::TodoItem {
                content: "task".into(),
                id: 0,
                status: "completed".into(),
                evidence: None,
                waits_on: None,
            }],
            goal: Some(hrdr_tools::Goal {
                content: "a goal".into(),
                status: hrdr_tools::GoalStatus::Paused,
            }),
            transcript: vec![
                Entry::at(EntryKind::Header, t),
                Entry::at(EntryKind::User("hi".into()), t),
                Entry::at(
                    EntryKind::Reasoning {
                        text: "thinking".into(),
                        took_ms: Some(900),
                    },
                    t,
                ),
                Entry::at(EntryKind::Assistant("hello".into()), t),
                Entry::at(
                    EntryKind::Tool {
                        id: "c1".into(),
                        name: "bash".into(),
                        args: "{}".into(),
                        result: "out".into(),
                        ok: true,
                        done: true, // NOT persisted: view state
                    },
                    t,
                ),
                Entry::at(EntryKind::System("note".into()), t),
                Entry::at(EntryKind::Stats("✓ 1 tok".into()), t),
                Entry::at(EntryKind::Diff("+added".into()), t),
            ],
            usage: SessionUsage {
                tokens_in: 10,
                tokens_out: 5,
                cost_usd: 0.25,
                cost_partial: false,
                last_prompt_tokens: Some(10),
                last_completion_tokens: Some(5),
                context_window: Some(1000),
                ..Default::default()
            },
            turn_in_progress: true,
            failed_turn: Some(crate::FailedTurn {
                error: "no connection".into(),
                failed_at_ms: 7,
                attempts: 2,
                next_try_at_ms: Some(9),
            }),
            active_background_tasks: vec![PersistedBackgroundTask {
                id: 3,
                kind: "command".into(),
                label: "ci".into(),
                command_type: Some("watch".into()),
                last_log: Some("make: *** [test] Error 1".into()),
                repeat: None,
            }],
            clean_shutdown: true,
            continuation: Some("continue the work".into()),
            // The durable pointer of a finished run: what a resume finds its
            // transcript and snapshot by.
            subagent_runs: vec![PersistedSubagentRun {
                spawn_bg_id: 4,
                label: "review the diff".into(),
                profile: None,
                transcript_dir: SessionRelativePath::parse("subagents/abc").unwrap(),
                transcript_stem: "007-review-the-diff".into(),
                model: "go://m".parse().unwrap(),
                base_url: "http://x/v1".into(),
                cwd: SessionRelativePath::default(),
                read_only: true,
                allowed_tools: Some(vec!["read".into(), "grep".into()]),
                sandbox: hrdr_tools::SandboxMode::Read,
                builtin_prisoner: Some(false),
                unix_style_paths: false,
                finished_at: Some(
                    std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
                ),
                released: true,
                legacy_paths: LegacyRunPaths::default(),
            }],
            // The id counter's high-water mark: a resume seeds above it.
            last_id: 41,
            // A question the user had not answered when the session was saved:
            // a resume puts it back in the queue with the id the model was told.
            pending_asks: vec![PersistedAsk {
                id: 17,
                question: "Which DB?".into(),
                options: vec!["SQLite".into(), "Postgres".into()],
            }],
            acp_session: Some(PersistedAcpSession {
                provider: "agy".into(),
                session_id: "sess-remote-1".into(),
                reported_cost: Default::default(),
            }),
            run: Some(crate::RunState {
                effort: Some("high".into()),
                temperature: Some(0.7),
                stop: vec!["END".into()],
                system_cache_split: Some(12),
                ..Default::default()
            }),
            // Both are per-load scratch, not conversation state: a save describes
            // the attachments on the messages, and a load fills these in.
            attachment_refs: Vec::new(),
            attachment_losses: Vec::new(),
        };

        let json = serde_json::to_string(&Session::new(state.clone())).unwrap();
        let back = serde_json::from_str::<Session>(&json).unwrap().state;

        // Everything the file carries comes back byte-identical.
        assert_eq!(back.name, state.name);
        assert_eq!(back.profile, state.profile);
        assert_eq!(back.model, state.model);
        assert_eq!(back.base_url, state.base_url);
        assert_eq!(back.cwd, state.cwd);
        assert_eq!(back.usage, state.usage);
        assert_eq!(back.turn_in_progress, state.turn_in_progress);
        assert_eq!(back.clean_shutdown, state.clean_shutdown);
        assert_eq!(
            back.continuation, state.continuation,
            "the one-shot continuation note round-trips when set"
        );
        assert_eq!(back.active_background_tasks, state.active_background_tasks);
        assert_eq!(
            back.subagent_runs, state.subagent_runs,
            "a finished run's pointer round-trips whole: stem, scope and end time"
        );
        assert_eq!(back.last_id, state.last_id);
        assert_eq!(
            back.pending_asks, state.pending_asks,
            "an unanswered question round-trips with its id, question and options"
        );
        assert_eq!(back.acp_session, state.acp_session);
        assert_eq!(back.run, state.run);
        assert_eq!(back.todos.len(), 1);
        assert_eq!(back.todos[0].content, "task");
        assert_eq!(
            back.goal, state.goal,
            "the one goal round-trips, status and all"
        );
        assert_eq!(back.messages.len(), 2);
        // The transcript is deliberately NOT in the `.json` any more — it is
        // written to the sibling jsonl and rebuilt on load. A bare `from_str`
        // (no sibling file) therefore yields an empty one.
        assert!(
            back.transcript.is_empty(),
            "transcript is not embedded in the .json"
        );
    }

    /// `released` is written only when true: an unreleased record's JSON has no
    /// `released` key, and a legacy session file without that key loads as
    /// unreleased.
    #[test]
    fn the_released_flag_is_omitted_when_false_and_defaults_false_when_absent() {
        let state = SessionState {
            model: "go://m".parse().unwrap(),
            subagent_runs: vec![PersistedSubagentRun {
                spawn_bg_id: 5,
                label: "sub-task".into(),
                transcript_dir: SessionRelativePath::parse("subagents/ab").unwrap(),
                transcript_stem: "005-sub-task".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let json = serde_json::to_string(&Session::new(state)).unwrap();
        assert!(
            !json.contains("\"released\""),
            "released: false is omitted from the file: {json}"
        );
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(
            !value["subagent_runs"][0]
                .as_object()
                .unwrap()
                .contains_key("released"),
            "the serialized run carries no released key: {json}"
        );
        let back: Session = serde_json::from_str(&json).unwrap();
        assert!(
            !back.state.subagent_runs[0].released,
            "a record without the key (legacy JSON) reads as unreleased"
        );
    }

    /// `pending_asks` is written only when a question is open: a session with
    /// none carries no `pending_asks` key, and one with an open question
    /// round-trips whole.
    #[test]
    fn pending_asks_is_omitted_when_empty_and_round_trips_when_open() {
        let state = SessionState {
            model: "go://m".parse().unwrap(),
            ..Default::default()
        };
        let json = serde_json::to_string(&Session::new(state)).unwrap();
        assert!(
            !json.contains("\"pending_asks\""),
            "a session with no open question writes no key: {json}"
        );

        let state = SessionState {
            model: "go://m".parse().unwrap(),
            pending_asks: vec![PersistedAsk {
                id: 17,
                question: "Which DB?".into(),
                options: vec!["SQLite".into(), "Postgres".into()],
            }],
            ..Default::default()
        };
        let json = serde_json::to_string(&Session::new(state.clone())).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value["pending_asks"][0]["question"], "Which DB?",
            "the question is written with its id: {json}"
        );
        assert!(
            value["pending_asks"][0]["options"].is_array(),
            "the options are written with it: {json}"
        );
        let back: Session = serde_json::from_str(&json).unwrap();
        assert_eq!(
            back.state.pending_asks, state.pending_asks,
            "an open question round-trips whole: {json}"
        );
    }

    /// A question with no options (the `ask` tool's model always gives some,
    /// but a file may hold none) writes no `options` key and loads back empty.
    #[test]
    fn a_saved_question_without_options_omits_the_key() {
        let state = SessionState {
            model: "go://m".parse().unwrap(),
            pending_asks: vec![PersistedAsk {
                id: 3,
                question: "Anything else?".into(),
                options: Vec::new(),
            }],
            ..Default::default()
        };
        let json = serde_json::to_string(&Session::new(state.clone())).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(
            !value["pending_asks"][0]
                .as_object()
                .unwrap()
                .contains_key("options"),
            "no options is no key: {json}"
        );
        let back: Session = serde_json::from_str(&json).unwrap();
        assert_eq!(back.state.pending_asks, state.pending_asks);
    }

    /// A file written before a session held one goal carries a `goals` list.
    /// It is not read: the file still loads, with no goal set.
    #[test]
    fn a_file_with_the_old_goals_list_loads_with_no_goal() {
        let json = r#"{"version":2,"created":0,"updated":0,"name":"old",
            "goals":[{"content":"ship","id":4,"status":"cancelled"}]}"#;
        let back = serde_json::from_str::<Session>(json).unwrap().state;
        assert_eq!(back.name, "old", "the rest of the file is read");
        assert_eq!(back.goal, None);
    }

    /// A file written before cron was removed carries a `crons` list. It is
    /// not read: the file still loads, its other fields come through, and the
    /// next save writes no `crons` key.
    #[test]
    fn a_file_with_the_old_crons_list_loads_and_drops_it() {
        let json = r#"{"version":2,"created":0,"updated":0,"name":"old",
            "crons":[{"id":1,"schedule":"*/30 * * * *","content":"check the CI"}],
            "todos":[{"content":"task","id":3,"status":"pending"}]}"#;
        let loaded = serde_json::from_str::<Session>(json).unwrap();
        assert_eq!(loaded.state.name, "old", "the rest of the file is read");
        assert_eq!(
            loaded.state.todos.len(),
            1,
            "a sibling list still loads beside the dropped one"
        );
        assert_eq!(loaded.state.todos[0].content, "task");
        let resaved = serde_json::to_string(&loaded).unwrap();
        assert!(
            !resaved.contains("crons"),
            "the dropped list is not written back: {resaved}"
        );
    }

    /// A resume seeds the session's id counter from this, so it must see the
    /// highest id of every kind the file carries — whichever kind holds it.
    #[test]
    fn the_highest_persisted_id_covers_every_kind_the_file_carries() {
        let todo = |id| hrdr_tools::TodoItem {
            content: "t".into(),
            id,
            status: "pending".into(),
            evidence: None,
            waits_on: None,
        };
        let base = || SessionState {
            last_id: 2,
            todos: vec![todo(3)],
            subagent_runs: vec![PersistedSubagentRun {
                spawn_bg_id: 6,
                ..Default::default()
            }],
            active_background_tasks: vec![PersistedBackgroundTask {
                id: 7,
                kind: "command".into(),
                label: "ci".into(),
                command_type: None,
                last_log: None,
                repeat: None,
            }],
            ..Default::default()
        };
        assert_eq!(base().highest_persisted_id(), 7, "a running task's id");
        let mut s = base();
        s.last_id = 90;
        assert_eq!(s.highest_persisted_id(), 90, "the saved counter");
        let mut s = base();
        s.todos.push(todo(91));
        assert_eq!(s.highest_persisted_id(), 91, "a todo's id");
        let mut s = base();
        s.subagent_runs[0].spawn_bg_id = 94;
        assert_eq!(s.highest_persisted_id(), 94, "a sub-agent run's id");
        let mut s = base();
        s.pending_asks.push(PersistedAsk {
            id: 95,
            question: String::new(),
            options: Vec::new(),
        });
        assert_eq!(
            s.highest_persisted_id(),
            95,
            "a question carried over from a previous run's queue"
        );
        assert_eq!(
            SessionState::default().highest_persisted_id(),
            0,
            "a file with no ids seeds nothing"
        );
    }

    /// The fields that deliberately do not survive a bare JSON round-trip, and
    /// why: the `id` (it is the file name) and the whole transcript (it lives in
    /// the sibling jsonl now).
    #[test]
    fn the_only_lossy_fields_are_the_intended_ones() {
        let t = crate::time_from_unix(1_700_000_000, jiff::Timestamp::now());
        let state = SessionState {
            id: Some("chat".into()),
            transcript: vec![Entry::at(
                EntryKind::Tool {
                    id: "c1".into(),
                    name: "bash".into(),
                    args: "{}".into(),
                    result: String::new(),
                    ok: true,
                    done: true,
                },
                t,
            )],
            ..Default::default()
        };
        let json = serde_json::to_string(&Session::new(state)).unwrap();
        let back = serde_json::from_str::<Session>(&json).unwrap().state;

        // `id` is the file's *name*, so it isn't stored inside it. `Session::load_path`
        // fills it from the path; a bare `from_str` leaves it None.
        assert_eq!(back.id, None, "id comes from the file name");
        let top: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(
            top.get("id").is_none(),
            "no session id key at the top level: {json}"
        );

        // The transcript key is absent from the serialized file entirely — it is
        // written incrementally to `<id>.jsonl`, not re-serialized here on every
        // save (the O(n²) this design removes).
        assert!(
            top.get("transcript").is_none(),
            "no transcript key in the .json: {json}"
        );
        assert!(back.transcript.is_empty(), "and none comes back from it");
    }

    /// A conversation with a saved hub id registers under it, whatever the
    /// file id says: the hub has known it by this id since connect.
    #[test]
    fn a_saved_hub_id_wins_over_the_file_id() {
        let mut st = SessionState {
            id: Some("chat".into()),
            hub_id: Some("new-0123456789abcdef0123456789abcdef".into()),
            ..Default::default()
        };
        assert_eq!(
            st.hub_registration_id(),
            "new-0123456789abcdef0123456789abcdef"
        );
    }

    /// A file written before the field has no hub id: the registration falls
    /// back to the file id the session has always had, and stays there.
    #[test]
    fn an_old_file_without_a_hub_id_registers_under_its_file_id() {
        let mut st = SessionState {
            id: Some("chat".into()),
            ..Default::default()
        };
        assert_eq!(st.hub_registration_id(), "chat");
        assert_eq!(st.hub_registration_id(), "chat");
        assert!(
            st.hub_id.is_none(),
            "the fallback never minted a field the file did not carry"
        );
    }

    /// A fresh conversation with neither id mints one random hub id and keeps
    /// it: the id its first prompt mints must not re-register it.
    #[test]
    fn a_fresh_conversation_mints_one_hub_id_and_keeps_it() {
        let mut st = SessionState::default();
        let first = st.hub_registration_id();
        assert!(
            first.starts_with("new-"),
            "minted, so it cannot collide with a file id: {first}"
        );
        assert_eq!(st.hub_registration_id(), first, "kept on later calls");
        st.id = Some("chat".into());
        assert_eq!(st.hub_registration_id(), first, "kept over the file id");
    }

    /// Two fresh conversations get different hub ids: `/clear` twice in one
    /// process must give two different ids, so no record is shared.
    #[test]
    fn two_fresh_conversations_mint_two_different_hub_ids() {
        let mut first = SessionState::default();
        let mut second = SessionState::default();
        assert_ne!(first.hub_registration_id(), second.hub_registration_id());
    }

    /// The hub id survives a save and a load: it is conversation state, like
    /// the rest of the file.
    #[test]
    fn a_saved_hub_id_round_trips_through_the_session_file() {
        with_test_env(|_tmp| {
            let mut st = state("hub", "/home/me/proj");
            st.hub_id = Some("new-0123456789abcdef0123456789abcdef".into());
            Session::new(st.clone()).save("hub", true).unwrap();
            let loaded = Session::load_path(&session_dir("/home/me/proj").join("hub.json"), true)
                .expect("the session file loads");
            assert_eq!(
                loaded.state.hub_id.as_deref(),
                Some("new-0123456789abcdef0123456789abcdef"),
                "the hub id is in the file"
            );
        });
    }

    /// The other half of the audit: the transcript round-trips through the sibling
    /// `<id>.jsonl`, folded back through the SAME reducer the live path uses, with
    /// tool args and results intact. This is what a resume actually rebuilds from.
    #[test]
    fn transcript_rebuilds_from_the_sibling_jsonl() {
        use crate::transcript_log::{
            Record,
            TranscriptLog,
        };
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            // Save the snapshot (messages + metadata, no transcript).
            let st = state("Jsonl Rebuild", &cwd);
            Session::new(st).save("jsonl-rebuild", true).unwrap();

            // Write the sibling transcript as the live path would: a user turn, a
            // reply, and a tool call with args + result.
            let path = session_transcript_path(&cwd, "jsonl-rebuild");
            let mut w = TranscriptLog::append(&path).unwrap();
            w.write_stamped(
                &Record::Steered {
                    text: "audit the config".into(),
                    attachments: Vec::new(),
                },
                crate::EventStamp {
                    seq: 1,
                    at_ms: 1_000,
                },
            );
            w.write_stamped(
                &Record::Text {
                    chunk: "on it".into(),
                },
                crate::EventStamp {
                    seq: 2,
                    at_ms: 1_100,
                },
            );
            w.write_stamped(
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
            w.write_stamped(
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
            drop(w);

            // Load rebuilds the transcript from that jsonl.
            let back = Session::load(&cwd, "jsonl-rebuild", true).unwrap().state;
            let kinds: Vec<&EntryKind> = back.transcript.iter().map(|e| &e.kind).collect();
            assert!(
                matches!(
                    kinds.as_slice(),
                    [EntryKind::User(u), EntryKind::Assistant(_), EntryKind::Tool { .. }]
                        if u == "audit the config"
                ),
                "folded from the jsonl in order: {kinds:?}"
            );
            let tool = back
                .transcript
                .iter()
                .find_map(|e| match &e.kind {
                    EntryKind::Tool { args, result, .. } => Some((args.clone(), result.clone())),
                    _ => None,
                })
                .expect("a folded tool entry");
            assert!(tool.0.contains("config.toml"), "tool args survive");
            assert!(tool.1.contains("8080"), "tool result survives");
        });
    }

    /// A session file must preserve the model's thinking, even though
    /// `Message`'s own `Serialize` (the OpenAI wire format) drops it.
    ///
    /// Regression: the session file reused that wire impl, so `reasoning_content`
    /// and `anthropic_thinking_blocks` were silently discarded. Losing the latter
    /// breaks a resumed Anthropic conversation whose last assistant turn has a
    /// pending `tool_use`: the API requires the signed thinking block on the
    /// follow-up turn, and it was gone.
    #[test]
    fn message_thinking_survives_the_file() {
        let block = serde_json::json!({
            "type": "thinking",
            "thinking": "step by step",
            "signature": "sig-abc",
        });
        let mut assistant = Message::assistant("hello");
        assistant.reasoning_content = Some("secret thoughts".into());
        assistant.anthropic_thinking_blocks = vec![block.clone()];

        let state = SessionState {
            messages: vec![Message::user("hi"), assistant],
            ..Default::default()
        };
        let json = serde_json::to_string(&Session::new(state)).unwrap();
        let back = serde_json::from_str::<Session>(&json).unwrap().state;

        assert_eq!(
            back.messages[1].reasoning_content.as_deref(),
            Some("secret thoughts"),
            "reasoning survives: {json}"
        );
        assert_eq!(
            back.messages[1].anthropic_thinking_blocks,
            vec![block],
            "the signed thinking block survives verbatim: {json}"
        );
        // Messages with no thinking don't grow empty keys.
        assert_eq!(back.messages[0].reasoning_content, None);
        assert!(back.messages[0].anthropic_thinking_blocks.is_empty());
        assert!(
            !json.contains("\"anthropic_thinking_blocks\":[]"),
            "no empty thinking arrays written: {json}"
        );
    }

    /// A resumed Codex/Responses conversation must keep its reasoning chain.
    ///
    /// The items are `skip_serializing` on the wire form (they are Responses-API
    /// objects, meaningless to every other endpoint), so the session file has to
    /// re-insert them exactly as it does the Anthropic thinking blocks. Without
    /// this the resume silently loses the chain: the model re-derives its whole
    /// plan, and pays output tokens to do it, on every tool round afterwards.
    #[test]
    fn responses_reasoning_items_survive_the_file() {
        let item = serde_json::json!({
            "type": "reasoning",
            "id": "rs_1",
            "summary": [{"type": "summary_text", "text": "plan"}],
            "encrypted_content": "ENC_ABC",
        });
        let mut assistant = Message::assistant("hello");
        assistant.responses_reasoning_items = vec![item.clone()];

        let state = SessionState {
            messages: vec![Message::user("hi"), assistant],
            ..Default::default()
        };
        let json = serde_json::to_string(&Session::new(state)).unwrap();
        let back = serde_json::from_str::<Session>(&json).unwrap().state;

        assert_eq!(
            back.messages[1].responses_reasoning_items,
            vec![item],
            "the encrypted reasoning item survives verbatim: {json}"
        );
        // Messages with no items don't grow empty keys.
        assert!(back.messages[0].responses_reasoning_items.is_empty());
        assert!(
            !json.contains("\"responses_reasoning_items\":[]"),
            "no empty reasoning-item arrays written: {json}"
        );
    }

    /// The same, through an actual file: save, load, and the encrypted reasoning
    /// item is still there to replay in the next Responses request.
    #[test]
    fn responses_reasoning_items_survive_a_real_save_and_load() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let item = serde_json::json!({
                "type": "reasoning", "id": "rs_1", "encrypted_content": "ENC_ABC",
            });
            let mut assistant = Message::assistant("hi");
            assistant.responses_reasoning_items = vec![item.clone()];

            let mut st = state("Reasoning", &cwd);
            st.messages.push(assistant);
            Session::new(st).save("reasoning", true).unwrap();

            let back = Session::load(&cwd, "reasoning", true).unwrap().state;
            assert_eq!(
                back.messages.last().unwrap().responses_reasoning_items,
                vec![item]
            );
        });
    }

    /// The same, through an actual file: save, load, and the signed thinking
    /// block is still there for the follow-up Anthropic turn.
    #[test]
    fn thinking_survives_a_real_save_and_load() {
        with_test_env(|_tmp| {
            let cwd = std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let block = serde_json::json!({"type": "thinking", "signature": "sig-1"});
            let mut assistant = Message::assistant("hi");
            assistant.anthropic_thinking_blocks = vec![block.clone()];

            let mut st = state("Thinking", &cwd);
            st.messages.push(assistant);
            Session::new(st).save("thinking", true).unwrap();

            let back = Session::load(&cwd, "thinking", true).unwrap().state;
            assert_eq!(
                back.messages.last().unwrap().anthropic_thinking_blocks,
                vec![block]
            );
        });
    }

    /// The wire invariant is untouched: `Message`'s own `Serialize` — what
    /// `ChatRequest` puts on the OpenAI wire — still drops every one of the
    /// reasoning fields. Only the session file's encoding adds them back.
    #[test]
    fn the_openai_wire_form_still_drops_thinking() {
        let mut assistant = Message::assistant("hello");
        assistant.reasoning_content = Some("secret thoughts".into());
        assistant.anthropic_thinking_blocks = vec![serde_json::json!({"type": "thinking"})];
        assistant.responses_reasoning_items =
            vec![serde_json::json!({"type": "reasoning", "encrypted_content": "ENC_ABC"})];

        let wire = serde_json::to_string(&assistant).unwrap();
        assert!(!wire.contains("secret thoughts"), "{wire}");
        assert!(!wire.contains("anthropic_thinking_blocks"), "{wire}");
        assert!(!wire.contains("reasoning_content"), "{wire}");
        assert!(!wire.contains("responses_reasoning_items"), "{wire}");
        assert!(!wire.contains("ENC_ABC"), "{wire}");
    }

    /// Origin markers survive a session-file round-trip, so real user turns stay
    /// distinguishable from injected context after a resume. The wire form
    /// (OpenAI request) must never carry the origin field.
    #[test]
    fn synthetic_origin_survives_session_file_and_is_absent_from_wire() {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();

        let nudge = Message {
            origin: crate::MessageOrigin::Nudge,
            ..Message::user("nudge")
        };
        let tool = Message {
            origin: crate::MessageOrigin::Tool,
            ..Message::user("bg result")
        };
        // A resumed session must still know its summary is a summary, or the
        // next compaction summarizes it again and the tail loses a real turn.
        let summary = Message {
            origin: crate::MessageOrigin::Summary(crate::CompactionReason::ContextOverflow),
            ..Message::user("summary of earlier conversation")
        };

        let st = SessionState {
            cwd: cwd.clone(),
            messages: vec![
                Message::user("real"),
                nudge.clone(),
                tool.clone(),
                summary.clone(),
            ],
            ..Default::default()
        };

        // — Wire form (Message's own Serialize) drops origin —
        for m in [&nudge, &tool, &summary] {
            let wire = serde_json::to_string(m).unwrap();
            assert!(
                !wire.contains("origin"),
                "origin must not appear on the wire: {wire}"
            );
        }

        // — Session file round-trip preserves origin —
        let json = serde_json::to_string(&Session::new(st)).unwrap();
        let back = serde_json::from_str::<Session>(&json).unwrap().state;

        assert_eq!(back.messages.len(), 4);
        assert_eq!(
            back.messages[0].origin,
            crate::MessageOrigin::User,
            "default-origin messages retain User"
        );
        assert_eq!(
            back.messages[1].origin,
            crate::MessageOrigin::Nudge,
            "Nudge origin survives session file"
        );
        assert_eq!(
            back.messages[2].origin,
            crate::MessageOrigin::Tool,
            "Tool origin survives session file"
        );
        assert_eq!(
            back.messages[3].origin,
            crate::MessageOrigin::Summary(crate::CompactionReason::ContextOverflow),
            "the Summary tag AND the reason it carries survive a session file"
        );

        // — Old session files (no origin field) default to User on read —
        let old = r#"{"version":2,"created":0,"updated":0,"cwd":"/tmp","messages":[{"role":"user","content":"legacy"}]}"#;
        let parsed: Session = serde_json::from_str(old).unwrap();
        assert_eq!(
            parsed.state.messages[0].origin,
            crate::MessageOrigin::User,
            "a message without an origin field defaults to User"
        );
    }

    /// Session files written before `MessageOrigin` settled on its current
    /// variants spell the origin with a name that no longer exists, and a
    /// resumed session still has to load them with the variant that replaced it.
    #[test]
    fn a_session_file_with_a_removed_origin_variant_loads_as_its_replacement() {
        let saved = serde_json::json!({
            "version": 2,
            "created": 1_700_000_000u64,
            "updated": 1_700_000_000u64,
            "cwd": "/tmp",
            "messages": [
                {"role": "user", "content": "steered mid-turn", "origin": "Steering"},
                {"role": "user", "content": "bg result", "origin": "BackgroundResult"},
            ],
        });

        let parsed: Session = serde_json::from_value(saved).unwrap();

        assert_eq!(parsed.state.messages.len(), 2);
        assert_eq!(
            parsed.state.messages[0].origin,
            crate::MessageOrigin::User,
            "a Steering message loads as User, the user talking"
        );
        assert_eq!(
            parsed.state.messages[1].origin,
            crate::MessageOrigin::Tool,
            "a BackgroundResult message loads as Tool, the product of a tool call"
        );
    }
}

/// The on-disk migration: an old session file is DATA, not a load failure —
/// every old shape the reader still maps opens without a word, while the v1
/// split `model`/`provider` identity is refused.
#[cfg(test)]
mod migration_tests {
    use super::*;

    /// A v1 file named the model and the provider in two separate keys. That
    /// shape is refused now: the identity is the single `model:
    /// provider://model` string.
    #[test]
    fn a_split_model_and_provider_session_file_is_refused() {
        let v1 = serde_json::json!({
            "version": 1,
            "created": 1_700_000_000u64,
            "updated": 1_700_000_000u64,
            "name": "old chat",
            "model": "deepseek/deepseek-chat",
            "provider": "openrouter",
            "base_url": "https://openrouter.ai/api/v1",
            "cwd": "/tmp/p",
        });
        let err = serde_json::from_value::<Session>(v1)
            .expect_err("the split v1 keys are refused")
            .to_string();
        assert!(err.contains("provider://model"), "{err}");
    }

    /// A session file written before sub-agent runs were persisted has no such
    /// key; it loads with none rather than failing, which is what keeps an old
    /// conversation openable.
    #[test]
    fn a_session_from_before_subagent_runs_existed_loads_with_none() {
        let old = serde_json::json!({
            "version": 2,
            "created": 1_700_000_000u64,
            "updated": 1_700_000_000u64,
            "name": "old chat",
            "model": "zen://kimi-k2",
            "cwd": "/tmp/p",
            "messages": [{"role": "user", "content": "hi"}],
        });
        let back: Session = serde_json::from_value(old).expect("an old session still loads");
        assert!(
            back.state.subagent_runs.is_empty(),
            "no runs were recorded, so none are invented"
        );
    }

    /// A file that still embeds a `transcript` list is read for nothing of it:
    /// the transcript comes from the sibling `.jsonl` alone.
    #[test]
    fn an_embedded_transcript_in_a_session_file_is_ignored() {
        let embedded = serde_json::json!({
            "version": 2,
            "created": 1_700_000_000u64,
            "updated": 1_700_000_000u64,
            "model": "zen://kimi-k2",
            "transcript": [
                {"kind": "user", "data": "embedded", "time": 1_700_000_000u64},
            ],
        });
        let back: Session = serde_json::from_value(embedded).expect("loads");
        assert!(
            back.state.transcript.is_empty(),
            "no transcript entry is read from the .json: {:?}",
            back.state.transcript
        );
    }

    /// A v2 file is just read: one key, one string, no migration at all.
    #[test]
    fn a_v2_session_round_trips_as_one_key() {
        let st = SessionState {
            model: "zen://kimi-k2".parse().unwrap(),
            messages: vec![Message::user("hi")],
            ..Default::default()
        };
        let json = serde_json::to_string(&Session::new(st)).unwrap();
        assert!(json.contains("\"model\":\"zen://kimi-k2\""), "{json}");
        let back: Session = serde_json::from_str(&json).unwrap();
        assert_eq!(back.state.model, "zen://kimi-k2".parse().unwrap());
        assert_eq!(back.version, SESSION_VERSION);
    }

    /// A present but malformed `model` field (e.g. `"://"` with an empty
    /// provider) is a load error — the file must be fixable by hand.
    #[test]
    fn malformed_present_model_identity_is_a_load_error() {
        let json = r#"{"version":2,"created":0,"updated":0,"model":"://","name":"bad"}"#;
        let err = serde_json::from_str::<Session>(json).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("expected") || msg.contains("Empty") || msg.contains("provider"),
            "error message about malformed model: {msg}"
        );
    }

    /// An absent `model` key reads as the default identity rather than an error.
    #[test]
    fn absent_model_field_gets_default_identity() {
        let json = r#"{"version":2,"created":0,"updated":0,"name":"no-model"}"#;
        let back: Session = serde_json::from_str(json).unwrap();
        assert_eq!(
            back.state.model.to_string(),
            crate::DEFAULT_MODEL_REF,
            "missing model gets the default"
        );
    }

    fn assistant_with_tool_call(id: &str, name: &str) -> Message {
        let mut msg = Message::assistant("");
        msg.content = None;
        msg.tool_calls = Some(vec![hrdr_llm::ToolCall {
            id: id.to_string(),
            kind: "function".to_string(),
            function: hrdr_llm::FunctionCall {
                name: name.to_string(),
                arguments: "{}".to_string(),
                parsed_arguments: None,
            },
        }]);
        msg
    }

    #[test]
    fn restored_with_turn_in_progress_repairs_dangling_tool_call_with_restart_reason() {
        let state = SessionState {
            messages: vec![
                Message::user("run the build"),
                assistant_with_tool_call("call-1", "shell"),
            ],
            transcript: vec![
                Entry::user("run the build"),
                Entry::tool_running("call-1", "shell", r#"{"command":"cargo build"}"#),
            ],
            turn_in_progress: true,
            ..Default::default()
        };

        let restored = state.restored();
        assert!(!restored.turn_in_progress, "flag cleared after restore");

        // Model sees RESTART_TOOL_RESULT on the repaired tool result (not bare `[interrupted]`).
        let tool_msg = restored
            .messages
            .iter()
            .find(|m| m.role == crate::MessageRole::Tool)
            .expect("dangling tool call repaired");
        assert_eq!(tool_msg.tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(tool_msg.content.as_deref(), Some(RESTART_TOOL_RESULT));

        // Transcript tool entry is settled with RESTART_TOOL_RESULT.
        let tool_entry = restored
            .transcript
            .iter()
            .find(|e| matches!(e.kind, crate::EntryKind::Tool { .. }))
            .expect("tool entry present");
        match &tool_entry.kind {
            crate::EntryKind::Tool {
                result, ok, done, ..
            } => {
                assert!(*done);
                assert!(!*ok);
                assert_eq!(result, RESTART_TOOL_RESULT);
            }
            other => panic!("expected Tool entry, got {other:?}"),
        }

        // No redundant extra notice since the tool call itself carries the restart cause.
        assert!(
            !restored
                .transcript
                .iter()
                .any(|e| matches!(e.kind, crate::EntryKind::Notice(_))),
            "repaired tool call already surfaces the restart cause"
        );
    }

    #[test]
    fn restored_without_turn_in_progress_does_not_claim_harness_restart() {
        let state = SessionState {
            messages: vec![
                Message::user("run the build"),
                assistant_with_tool_call("call-1", "shell"),
            ],
            transcript: vec![
                Entry::user("run the build"),
                Entry::tool_running("call-1", "shell", r#"{"command":"cargo build"}"#),
            ],
            turn_in_progress: false,
            ..Default::default()
        };

        let restored = state.restored();
        assert!(!restored.turn_in_progress);

        // No restart tool result injected into messages when turn_in_progress was false.
        assert!(
            !restored
                .messages
                .iter()
                .any(|m| m.content.as_deref() == Some(RESTART_TOOL_RESULT)),
            "must not claim harness restart when turn_in_progress was false"
        );

        // Transcript tool entry settles without claiming a harness restart.
        let tool_entry = restored
            .transcript
            .iter()
            .find(|e| matches!(e.kind, crate::EntryKind::Tool { .. }))
            .expect("tool entry present");
        match &tool_entry.kind {
            crate::EntryKind::Tool {
                result, ok, done, ..
            } => {
                assert!(*done);
                assert!(!*ok);
                assert!(result.is_empty());
            }
            other => panic!("expected Tool entry, got {other:?}"),
        }
    }

    #[test]
    fn restored_with_active_background_tasks_surfaces_summary_notice() {
        let state = SessionState {
            messages: vec![Message::user("watch ci and review")],
            transcript: vec![Entry::user("watch ci and review")],
            active_background_tasks: vec![
                PersistedBackgroundTask {
                    id: 1,
                    kind: "watch".to_string(),
                    label: "ci run".to_string(),
                    command_type: None,
                    last_log: None,
                    repeat: None,
                },
                PersistedBackgroundTask {
                    id: 2,
                    kind: "task".to_string(),
                    label: "code review".to_string(),
                    command_type: None,
                    last_log: None,
                    repeat: None,
                },
            ],
            ..Default::default()
        };

        let restored = state.restored();
        assert!(
            restored.active_background_tasks.is_empty(),
            "dead background tasks cleared after restore"
        );

        let notices: Vec<&str> = restored
            .transcript
            .iter()
            .filter_map(|e| match &e.kind {
                crate::EntryKind::Notice(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1, "one concise summary notice");
        assert!(notices[0].contains("#1 (watch): ci run"), "{}", notices[0]);
        assert!(
            notices[0].contains("#2 (task): code review"),
            "{}",
            notices[0]
        );
        assert!(
            notices[0].contains("Re-run a task whose result you still need, or drop it."),
            "{}",
            notices[0]
        );
        assert!(
            !notices[0].contains("waits_on"),
            "no TODO waited on these, so there is no wait to clear: {}",
            notices[0]
        );

        let last_msg = restored.messages.last().expect("model notice appended");
        assert_eq!(last_msg.role, crate::MessageRole::User);
        assert_eq!(last_msg.origin, crate::MessageOrigin::Nudge);
        let body = last_msg.content.as_deref().unwrap_or_default();
        assert!(body.contains("#1 (watch): ci run"), "{body}");
        assert!(body.contains("#2 (task): code review"), "{body}");
    }

    #[test]
    fn restored_after_clean_shutdown_emits_no_notice_and_keeps_no_dead_tasks() {
        let state = SessionState {
            messages: vec![Message::user("watch ci")],
            transcript: vec![Entry::user("watch ci")],
            active_background_tasks: vec![PersistedBackgroundTask {
                id: 5,
                kind: "command".to_string(),
                label: "ci build".to_string(),
                command_type: Some("watch".to_string()),
                last_log: Some("make: *** [all] Error 1".to_string()),
                repeat: None,
            }],
            clean_shutdown: true,
            ..Default::default()
        };

        let restored = state.restored();
        assert!(
            restored.active_background_tasks.is_empty(),
            "a clean shutdown drops its (deliberately stopped) tasks"
        );
        assert!(
            !restored.clean_shutdown,
            "the marker is consumed at load; the session is live again"
        );
        assert!(
            !restored
                .transcript
                .iter()
                .any(|e| matches!(e.kind, crate::EntryKind::Notice(_))),
            "nothing died, so there is nothing to report: {:?}",
            restored.transcript
        );
        assert!(
            restored
                .messages
                .iter()
                .all(|m| m.origin != crate::MessageOrigin::Nudge),
            "the model is not told about a restart that did not happen"
        );
        assert_eq!(restored.messages.len(), 1);
    }

    /// The history says that the watch is still listening and must not be started
    /// again, so a resume corrects it after a clean exit as well as after a crash.
    #[test]
    fn a_stopped_repeating_watch_is_reported_however_the_session_ended() {
        for clean_shutdown in [true, false] {
            let state = SessionState {
                messages: vec![Message::user("listen for messages")],
                active_background_tasks: vec![PersistedBackgroundTask {
                    id: 5,
                    kind: "command".to_string(),
                    label: "watch: mail listen".to_string(),
                    command_type: Some("watch".to_string()),
                    last_log: None,
                    repeat: Some(hrdr_tools::RepeatSpec::Command(
                        "mail listen --box main".to_string(),
                    )),
                }],
                clean_shutdown,
                ..Default::default()
            };
            let json = serde_json::to_string(&state).unwrap();
            let restored = serde_json::from_str::<SessionState>(&json)
                .unwrap()
                .restored();
            assert!(restored.active_background_tasks.is_empty());
            assert_eq!(restored.messages.len(), 2, "one notice");
            let told = restored.messages[1].content.as_deref().unwrap_or_default();
            assert!(
                told.contains("not listening in this session")
                    && told.contains("#5 `mail listen --box main`")
                    && told.contains("check the source for what you missed"),
                "clean_shutdown={clean_shutdown}: {told}"
            );
            assert!(
                !told.contains("Harness restarted"),
                "nothing else died: {told}"
            );
        }
    }

    /// The mid-turn "previous turn was interrupted" branch is gated by the same
    /// marker: a clean shutdown with the turn flag still set must not tell the
    /// model anything was interrupted.
    #[test]
    fn restored_after_clean_shutdown_skips_the_mid_turn_notice() {
        let state = SessionState {
            messages: vec![Message::user("run the build")],
            transcript: vec![Entry::user("run the build")],
            turn_in_progress: true,
            clean_shutdown: true,
            ..Default::default()
        };

        let restored = state.restored();
        assert!(
            !restored
                .transcript
                .iter()
                .any(|e| matches!(e.kind, crate::EntryKind::Notice(_))),
            "a deliberate exit did not interrupt a turn: {:?}",
            restored.transcript
        );
        assert!(
            restored
                .messages
                .iter()
                .all(|m| m.origin != crate::MessageOrigin::Nudge),
            "the model is not nudged about a restart that did not happen"
        );
    }

    #[test]
    fn restored_after_crash_names_command_type_log_tail_and_waiting_todo() {
        let state = SessionState {
            messages: vec![Message::user("watch ci and wire the marker")],
            transcript: vec![Entry::user("watch ci and wire the marker")],
            todos: vec![TodoItem {
                content: "wire the marker".to_string(),
                id: 3,
                status: "pending".to_string(),
                evidence: None,
                waits_on: Some(11),
            }],
            active_background_tasks: vec![PersistedBackgroundTask {
                id: 11,
                kind: "command".to_string(),
                label: "ci build".to_string(),
                command_type: Some("watch".to_string()),
                last_log: Some("make: *** [all] Error 1".to_string()),
                repeat: None,
            }],
            ..Default::default()
        };

        let restored = state.restored();
        let notices: Vec<&str> = restored
            .transcript
            .iter()
            .filter_map(|e| match &e.kind {
                crate::EntryKind::Notice(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        let notice = notices[0];
        assert!(
            notice.contains("#11 (command, watch): ci build"),
            "{notice}"
        );
        assert!(
            notice.contains("last log: make: *** [all] Error 1"),
            "{notice}"
        );
        assert!(
            notice.contains("TODO #3 \"wire the marker\" waited on task #11"),
            "{notice}"
        );
        assert!(
            notice.contains("Re-run"),
            "says what the agent can do: {notice}"
        );

        let last_msg = restored.messages.last().expect("model notice appended");
        assert_eq!(last_msg.origin, crate::MessageOrigin::Nudge);
        let body = last_msg.content.as_deref().unwrap_or_default();
        assert!(body.starts_with("[Notice: "), "{body}");
        assert!(body.contains("waited on task #11"), "{body}");
    }

    #[test]
    fn persisted_background_task_records_command_type_and_log_tail() {
        let command = hrdr_tools::BackgroundTask {
            id: 4,
            kind: hrdr_tools::BackgroundKind::Command,
            command_type: hrdr_tools::ShellCommandType::Verify,
            label: "fmt".to_string(),
            log: "first line\n\n  last line  \n".to_string(),
            ..Default::default()
        };
        let snapped = PersistedBackgroundTask::from_task(&command);
        assert_eq!(snapped.kind, "command");
        assert_eq!(snapped.command_type.as_deref(), Some("verify"));
        assert_eq!(
            snapped.last_log.as_deref(),
            Some("last line"),
            "the last non-empty line, trimmed"
        );

        let long = hrdr_tools::BackgroundTask {
            id: 5,
            kind: hrdr_tools::BackgroundKind::Command,
            label: "noisy".to_string(),
            log: "x".repeat(LAST_LOG_MAX_CHARS + 10),
            ..Default::default()
        };
        let snapped_long = PersistedBackgroundTask::from_task(&long);
        assert_eq!(
            snapped_long.last_log.expect("a line").chars().count(),
            LAST_LOG_MAX_CHARS + 1,
            "capped, with the ellipsis the truncator adds"
        );

        let sub = hrdr_tools::BackgroundTask {
            id: 6,
            kind: hrdr_tools::BackgroundKind::Task,
            label: "reviewer".to_string(),
            ..Default::default()
        };
        let snapped_sub = PersistedBackgroundTask::from_task(&sub);
        assert_eq!(snapped_sub.command_type, None);
        assert_eq!(snapped_sub.last_log, None);

        let detached = hrdr_tools::BackgroundTask {
            id: 7,
            kind: hrdr_tools::BackgroundKind::Tool,
            label: "shell: cargo test".to_string(),
            ..Default::default()
        };
        let snapped_tool = PersistedBackgroundTask::from_task(&detached);
        assert_eq!(snapped_tool.kind, "tool");
        assert_eq!(snapped_tool.command_type, None);
    }

    fn resume_notice_for(command: &str) -> (Option<hrdr_tools::RepeatSpec>, String) {
        let task = hrdr_tools::BackgroundTask {
            id: 5,
            kind: hrdr_tools::BackgroundKind::Command,
            command_type: hrdr_tools::ShellCommandType::Watch,
            label: "watch: mail listen".to_string(),
            repeat: Some(hrdr_tools::RepeatSpec::Command(command.to_string())),
            ..Default::default()
        };
        let snapped = PersistedBackgroundTask::from_task(&task);
        let saved = snapped.repeat.clone();
        let state = SessionState {
            messages: vec![Message::user("listen for mail")],
            active_background_tasks: vec![snapped],
            ..Default::default()
        };
        let restored = state.restored();
        let told = restored
            .messages
            .iter()
            .filter(|m| m.origin == crate::MessageOrigin::Nudge)
            .filter_map(|m| m.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n");
        (saved, told)
    }

    #[test]
    fn a_long_repeating_watch_command_is_capped_and_the_resume_notice_says_so() {
        let command = format!("first line\n{}", "é\n".repeat(REPEATING_COMMAND_MAX_CHARS));
        let (saved, told) = resume_notice_for(&command);
        let saved = saved.expect("a watch command is saved");
        let expected_head: String = command.chars().take(REPEATING_COMMAND_MAX_CHARS).collect();
        assert_eq!(
            saved,
            hrdr_tools::RepeatSpec::Command(format!(
                "{expected_head}{REPEATING_COMMAND_CUT_MARKER}"
            )),
            "exactly the cap is kept, then the marker"
        );
        assert!(
            told.contains("do not start this cut text")
                && told.contains("take the full command from the earlier tool call")
                && told.contains("otherwise ask the user"),
            "the resume notice warns against starting the cut command: {told}"
        );
    }

    #[test]
    fn a_repeating_watch_command_at_the_cap_is_kept_whole_and_one_character_over_is_cut() {
        let at_cap: String = "é".repeat(REPEATING_COMMAND_MAX_CHARS);
        let (saved, told) = resume_notice_for(&at_cap);
        assert_eq!(
            saved,
            Some(hrdr_tools::RepeatSpec::Command(at_cap.clone())),
            "a command of exactly the limit is unchanged"
        );
        assert!(
            !told.contains("do not start this cut text"),
            "an uncut command needs no warning: {told}"
        );

        let over_cap = format!("{at_cap}x");
        let (saved, told) = resume_notice_for(&over_cap);
        let saved = saved.expect("a watch command is saved");
        assert_eq!(
            saved,
            hrdr_tools::RepeatSpec::Command(format!("{at_cap}{REPEATING_COMMAND_CUT_MARKER}")),
            "one character over the limit is cut at the limit"
        );
        assert!(
            told.contains("do not start this cut text"),
            "the cut command's notice warns: {told}"
        );
    }

    #[test]
    fn a_short_repeating_watch_command_is_unchanged_and_its_notice_does_not_say_shortened() {
        let command = "mail listen \\\n  --box main";
        let (saved, told) = resume_notice_for(command);
        assert_eq!(
            saved,
            Some(hrdr_tools::RepeatSpec::Command(command.to_string())),
            "a short command is unchanged"
        );
        assert!(
            told.contains("#5 `mail listen \\\n  --box main`") && !told.contains("shortened"),
            "a whole command needs no shortening note: {told}"
        );
    }

    #[test]
    fn a_short_command_ending_with_the_cut_marker_gets_no_warning() {
        let command = format!("echo hi {REPEATING_COMMAND_CUT_MARKER}");
        let (saved, told) = resume_notice_for(&command);
        assert_eq!(
            saved,
            Some(hrdr_tools::RepeatSpec::Command(command.clone())),
            "the command is saved as given"
        );
        assert!(
            told.contains(&format!("#5 `{command}`")),
            "the command is named verbatim: {told}"
        );
        assert!(
            !told.contains("do not start this cut text"),
            "a short command that happens to end with the marker is not a cut: {told}"
        );
    }

    /// A native watch has no command to print, so a resume names its watch id
    /// and never a synthetic command.
    #[test]
    fn a_resumed_native_watch_is_reported_without_a_command() {
        let task = hrdr_tools::BackgroundTask {
            id: 7,
            kind: hrdr_tools::BackgroundKind::Command,
            command_type: hrdr_tools::ShellCommandType::Watch,
            label: "watch: owner/repo".to_string(),
            repeat: Some(hrdr_tools::RepeatSpec::Watch(hrdr_tools::WatchId::new(
                "owner-repo",
            ))),
            ..Default::default()
        };
        let snapped = PersistedBackgroundTask::from_task(&task);
        let state = SessionState {
            messages: vec![Message::user("watch the repo")],
            active_background_tasks: vec![snapped],
            ..Default::default()
        };
        let json = serde_json::to_string(&state).unwrap();
        let restored = serde_json::from_str::<SessionState>(&json)
            .unwrap()
            .restored();
        assert_eq!(restored.messages.len(), 2, "one notice");
        let told = restored.messages[1].content.as_deref().unwrap_or_default();
        assert!(
            told.contains("not listening in this session")
                && told.contains("#7 (native watch owner-repo)"),
            "{told}"
        );
        assert!(
            !told.contains('`'),
            "a native watch has no command to print: {told}"
        );
    }

    #[test]
    fn restored_with_turn_in_progress_mid_stream_surfaces_restart_notice() {
        let state = SessionState {
            messages: vec![Message::user("explain this")],
            transcript: vec![Entry::user("explain this")],
            turn_in_progress: true,
            ..Default::default()
        };

        let restored = state.restored();
        assert!(!restored.turn_in_progress);

        let notices: Vec<&str> = restored
            .transcript
            .iter()
            .filter_map(|e| match &e.kind {
                crate::EntryKind::Notice(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1, "one mid-stream restart notice");
        assert!(notices[0].contains("restarted"), "{}", notices[0]);

        let last_msg = restored.messages.last().expect("model notice appended");
        assert_eq!(last_msg.role, crate::MessageRole::User);
        assert_eq!(last_msg.origin, crate::MessageOrigin::Nudge);
        let body = last_msg.content.as_deref().unwrap_or_default();
        assert!(body.contains("restarted"), "{body}");
    }

    #[test]
    fn restored_idle_session_adds_no_notices_or_messages() {
        let state = SessionState {
            messages: vec![Message::user("hi"), Message::assistant("hello")],
            transcript: vec![Entry::user("hi"), Entry::assistant("hello")],
            turn_in_progress: false,
            active_background_tasks: Vec::new(),
            ..Default::default()
        };

        let restored = state.restored();
        assert_eq!(restored.messages.len(), 2);
        assert_eq!(restored.transcript.len(), 2);
        assert!(
            !restored
                .transcript
                .iter()
                .any(|e| matches!(e.kind, crate::EntryKind::Notice(_)))
        );
    }

    #[test]
    fn legacy_session_json_without_restart_fields_deserializes_with_defaults() {
        let legacy =
            r#"{"version":2,"created":0,"updated":0,"model":"zen://kimi-k2","name":"old"}"#;
        let back: Session = serde_json::from_str(legacy).unwrap();
        assert!(!back.state.turn_in_progress);
        assert!(!back.state.clean_shutdown);
        assert!(back.state.active_background_tasks.is_empty());

        // Idle state omits both fields on serialization.
        let idle_json = serde_json::to_string(&Session::new(SessionState {
            model: "zen://kimi-k2".parse().unwrap(),
            ..Default::default()
        }))
        .unwrap();
        assert!(!idle_json.contains("turn_in_progress"), "{idle_json}");
        assert!(!idle_json.contains("clean_shutdown"), "{idle_json}");
        assert!(
            !idle_json.contains("active_background_tasks"),
            "{idle_json}"
        );

        // Busy state round-trips both fields.
        let busy_state = SessionState {
            model: "zen://kimi-k2".parse().unwrap(),
            turn_in_progress: true,
            active_background_tasks: vec![PersistedBackgroundTask {
                id: 7,
                kind: "watch".to_string(),
                label: "deploy".to_string(),
                command_type: None,
                last_log: None,
                repeat: None,
            }],
            ..Default::default()
        };
        let busy_json = serde_json::to_string(&Session::new(busy_state.clone())).unwrap();
        let busy_back: Session = serde_json::from_str(&busy_json).unwrap();
        assert!(busy_back.state.turn_in_progress);
        assert_eq!(
            busy_back.state.active_background_tasks,
            busy_state.active_background_tasks
        );

        // A file written before the marker existed reads as a crash, so its
        // dead background work is still reported.
        let legacy_busy = r#"{"version":2,"created":0,"updated":0,"model":"zen://kimi-k2","messages":[{"role":"user","content":"watch ci"}],"active_background_tasks":[{"id":2,"kind":"command","label":"ci build"}]}"#;
        let legacy_back: Session = serde_json::from_str(legacy_busy).unwrap();
        assert!(!legacy_back.state.clean_shutdown);
        let restored = legacy_back.state.restored();
        assert!(
            restored.transcript.iter().any(|e| matches!(
                &e.kind,
                crate::EntryKind::Notice(text) if text.contains("#2 (command): ci build")
            )),
            "{:?}",
            restored.transcript
        );
    }

    #[test]
    fn restored_with_turn_in_progress_mid_stream_and_dead_tasks_mentions_both() {
        let state = SessionState {
            messages: vec![Message::user("check deploy")],
            transcript: vec![Entry::user("check deploy")],
            turn_in_progress: true,
            active_background_tasks: vec![PersistedBackgroundTask {
                id: 4,
                kind: "watch".to_string(),
                label: "deploy pipeline".to_string(),
                command_type: None,
                last_log: None,
                repeat: None,
            }],
            ..Default::default()
        };

        let restored = state.restored();
        assert!(!restored.turn_in_progress);
        assert!(restored.active_background_tasks.is_empty());

        let notices: Vec<&str> = restored
            .transcript
            .iter()
            .filter_map(|e| match &e.kind {
                crate::EntryKind::Notice(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1, "one combined summary notice");
        assert!(
            notices[0].contains("previous turn was interrupted"),
            "{}",
            notices[0]
        );
        assert!(
            notices[0].contains("#4 (watch): deploy pipeline"),
            "{}",
            notices[0]
        );

        let last_msg = restored.messages.last().expect("model notice appended");
        assert_eq!(last_msg.role, crate::MessageRole::User);
        assert_eq!(last_msg.origin, crate::MessageOrigin::Nudge);
        let body = last_msg.content.as_deref().unwrap_or_default();
        assert!(body.contains("previous turn was interrupted"), "{body}");
        assert!(body.contains("#4 (watch): deploy pipeline"), "{body}");
    }

    // ── deterministic property / fuzz-style stress tests ──────────────────────

    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }

        fn next_byte(&mut self) -> u8 {
            (self.next_u64() >> 56) as u8
        }
    }

    fn mutate_session_json(seed: &str, rng: &mut Rng) -> String {
        const PATCHES: &[&str] = &[
            "null",
            "true",
            "false",
            "0",
            "-1",
            "18446744073709551615",
            "\"\"",
            "\"://\"",
            "\"zen://\"",
            "\"opencode/x\"",
            "\"openrouter://deepseek/deepseek-chat\"",
            "[]",
            "{}",
            "\"🦀\\u0000\"",
            ",",
            ":",
            "\"",
        ];
        let mut chars: Vec<char> = seed.chars().collect();
        let ops = 1 + rng.gen_range(5);
        for _ in 0..ops {
            match rng.gen_range(4) {
                0 if !chars.is_empty() => {
                    let idx = rng.gen_range(chars.len());
                    chars.remove(idx);
                }
                1 => {
                    let pos = rng.gen_range(chars.len() + 1);
                    let p = PATCHES[rng.gen_range(PATCHES.len())];
                    chars.splice(pos..pos, p.chars());
                }
                2 if !chars.is_empty() => {
                    let cut = rng.gen_range(chars.len() + 1);
                    chars.truncate(cut);
                }
                _ if !chars.is_empty() => {
                    let idx = rng.gen_range(chars.len());
                    chars[idx] =
                        ['{', '}', '[', ']', '"', ':', ',', '0', '9', '\n'][rng.gen_range(10)];
                }
                _ => {}
            }
        }
        chars.into_iter().collect()
    }

    #[test]
    fn prop_session_json_and_replay_fuzz() {
        let dir = tempfile::tempdir().unwrap();
        let mut rng = Rng(0x5E55_1040_0000_000D);

        let valid_v2 = Session {
            version: SESSION_VERSION,
            created: 1_700_000_000,
            updated: 1_700_000_100,
            state: SessionState {
                name: "demo".into(),
                named_by_user: true,
                model: "openrouter://deepseek/deepseek-chat".parse().unwrap(),
                cwd: "/tmp/proj".into(),
                messages: vec![Message::user("hi"), Message::assistant("hello")],
                turn_in_progress: true,
                active_background_tasks: vec![PersistedBackgroundTask {
                    id: 1,
                    kind: "task".into(),
                    label: "sub".into(),
                    command_type: None,
                    last_log: None,
                    repeat: None,
                }],
                ..Default::default()
            },
        };
        let v2_json = serde_json::to_string(&valid_v2).unwrap();
        let v1_json = r#"{"version":1,"created":100,"updated":200,"name":"legacy","model":"kimi-k2","provider":"opencode","messages":[{"role":"user","content":"hi"}]}"#;
        let v1_no_provider = r#"{"version":1,"created":100,"model":"kimi-k2","messages":[]}"#;
        let seeds = [v2_json.as_str(), v1_json, v1_no_provider, "{}"];

        // Valid seeds deserialize and restore cleanly.
        let parsed_v2: Session = serde_json::from_str(&v2_json).unwrap();
        assert_eq!(
            parsed_v2.state.model.to_string(),
            "openrouter://deepseek/deepseek-chat"
        );
        // The v1 seeds are refused: their split `model`/`provider` keys are read
        // as no identity at all. They stay in the seed list below, which only
        // checks that nothing panics on what they mutate into.
        assert!(
            serde_json::from_str::<Session>(v1_json).is_err(),
            "a v1 split-key session file is refused"
        );
        assert!(
            serde_json::from_str::<Session>(v1_no_provider).is_err(),
            "a bare v1 model id is refused"
        );

        // 250 mutated Session / SessionState JSON payloads never panic.
        for _ in 0..250 {
            let base = seeds[rng.gen_range(seeds.len())];
            let payload = mutate_session_json(base, &mut rng);
            if let Ok(session) = serde_json::from_str::<Session>(&payload) {
                let _ = session.state.restored();
            }
            if let Ok(state) = serde_json::from_str::<SessionState>(&payload) {
                let _ = state.restored();
            }
        }

        // `Session::load_path` on corrupted `.json`, `.json.zst`, and valid `.json`
        // paired with mutated sibling `.jsonl` and `.rounds` files never panics.
        let json_path = dir.path().join("fuzz-session.json");
        let jsonl_path = dir.path().join("fuzz-session.jsonl");
        let rounds_path = dir.path().join("fuzz-session.rounds");
        let zst_path = dir.path().join("fuzz-session.json.zst");

        for case in 0..40 {
            match case % 3 {
                0 => {
                    let bad_json = mutate_session_json(&v2_json, &mut rng);
                    std::fs::write(&json_path, bad_json.as_bytes()).unwrap();
                    let _ = Session::load_path(&json_path, true);
                }
                1 => {
                    std::fs::write(&json_path, v2_json.as_bytes()).unwrap();
                    let mut raw_jsonl = Vec::new();
                    let len = rng.gen_range(200);
                    for _ in 0..len {
                        raw_jsonl.push(rng.next_byte());
                    }
                    std::fs::write(&jsonl_path, &raw_jsonl).unwrap();
                    let bad_rounds = mutate_session_json(
                        r#"{"base":2,"anchor":"abc"}
{"messages":[{"role":"user","content":"extra"}]}"#,
                        &mut rng,
                    );
                    std::fs::write(&rounds_path, bad_rounds.as_bytes()).unwrap();
                    let loaded = Session::load_path(&json_path, true)
                        .expect("valid session json with corrupt sidecars must still load");
                    let _ = loaded.state.restored();
                }
                _ => {
                    let len = rng.gen_range(200);
                    let raw: Vec<u8> = (0..len).map(|_| rng.next_byte()).collect();
                    std::fs::write(&zst_path, &raw).unwrap();
                    let _ = Session::load_path(&zst_path, true);
                }
            }
        }
    }
}

/// A session written under one store root reads the same through a store
/// rooted elsewhere: the run's locations are session-relative, so they resolve
/// under whichever session directory the file is read in — the tree carries
/// the run, not the writing machine's absolute paths.
#[test]
fn a_run_written_under_one_root_resolves_through_another_store_root() {
    let root_a = tempfile::tempdir().unwrap();
    let root_b = tempfile::tempdir().unwrap();
    let cwd = "/home/me/proj";
    let store_a = crate::SessionStore::new(root_a.path());
    let store_b = crate::SessionStore::new(root_b.path());
    let run_dir_a = store_a.subagent_dir(cwd, "sess-1");
    std::fs::create_dir_all(&run_dir_a).unwrap();
    let jsonl = format!(
        "{}\n{}\n",
        serde_json::to_string(&crate::transcript_log::Record::Start {
            model: "local://m".into(),
            label: "explore".into(),
            prompt: "look".into(),
            ts: 0,
            attachments: Vec::new(),
        })
        .unwrap(),
        serde_json::to_string(&crate::transcript_log::Record::Text {
            chunk: "found it in auth.rs".into(),
        })
        .unwrap(),
    );
    std::fs::write(run_dir_a.join("003-explore.jsonl"), &jsonl).unwrap();
    Session::new(SessionState {
        name: "explore".into(),
        model: "local://m".parse().unwrap(),
        base_url: "http://x/v1".into(),
        cwd: cwd.to_string(),
        read_only: true,
        ..Default::default()
    })
    .save_to_path(&run_dir_a.join("003-explore.json"), true)
    .unwrap();
    let path_a = Session::new(SessionState {
        name: "proj".into(),
        model: "local://m".parse().unwrap(),
        cwd: cwd.to_string(),
        messages: vec![crate::Message::user("hi")],
        subagent_runs: vec![PersistedSubagentRun {
            spawn_bg_id: 3,
            label: "explore".into(),
            transcript_dir: SessionRelativePath::subagent_dir("sess-1"),
            transcript_stem: "003-explore".into(),
            cwd: SessionRelativePath::parse("src").unwrap(),
            ..Default::default()
        }],
        ..Default::default()
    })
    .save_in(&store_a, "sess-1", true)
    .unwrap();
    assert!(path_a.starts_with(root_a.path()));

    // Copy the session's tree to the other root, as a hub reading a node's
    // files would: nothing in it names root A.
    let session_dir_b = store_b.cwd_dir(cwd);
    let run_dir_b = store_b.subagent_dir(cwd, "sess-1");
    std::fs::create_dir_all(&run_dir_b).unwrap();
    std::fs::copy(&path_a, session_dir_b.join("sess-1.json")).unwrap();
    std::fs::copy(
        run_dir_a.join("003-explore.json"),
        run_dir_b.join("003-explore.json"),
    )
    .unwrap();
    std::fs::copy(
        run_dir_a.join("003-explore.jsonl"),
        run_dir_b.join("003-explore.jsonl"),
    )
    .unwrap();

    let loaded = Session::load_in(&store_b, cwd, "sess-1", true).expect("the session reads at B");
    let run = &loaded.state.subagent_runs[0];
    assert_eq!(
        run.resolve_transcript(&session_dir_b),
        Some(run_dir_b.join("003-explore.json")),
        "the transcript resolves under root B, not the writer's root"
    );
    let saved = run
        .load(&session_dir_b, true)
        .expect("the run loads at B")
        .expect("the run's history is there");
    assert!(
        saved.state.transcript.iter().any(
            |e| matches!(&e.kind, EntryKind::Assistant(t) if t.contains("found it in auth.rs"))
        ),
        "the run's own output came across: {:?}",
        saved.state.transcript
    );
    assert_eq!(
        run.resolve_cwd(std::path::Path::new(cwd)),
        std::path::Path::new(cwd).join("src"),
        "the run's cwd resolves under the session's working directory"
    );
}

/// A stored run path that tries to leave its session — `..`, a backslash
/// separator inside a path, or a drive prefix in any component but the first —
/// is refused when a session file is read, not only when one is written. A
/// LEADING absolute spelling — POSIX `/…`, a Windows `C:…`, or a leading `\`
/// (a UNC share or a `\\?\` verbatim path) — is what a file written before runs
/// stored session-relative paths carries, so it is accepted there and migrated
/// into the session's own tree; the rest stay refused.
#[test]
fn a_run_with_a_traversing_or_backslash_path_is_refused_on_read() {
    let state = SessionState {
        model: "local://m".parse().unwrap(),
        cwd: "/home/me/proj".into(),
        subagent_runs: vec![PersistedSubagentRun {
            spawn_bg_id: 3,
            label: "explore".into(),
            transcript_dir: SessionRelativePath::subagent_dir("sess-1"),
            transcript_stem: "003-explore".into(),
            cwd: SessionRelativePath::parse("src").unwrap(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let good = serde_json::to_value(Session::new(state)).unwrap();
    assert!(serde_json::from_value::<Session>(good.clone()).is_ok());

    for bad in [
        "../escape",
        "subagents/../../escape",
        "subagents\\x",
        "subagents/C:x",
    ] {
        for field in ["transcript_dir", "cwd"] {
            let mut value = good.clone();
            value["subagent_runs"][0][field] = serde_json::json!(bad);
            assert!(
                serde_json::from_value::<Session>(value).is_err(),
                "{field} = {bad:?} must be refused when the session is read"
            );
        }
    }
}

/// An absolute stored location is a legacy value, never used verbatim: read
/// through `Session::load_path` it lands inside the session's own tree, and a
/// column that cannot be named there leaves the run empty rather than escaping.
#[test]
fn an_absolute_stored_location_never_escapes_the_session() {
    let tmp = tempfile::tempdir().unwrap();
    let session_dir = tmp.path().join("sessions/home-me-proj");
    let path = session_dir.join("sess-1.json");
    let cwd = "/home/me/proj";
    Session::new(SessionState {
        name: "proj".into(),
        model: "local://m".parse().unwrap(),
        cwd: cwd.to_string(),
        messages: vec![crate::Message::user("hi")],
        subagent_runs: vec![
            PersistedSubagentRun {
                spawn_bg_id: 3,
                label: "explore".into(),
                transcript_dir: SessionRelativePath::subagent_dir("sess-1"),
                transcript_stem: "003-explore".into(),
                cwd: SessionRelativePath::parse("src").unwrap(),
                ..Default::default()
            },
            PersistedSubagentRun {
                spawn_bg_id: 4,
                label: "other".into(),
                transcript_dir: SessionRelativePath::subagent_dir("sess-1"),
                transcript_stem: "004-other".into(),
                cwd: SessionRelativePath::parse("src").unwrap(),
                ..Default::default()
            },
            PersistedSubagentRun {
                spawn_bg_id: 5,
                label: "third".into(),
                transcript_dir: SessionRelativePath::subagent_dir("sess-1"),
                transcript_stem: "005-third".into(),
                cwd: SessionRelativePath::parse("src").unwrap(),
                ..Default::default()
            },
        ],
        ..Default::default()
    })
    .save_to_path(&path, true)
    .unwrap();

    for (index, (transcript_dir, run_cwd, want_dir, want_cwd)) in [
        // A legacy transcript dir outside the session falls back to the
        // session's own sub-agent dir; a cwd under the session's own keeps its
        // suffix.
        (
            "/etc/passwd",
            "/home/me/proj/src",
            SessionRelativePath::subagent_dir("sess-1"),
            SessionRelativePath::parse("src").unwrap(),
        ),
        // A Windows spelling, migrated on a POSIX machine the same way: it is
        // outside this session's tree, so both columns end up empty.
        (
            "C:/Windows",
            "C:/Windows",
            SessionRelativePath::default(),
            SessionRelativePath::default(),
        ),
        // The legacy `cwd` outside the session's tree empties both columns.
        (
            "/etc/passwd",
            "/home/me/elsewhere",
            SessionRelativePath::default(),
            SessionRelativePath::default(),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        rewrite_session_json(&path, |session| {
            session["subagent_runs"][index]["transcript_dir"] = serde_json::json!(transcript_dir);
            session["subagent_runs"][index]["cwd"] = serde_json::json!(run_cwd);
        });
        let loaded = Session::load_path(&path, true).expect("a legacy spelling still loads");
        let run = &loaded.state.subagent_runs[index];
        assert_eq!(
            run.transcript_dir, want_dir,
            "transcript_dir = {transcript_dir:?} must not be used verbatim"
        );
        assert_eq!(
            run.cwd, want_cwd,
            "cwd = {run_cwd:?} must not be used verbatim"
        );
        assert_eq!(
            run.transcript_dir_in(&session_dir),
            want_dir.resolve(&session_dir),
            "the run's transcript dir stays inside the session"
        );
        assert_eq!(
            run.resolve_cwd(std::path::Path::new(cwd)),
            want_cwd.resolve(std::path::Path::new(cwd)),
            "the run's cwd stays inside the session's working directory"
        );
    }
}

/// Rewrite a saved session file through `edit`, so a test can put the shape an
/// older writer stored (absolute run locations) into a file written today.
fn rewrite_session_json(path: &std::path::Path, edit: impl FnOnce(&mut serde_json::Value)) {
    let text = std::fs::read_to_string(path).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
    edit(&mut value);
    std::fs::write(path, serde_json::to_string(&value).unwrap()).unwrap();
}

/// A session file written before runs stored session-relative paths carries
/// absolute ones: they are migrated at the read, so the run's transcript still
/// loads and its working directory resolves under the session's own.
#[test]
fn a_legacy_absolute_run_location_is_migrated_at_the_read() {
    let tmp = tempfile::tempdir().unwrap();
    let session_dir = tmp.path().join("sessions/home-me-proj");
    let path = session_dir.join("sess-1.json");
    let cwd = "/home/me/proj";
    let run_dir = session_dir.join("subagents/sess-1");
    write_run_transcript(&run_dir, "003-explore", "found it in auth.rs");
    Session::new(SessionState {
        name: "proj".into(),
        model: "local://m".parse().unwrap(),
        cwd: cwd.to_string(),
        messages: vec![crate::Message::user("hi")],
        subagent_runs: vec![
            PersistedSubagentRun {
                spawn_bg_id: 3,
                label: "explore".into(),
                transcript_dir: SessionRelativePath::subagent_dir("sess-1"),
                transcript_stem: "003-explore".into(),
                cwd: SessionRelativePath::parse(".worktrees/x").unwrap(),
                ..Default::default()
            },
            PersistedSubagentRun {
                spawn_bg_id: 4,
                label: "own-tree".into(),
                transcript_dir: SessionRelativePath::subagent_dir("sess-1"),
                transcript_stem: "004-own-tree".into(),
                cwd: SessionRelativePath::default(),
                ..Default::default()
            },
        ],
        ..Default::default()
    })
    .save_to_path(&path, true)
    .unwrap();
    rewrite_session_json(&path, |session| {
        session["subagent_runs"][0]["transcript_dir"] =
            serde_json::json!(run_dir.to_string_lossy());
        session["subagent_runs"][0]["cwd"] = serde_json::json!("/home/me/proj/.worktrees/x");
        session["subagent_runs"][1]["transcript_dir"] =
            serde_json::json!(run_dir.to_string_lossy());
        // The session's own working directory: the run was scoped to it.
        session["subagent_runs"][1]["cwd"] = serde_json::json!(cwd);
    });

    let loaded = Session::load_path(&path, true).expect("the legacy file loads");
    let explore = &loaded.state.subagent_runs[0];
    assert_eq!(
        explore.transcript_dir,
        SessionRelativePath::subagent_dir("sess-1")
    );
    assert_eq!(
        explore.cwd,
        SessionRelativePath::parse(".worktrees/x").unwrap()
    );
    assert_eq!(explore.legacy_paths, LegacyRunPaths::default());
    assert_eq!(
        explore.resolve_transcript(&session_dir),
        Some(run_dir.join("003-explore.json")),
        "the migrated dir is where the run's transcript is read from"
    );
    let transcript = explore
        .load(&session_dir, true)
        .expect("the run loads")
        .expect("the run's history is there");
    assert!(
        transcript.state.transcript.iter().any(
            |e| matches!(&e.kind, EntryKind::Assistant(t) if t.contains("found it in auth.rs"))
        ),
        "the run's own output came across: {:?}",
        transcript.state.transcript
    );

    let own_tree = &loaded.state.subagent_runs[1];
    assert_eq!(
        own_tree.cwd,
        SessionRelativePath::default(),
        "a legacy cwd equal to the session's own migrates to the empty cwd"
    );
    assert_eq!(
        own_tree.transcript_dir,
        SessionRelativePath::subagent_dir("sess-1")
    );
}

/// A session tree read under another root — a hub reading a node's files —
/// carries the *writer's* absolute run paths: a transcript dir outside the
/// session directory falls back to the session's own sub-agent directory, and a
/// cwd under the session's working directory still migrates.
#[test]
fn a_legacy_run_path_from_another_root_falls_back_to_the_sessions_own_tree() {
    let root_a = tempfile::tempdir().unwrap();
    let root_b = tempfile::tempdir().unwrap();
    let cwd = "/home/me/proj";
    let session_dir_b = root_b.path().join("sessions/home-me-proj");
    let path_b = session_dir_b.join("sess-1.json");
    let run_dir_b = session_dir_b.join("subagents/sess-1");
    write_run_transcript(&run_dir_b, "003-explore", "found it in auth.rs");
    Session::new(SessionState {
        name: "proj".into(),
        model: "local://m".parse().unwrap(),
        cwd: cwd.to_string(),
        messages: vec![crate::Message::user("hi")],
        subagent_runs: vec![PersistedSubagentRun {
            spawn_bg_id: 3,
            label: "explore".into(),
            transcript_dir: SessionRelativePath::subagent_dir("sess-1"),
            transcript_stem: "003-explore".into(),
            cwd: SessionRelativePath::parse(".worktrees/x").unwrap(),
            ..Default::default()
        }],
        ..Default::default()
    })
    .save_to_path(&path_b, true)
    .unwrap();
    // What the node's file carries: its own absolute paths, under root A.
    let run_dir_a = root_a.path().join("sessions/home-me-proj/subagents/sess-1");
    rewrite_session_json(&path_b, |session| {
        session["subagent_runs"][0]["transcript_dir"] =
            serde_json::json!(run_dir_a.to_string_lossy());
        session["subagent_runs"][0]["cwd"] = serde_json::json!("/home/me/proj/.worktrees/x");
    });

    let loaded = Session::load_path(&path_b, true).expect("the hub reads the file");
    let run = &loaded.state.subagent_runs[0];
    assert_eq!(
        run.transcript_dir,
        SessionRelativePath::subagent_dir("sess-1"),
        "a dir outside this session directory falls back to the session's own"
    );
    assert_eq!(run.cwd, SessionRelativePath::parse(".worktrees/x").unwrap());
    let transcript = run
        .load(&session_dir_b, true)
        .expect("the run loads")
        .expect("the run's history is there");
    assert!(
        transcript.state.transcript.iter().any(
            |e| matches!(&e.kind, EntryKind::Assistant(t) if t.contains("found it in auth.rs"))
        ),
        "the run's own output came across: {:?}",
        transcript.state.transcript
    );
}

/// A legacy run whose working directory is outside the session's — the session
/// was moved with `/cwd`, or the folder respelled — cannot be named inside this
/// session's tree: both columns come back empty and the run's history is gone,
/// never read from the session's own directory.
#[test]
fn a_legacy_cwd_outside_the_session_leaves_the_run_unrestorable() {
    let tmp = tempfile::tempdir().unwrap();
    let session_dir = tmp.path().join("sessions/home-me-proj");
    let path = session_dir.join("sess-1.json");
    // Files where joining an empty transcript dir would land.
    write_run_transcript(&session_dir, "003-explore", "must not be picked up");
    Session::new(SessionState {
        name: "proj".into(),
        model: "local://m".parse().unwrap(),
        cwd: "/home/me/proj".into(),
        messages: vec![crate::Message::user("hi")],
        subagent_runs: vec![PersistedSubagentRun {
            spawn_bg_id: 3,
            label: "explore".into(),
            transcript_dir: SessionRelativePath::subagent_dir("sess-1"),
            transcript_stem: "003-explore".into(),
            cwd: SessionRelativePath::parse("src").unwrap(),
            ..Default::default()
        }],
        ..Default::default()
    })
    .save_to_path(&path, true)
    .unwrap();
    rewrite_session_json(&path, |session| {
        session["subagent_runs"][0]["transcript_dir"] =
            serde_json::json!(session_dir.join("subagents/sess-1").to_string_lossy());
        session["subagent_runs"][0]["cwd"] = serde_json::json!("/home/me/elsewhere");
    });

    let loaded = Session::load_path(&path, true).expect("the legacy file loads");
    let run = &loaded.state.subagent_runs[0];
    assert_eq!(
        run.transcript_dir,
        SessionRelativePath::default(),
        "a run that cannot be named inside the session keeps no transcript dir"
    );
    assert_eq!(
        run.cwd,
        SessionRelativePath::default(),
        "the recorded folder must not widen to the session's own tree"
    );
    assert_eq!(run.resolve_transcript(&session_dir), None);
    assert!(
        matches!(run.load(&session_dir, true), Ok(None)),
        "a file named for the run in the session's own directory is not its transcript"
    );
    assert_eq!(loaded.state.subagent_runs.len(), 1, "the row survives");
}

/// Loading a legacy file and saving it again writes the relative form: no
/// absolute path of the writing machine survives the round trip.
#[test]
fn a_legacy_file_saved_again_stores_session_relative_locations() {
    let tmp = tempfile::tempdir().unwrap();
    let session_dir = tmp.path().join("sessions/home-me-proj");
    let path = session_dir.join("sess-1.json");
    let run_dir = session_dir.join("subagents/sess-1");
    Session::new(SessionState {
        name: "proj".into(),
        model: "local://m".parse().unwrap(),
        cwd: "/home/me/proj".into(),
        messages: vec![crate::Message::user("hi")],
        subagent_runs: vec![PersistedSubagentRun {
            spawn_bg_id: 3,
            label: "explore".into(),
            transcript_dir: SessionRelativePath::subagent_dir("sess-1"),
            transcript_stem: "003-explore".into(),
            cwd: SessionRelativePath::parse(".worktrees/x").unwrap(),
            ..Default::default()
        }],
        ..Default::default()
    })
    .save_to_path(&path, true)
    .unwrap();
    rewrite_session_json(&path, |session| {
        session["subagent_runs"][0]["transcript_dir"] =
            serde_json::json!(run_dir.to_string_lossy());
        session["subagent_runs"][0]["cwd"] = serde_json::json!("/home/me/proj/.worktrees/x");
    });

    let loaded = Session::load_path(&path, true).expect("the legacy file loads");
    let resaved = tmp.path().join("resaved.json");
    loaded.save_to_path(&resaved, true).unwrap();
    let value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&resaved).unwrap()).unwrap();
    assert_eq!(
        value["subagent_runs"][0]["transcript_dir"],
        "subagents/sess-1"
    );
    assert_eq!(value["subagent_runs"][0]["cwd"], ".worktrees/x");
    let written_runs = serde_json::to_string(&value["subagent_runs"]).unwrap();
    assert!(
        !written_runs.contains("/home/me/proj")
            && !written_runs.contains(&tmp.path().display().to_string()),
        "no absolute location of the writing machine is written back: {written_runs}"
    );
    let reloaded = Session::load_path(&resaved, true).expect("the rewritten file loads");
    assert_eq!(
        reloaded.state.subagent_runs[0].transcript_dir,
        SessionRelativePath::subagent_dir("sess-1")
    );
}

/// A legacy absolute `transcript_dir` under the session's directory keeps its
/// own suffix, not just the session's sub-agent directory: a tree that carries
/// a run in `subagents/<older-id>` still finds it there.
#[test]
fn a_legacy_transcript_dir_under_the_session_keeps_its_suffix() {
    let tmp = tempfile::tempdir().unwrap();
    let session_dir = tmp.path().join("sessions/home-me-proj");
    let path = session_dir.join("sess-1.json");
    let older_dir = session_dir.join("subagents/older-id");
    write_run_transcript(&older_dir, "003-explore", "found it in auth.rs");
    Session::new(SessionState {
        name: "proj".into(),
        model: "local://m".parse().unwrap(),
        cwd: "/home/me/proj".into(),
        messages: vec![crate::Message::user("hi")],
        subagent_runs: vec![PersistedSubagentRun {
            spawn_bg_id: 3,
            label: "explore".into(),
            transcript_dir: SessionRelativePath::subagent_dir("sess-1"),
            transcript_stem: "003-explore".into(),
            ..Default::default()
        }],
        ..Default::default()
    })
    .save_to_path(&path, true)
    .unwrap();
    rewrite_session_json(&path, |session| {
        session["subagent_runs"][0]["transcript_dir"] =
            serde_json::json!(older_dir.to_string_lossy());
        session["subagent_runs"][0]["cwd"] = serde_json::json!("/home/me/proj");
    });

    let loaded = Session::load_path(&path, true).expect("the legacy file loads");
    let run = &loaded.state.subagent_runs[0];
    assert_eq!(
        run.transcript_dir,
        SessionRelativePath::parse("subagents/older-id").unwrap(),
        "a dir under the session keeps its own suffix, not the session's id"
    );
    assert_eq!(
        run.resolve_transcript(&session_dir),
        Some(older_dir.join("003-explore.json"))
    );
    let transcript = run
        .load(&session_dir, true)
        .expect("the run loads")
        .expect("the run's history is there");
    assert!(
        transcript.state.transcript.iter().any(
            |e| matches!(&e.kind, EntryKind::Assistant(t) if t.contains("found it in auth.rs"))
        ),
        "the run's own output came across: {:?}",
        transcript.state.transcript
    );
}

/// A run read from a legacy file and written back WITHOUT ever being migrated
/// keeps the location it came with: the writer writes the legacy absolute
/// strings, never the empty session-relative form that would drop the run's
/// transcript on a rewrite.
#[test]
fn an_unmigrated_legacy_run_writes_its_absolute_locations_back() {
    let state = SessionState {
        model: "local://m".parse().unwrap(),
        cwd: "/home/me/proj".into(),
        messages: vec![crate::Message::user("hi")],
        subagent_runs: vec![PersistedSubagentRun {
            spawn_bg_id: 3,
            label: "explore".into(),
            transcript_dir: SessionRelativePath::subagent_dir("sess-1"),
            transcript_stem: "003-explore".into(),
            cwd: SessionRelativePath::parse(".worktrees/x").unwrap(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut base = serde_json::to_value(Session::new(state)).unwrap();

    for (transcript_dir, cwd) in [
        // A POSIX machine's absolute paths.
        (
            "/home/me/proj/sessions/subagents/sess-1",
            "/home/me/proj/.worktrees/x",
        ),
        // A Windows drive spelling, read and written back on this platform
        // exactly as it came.
        ("C:/Windows", "C:/Windows"),
        // A verbatim path and a UNC share: both are legacy leading `\`.
        ("\\\\?\\C:\\x", "\\\\?\\C:\\x"),
        ("\\\\server\\share\\runs", "\\\\server\\share\\proj"),
    ] {
        base["subagent_runs"][0]["transcript_dir"] = serde_json::json!(transcript_dir);
        base["subagent_runs"][0]["cwd"] = serde_json::json!(cwd);

        // `Session::parse_path` migrates; this is a bare deserialize, so the
        // run still holds its legacy locations.
        let session: Session = serde_json::from_value(base.clone()).expect("the legacy run reads");
        let run = &session.state.subagent_runs[0];
        assert_eq!(
            run.transcript_dir,
            SessionRelativePath::default(),
            "an unmigrated run holds {transcript_dir:?} as a legacy value"
        );
        assert_eq!(
            run.cwd,
            SessionRelativePath::default(),
            "an unmigrated run holds {cwd:?} as a legacy value"
        );

        let written = serde_json::to_value(Session::new(session.state)).unwrap();
        assert_eq!(
            written["subagent_runs"][0]["transcript_dir"],
            serde_json::json!(transcript_dir),
            "an unmigrated legacy location is written back byte for byte"
        );
        assert_eq!(
            written["subagent_runs"][0]["cwd"],
            serde_json::json!(cwd),
            "an unmigrated legacy cwd is written back byte for byte"
        );
    }
}

/// The shape a real crash had: a session file whose runs all carry absolute
/// paths reads without error and keeps every run, in order, with the fields a
/// resume decides from.
#[test]
fn a_session_with_several_legacy_runs_loads_keeping_every_run() {
    let tmp = tempfile::tempdir().unwrap();
    let session_dir = tmp.path().join("sessions/home-me-proj");
    let path = session_dir.join("sess-1.json");
    let run_dir = session_dir.join("subagents/sess-1");
    write_run_transcript(&run_dir, "003-explore", "first");
    write_run_transcript(&run_dir, "004-check", "second");
    Session::new(SessionState {
        name: "proj".into(),
        model: "local://m".parse().unwrap(),
        cwd: "/home/me/proj".into(),
        messages: vec![crate::Message::user("hi")],
        subagent_runs: vec![
            PersistedSubagentRun {
                spawn_bg_id: 3,
                label: "explore".into(),
                transcript_dir: SessionRelativePath::subagent_dir("sess-1"),
                transcript_stem: "003-explore".into(),
                finished_at: Some(SystemTime::UNIX_EPOCH),
                ..Default::default()
            },
            PersistedSubagentRun {
                spawn_bg_id: 5,
                label: "check".into(),
                transcript_dir: SessionRelativePath::subagent_dir("sess-1"),
                transcript_stem: "004-check".into(),
                released: true,
                finished_at: Some(SystemTime::UNIX_EPOCH),
                ..Default::default()
            },
            PersistedSubagentRun {
                spawn_bg_id: 6,
                label: "crashed".into(),
                transcript_dir: SessionRelativePath::subagent_dir("sess-1"),
                transcript_stem: "005-crashed".into(),
                finished_at: None,
                ..Default::default()
            },
        ],
        ..Default::default()
    })
    .save_to_path(&path, true)
    .unwrap();
    rewrite_session_json(&path, |session| {
        for run in session["subagent_runs"].as_array_mut().unwrap() {
            run["transcript_dir"] = serde_json::json!(run_dir.to_string_lossy());
            run["cwd"] = serde_json::json!("/home/me/proj");
        }
    });

    let loaded = Session::load_path(&path, true).expect("every legacy run loads");
    let runs = &loaded.state.subagent_runs;
    assert_eq!(runs.len(), 3, "every run is kept");
    assert_eq!(
        runs.iter().map(|r| r.spawn_bg_id).collect::<Vec<_>>(),
        vec![3, 5, 6],
        "the runs keep their order and ids"
    );
    assert_eq!(
        runs.iter()
            .map(|r| r.transcript_stem.as_str())
            .collect::<Vec<_>>(),
        vec!["003-explore", "004-check", "005-crashed"]
    );
    assert_eq!(
        runs.iter().map(|r| r.released).collect::<Vec<_>>(),
        vec![false, true, false]
    );
    assert_eq!(
        runs.iter()
            .map(|r| r.finished_at.is_some())
            .collect::<Vec<_>>(),
        vec![true, true, false],
        "an interrupted run's absent finish time stays absent"
    );
    for run in runs {
        assert_eq!(
            run.transcript_dir,
            SessionRelativePath::subagent_dir("sess-1")
        );
        assert_eq!(run.cwd, SessionRelativePath::default());
    }
    for (stem, text) in [("003-explore", "first"), ("004-check", "second")] {
        let run = runs
            .iter()
            .find(|r| r.transcript_stem == stem)
            .expect("the run is there");
        let transcript = run
            .load(&session_dir, true)
            .expect("the run loads")
            .expect("the run's history is there");
        assert!(
            transcript
                .state
                .transcript
                .iter()
                .any(|e| matches!(&e.kind, EntryKind::Assistant(t) if t.contains(text))),
            "{stem}'s own output came across: {:?}",
            transcript.state.transcript
        );
    }
}

/// Write a run's settled snapshot and its event trail in `dir`, as a run that
/// settled leaves them beside each other.
fn write_run_transcript(dir: &std::path::Path, stem: &str, text: &str) {
    std::fs::create_dir_all(dir).unwrap();
    Session::new(SessionState {
        model: "local://m".parse().unwrap(),
        messages: vec![crate::Message::user("task")],
        ..Default::default()
    })
    .save_to_path(&dir.join(format!("{stem}.json")), true)
    .unwrap();
    let trail = format!(
        "{}\n{}\n",
        serde_json::to_string(&crate::transcript_log::Record::Start {
            model: "local://m".into(),
            label: "explore".into(),
            prompt: "look".into(),
            ts: 0,
            attachments: Vec::new(),
        })
        .unwrap(),
        serde_json::to_string(&crate::transcript_log::Record::Text { chunk: text.into() }).unwrap(),
    );
    std::fs::write(dir.join(format!("{stem}.jsonl")), trail).unwrap();
}

/// A transcript stem is a file name, not a path: one that tries to leave the
/// session (`../..`, a separator, a dot name) resolves to nothing and loads as
/// gone — even when a file exists where joining it would have landed.
#[test]
fn a_traversing_transcript_stem_resolves_nothing_and_loads_gone() {
    let outer = tempfile::tempdir().unwrap();
    let session_dir = outer.path().join("sessions/slug");
    std::fs::create_dir_all(&session_dir).unwrap();
    // Files exactly where an unvalidated join would look.
    let escaped = outer.path().join("escape.json");
    Session::new(SessionState {
        model: "local://m".parse().unwrap(),
        messages: vec![crate::Message::user("escaped")],
        ..Default::default()
    })
    .save_to_path(&escaped, true)
    .unwrap();
    std::fs::write(outer.path().join("escape.jsonl"), "{}\n").unwrap();

    for stem in [
        "../escape",
        "../../escape",
        "..",
        ".",
        "000-explore/../../escape",
        "subagents\\escape",
        "000-explore ",
        "-slug",
        "12-short",
        "000-",
    ] {
        let run = PersistedSubagentRun {
            transcript_stem: stem.to_string(),
            ..Default::default()
        };
        assert!(
            !run.has_valid_stem(),
            "{stem:?} must not pass stem validation"
        );
        assert_eq!(
            run.resolve_transcript(&session_dir),
            None,
            "{stem:?} must not resolve a transcript"
        );
        assert!(
            matches!(run.load(&session_dir, true), Ok(None)),
            "{stem:?} must load as gone, not escape the session"
        );
    }

    // The writer's own shape is accepted.
    let valid = PersistedSubagentRun {
        transcript_stem: "003-explore-the-repo".to_string(),
        ..Default::default()
    };
    assert!(valid.has_valid_stem());
}

#[test]
fn a_session_file_holds_no_endpoint_credential() {
    let state = crate::SessionState {
        base_url: "https://fake-user:fake-pass@host.invalid/v1?key=fake-query-key".to_string(),
        ..Default::default()
    };
    let json = serde_json::to_string(&crate::Session::new(state)).unwrap();
    for secret in ["fake-user", "fake-pass", "fake-query-key"] {
        assert!(!json.contains(secret), "{json}");
    }
    assert!(json.contains("https://host.invalid/v1"), "{json}");
}
