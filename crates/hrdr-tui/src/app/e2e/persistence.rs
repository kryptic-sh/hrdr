//! Autosave and resume of the session file: what is written, when, and what
//! loads back.

use super::*;

/// Resuming a session restores the whole transcript verbatim: every entry kind,
/// in order, each with its original timestamp.
///
/// Regression: rebuilding the display from the chat `messages` dropped the
/// model's thoughts, system notices, the per-turn stats line, and `/diff`
/// output — and stamped whatever survived with the current time.
#[tokio::test]
async fn resume_restores_the_full_transcript_with_its_timestamps() {
    let mut h = Harness::new(vec![]).await;

    let t = |secs: i64| hrdr_app::time_from_unix(secs, jiff::Timestamp::now());
    let transcript = vec![
        Entry::at(EntryKind::User("hi".into()), t(1_700_000_000)),
        Entry::at(
            EntryKind::Reasoning {
                text: "thinking".into(),
                took_ms: Some(1_200),
            },
            t(1_700_000_001),
        ),
        Entry::at(EntryKind::Assistant("hello".into()), t(1_700_000_002)),
        Entry::at(
            EntryKind::Tool {
                id: "c1".into(),
                name: "shell".into(),
                args: r#"{"command":"echo hi"}"#.into(),
                result: "hi".into(),
                ok: true,
                done: true,
            },
            t(1_700_000_003),
        ),
        Entry::at(EntryKind::Stats("✓ 59 tok".into()), t(1_700_000_004)),
        Entry::at(EntryKind::Diff("+added".into()), t(1_700_000_005)),
    ];
    let state = hrdr_app::SessionState {
        name: "old chat".into(),
        model: "local://test-model".parse().unwrap(),
        base_url: h.app.state().base_url.clone(),
        cwd: h.app.current_cwd(),
        messages: vec![hrdr_agent::Message::system("sys")],
        transcript: transcript.clone(),
        ..Default::default()
    };

    h.app
        .apply_session("old-chat".to_string(), hrdr_app::Session::new(state));

    // The restored entries are the saved ones, verbatim — kinds, order, times.
    // (Entries after these are the `/resume` notices, stamped now.)
    assert_eq!(&h.app.transcript()[..transcript.len()], &transcript[..]);
}

/// A tool call still running when the session was saved restores as finished
/// and failed — nothing can complete it now, and a `done: false` block would
/// spin forever on a restored transcript.
#[tokio::test]
async fn resume_settles_a_tool_call_that_was_still_running() {
    let mut h = Harness::new(vec![]).await;
    let state = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        messages: vec![hrdr_agent::Message::system("sys")],
        transcript: vec![Entry::tool_running("c1", "shell", "{}")],
        ..Default::default()
    };
    h.app
        .apply_session("interrupted".to_string(), hrdr_app::Session::new(state));

    let EntryKind::Tool { ok, done, .. } = &h.app.transcript()[0].kind else {
        panic!("tool entry lost");
    };
    assert!(*done, "no spinner on a restored block");
    assert!(!*ok);
}

/// A thought still streaming when the session was saved restores settled, for
/// the same reason a running tool call does: nothing can close it now, so it
/// would sit as the open tail forever and the summary — which reports only
/// settled members — would never account for it.
#[tokio::test]
async fn resume_settles_a_thought_that_was_still_streaming() {
    let mut h = Harness::new(vec![]).await;
    let state = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        messages: vec![hrdr_agent::Message::system("sys")],
        transcript: vec![Entry::now(EntryKind::Reasoning {
            text: "an interrupted thought".into(),
            took_ms: None,
        })],
        ..Default::default()
    };
    h.app
        .apply_session("interrupted".to_string(), hrdr_app::Session::new(state));

    let EntryKind::Reasoning { took_ms, .. } = &h.app.transcript()[0].kind else {
        panic!("reasoning entry lost");
    };
    assert_eq!(*took_ms, Some(0), "settled with the placeholder duration");
    let screen = h.render();
    assert!(
        screen.contains("Thought for"),
        "the restored summary reads settled:\n{screen}"
    );
    assert!(
        !screen.contains("Thinking for"),
        "never the live loader, which would tick forever:\n{screen}"
    );
}

/// Cancelling a turn settles a thought left open at the tail, exactly as it
/// settles a tool call left mid-run: only the *next* event closes a reasoning
/// block, and after a cancel no next event is coming.
///
/// And it settles it with the duration the block actually ran. The entries here
/// are the live ones the stream built, so their timestamps are real open times —
/// stamping the restored path's placeholder instead would put `Thought for 0s`
/// on a thought that ran twelve seconds, which is the reason the measurement
/// lives in the reducer at all.
#[tokio::test]
async fn cancelling_settles_a_thought_left_streaming() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    // Opened twelve seconds ago, so a real elapsed is distinguishable from the
    // placeholder zero.
    let opened = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(12);
    let mut entry = Entry::at(
        EntryKind::Reasoning {
            text: "a half-finished thought".into(),
            took_ms: None,
        },
        opened,
    );
    entry.first_at_ms = Some(opened.as_millisecond());
    h.app.push_entry(entry);
    let screen = h.render();
    assert!(
        !screen.contains("Thought for") && !screen.contains("Thinking for"),
        "the thought has not settled, so the summary reports nothing:\n{screen}"
    );

    h.app.cancel_turn();

    let took = h.app.transcript().iter().find_map(|e| match &e.kind {
        EntryKind::Reasoning { took_ms, .. } => Some(*took_ms),
        _ => None,
    });
    let took = took.expect("the thought survives the cancel");
    let took = took.expect("the cancelled thought is settled");
    assert!(
        took >= 12_000,
        "settled with the elapsed it really ran, not the restore path's \
         placeholder: {took}ms"
    );
    let screen = h.render();
    assert!(
        screen.contains("Thought for"),
        "the summary reads settled after the cancel:\n{screen}"
    );
    assert!(
        !screen.contains("Thought for 0s"),
        "and not as an instant thought:\n{screen}"
    );
    assert!(
        !screen.contains("Thinking for"),
        "the loader is gone for good:\n{screen}"
    );
}

/// An auto-save persists the state the app is already holding — every entry the
/// user saw, not just the ones reconstructible from the chat messages.
#[tokio::test]
async fn autosave_persists_every_transcript_entry() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".into(),
            args: r#"{"command":"echo hi"}"#.into(),
        },
        MockReply::Text("all done".into()),
    ])
    .await;
    h.submit("run it").await;

    // The turn's stats line and the tool call are both in the state that a save
    // writes verbatim.
    let kinds = &h.app.transcript();
    assert!(
        kinds.iter().any(|e| matches!(e.kind, EntryKind::Stats(_))),
        "the per-turn stats line is part of the state"
    );
    assert!(
        kinds
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Tool { name, .. } if name == "shell")),
        "the tool call is part of the state"
    );
    assert!(
        h.app.state().is_saveable(),
        "a user message makes it saveable"
    );
}

/// The status bar's token counters survive a save/resume: cumulative in/out and
/// the last call's context size come back, rather than restarting at zero.
#[tokio::test]
async fn resume_restores_the_status_bar_token_counters() {
    let mut h = Harness::new(vec![MockReply::Text("hello".into())]).await;
    h.submit("hi").await;

    let usage = h.app.state().usage.clone();
    assert!(
        usage.tokens_in > 0 && usage.tokens_out > 0,
        "turn accumulated tokens"
    );
    assert!(usage.last().is_some(), "turn reported usage");

    let mut h2 = Harness::new(vec![]).await;
    assert_eq!(
        h2.app.state().usage.tokens_in,
        0,
        "fresh app starts at zero"
    );
    let state = hrdr_app::SessionState {
        cwd: h2.app.current_cwd(),
        messages: vec![hrdr_agent::Message::system("sys")],
        transcript: h.app.transcript().clone(),
        usage: usage.clone(),
        ..Default::default()
    };
    h2.app
        .apply_session("chat".to_string(), hrdr_app::Session::new(state));

    assert_eq!(h2.app.state().usage.tokens_in, usage.tokens_in);
    assert_eq!(h2.app.state().usage.tokens_out, usage.tokens_out);
    assert_eq!(
        h2.app.state().usage.last(),
        usage.last(),
        "context size restored"
    );
}

/// A session's saved `context_window` fills in the status bar's "of Y" only
/// when the live endpoint hasn't already told us the real one.
#[tokio::test]
async fn a_saved_context_window_never_clobbers_the_probed_one() {
    let mut h = Harness::new(vec![]).await;
    let probed = h.app.state().usage.context_window;
    assert!(probed.is_some(), "the harness config sets a context window");

    let cwd = h.app.current_cwd();
    let model = h.app.state().model.clone();
    let session = |window: Option<u32>| {
        hrdr_app::Session::new(hrdr_app::SessionState {
            cwd: cwd.clone(),
            model: model.clone(),
            messages: vec![hrdr_agent::Message::system("sys")],
            usage: hrdr_app::SessionUsage {
                context_window: window,
                ..Default::default()
            },
            ..Default::default()
        })
    };

    // A stale saved window loses to the one we already know.
    h.app.apply_session("chat".to_string(), session(Some(999)));
    assert_eq!(
        h.app.state().usage.context_window,
        probed,
        "probed window wins"
    );

    // With none known, the saved one fills in.
    h.app.state_mut().usage.context_window = None;
    h.app.apply_session("chat".to_string(), session(Some(999)));
    assert_eq!(
        h.app.state().usage.context_window,
        Some(999),
        "saved window fills the gap"
    );
}

/// What the agent does when it commits a round: leave its history in its slot
/// and return the event that says so.
fn committed(h: &Harness, messages: Vec<hrdr_agent::Message>) -> hrdr_agent::AgentEvent {
    let slot = h.app.agent.history_slot();
    slot.arm();
    let count = messages.len();
    slot.publish(&std::sync::Arc::new(messages));
    hrdr_agent::AgentEvent::History { messages: count }
}

/// Mid-turn durability: a `History` snapshot (emitted after each committed
/// tool round) persists the session *while the turn is still running* — the
/// regular autosave can't (the turn holds the agent lock). A crash mid-turn
/// then loses at most the round in flight.
#[tokio::test]
async fn history_snapshot_persists_the_session_mid_turn() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;

    // Simulate a running turn: the turn task would hold the agent lock; here
    // the flag alone shows the regular autosave path is not what saves us.
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.push_entry(Entry::user("do the thing"));
    let snapshot = vec![
        hrdr_agent::Message::user("do the thing"),
        hrdr_agent::Message::assistant("on it"),
    ];
    let event = committed(&h, snapshot.clone());
    h.inject(event);

    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("the mid-turn snapshot assigned a session id");
    let loaded = hrdr_app::Session::load(&h.app.current_cwd(), &id, true)
        .expect("session file written mid-turn");
    assert_eq!(
        loaded.state.messages.len(),
        snapshot.len(),
        "the snapshot's messages were persisted"
    );
}

/// A tool round that only adds messages appends them to the round journal and
/// leaves the session `.json` untouched; a load still sees every message. A
/// history the round did not simply extend — a compaction rewrote it — gets a
/// full save, which folds the journal in and removes it.
#[tokio::test]
async fn a_growing_history_journals_rounds_and_a_rewrite_saves_whole() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let first = vec![
        hrdr_agent::Message::user("do the thing"),
        hrdr_agent::Message::assistant("on it"),
    ];
    let event = committed(&h, first.clone());
    h.inject(event);
    h.save_drain().await;
    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("the first round minted an id");
    let cwd = h.app.current_cwd();
    let json = hrdr_app::session_file_path(&cwd, &id);
    let journal = json.with_file_name(format!("{id}.rounds"));
    let written = std::fs::read(&json).unwrap();
    assert!(!journal.exists(), "the first round is a full save");

    let mut grown = first.clone();
    grown.push(hrdr_agent::Message::assistant("step two"));
    grown.push(hrdr_agent::Message::assistant("step three"));
    let event = committed(&h, grown.clone());
    h.inject(event);
    h.save_drain().await;
    assert_eq!(
        std::fs::read(&json).unwrap(),
        written,
        "the .json was not rewritten"
    );
    assert!(journal.exists(), "the round went to the journal");
    let loaded = hrdr_app::Session::load(&cwd, &id, true).unwrap();
    assert_eq!(loaded.state.messages.len(), grown.len());

    // Longer than what the app holds, so only the anchor tells it apart from
    // a round that appended.
    let compacted = vec![
        hrdr_agent::Message::user("summary of what came before"),
        hrdr_agent::Message::assistant("carrying on"),
        hrdr_agent::Message::assistant("step a"),
        hrdr_agent::Message::assistant("step b"),
        hrdr_agent::Message::assistant("step c"),
    ];
    assert!(compacted.len() > grown.len());
    let event = committed(&h, compacted.clone());
    h.inject(event);
    h.save_drain().await;
    assert!(!journal.exists(), "a rewritten history is saved whole");
    let loaded = hrdr_app::Session::load(&cwd, &id, true).unwrap();
    assert_eq!(
        loaded.state.messages[0].content.as_deref(),
        Some("summary of what came before")
    );
    assert_eq!(loaded.state.messages.len(), compacted.len());
}

#[tokio::test]
async fn session_write_path_style_save_done_keeps_spawn_preference() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let cwd = h.app.current_cwd();
    let id = "path-style-failure";
    h.app.state_mut().id = Some(id.into());
    let path = hrdr_app::session_file_path(&cwd, id);
    std::fs::create_dir_all(&path).unwrap();
    for style in [true, false] {
        h.app.cfg.unix_style_paths = style;
        h.app
            .persist_mid_turn(&[hrdr_agent::Message::user(r"raw\message")]);
        assert!(h.app.save_in_flight);
        h.app
            .persist_mid_turn(&[hrdr_agent::Message::user(r"pending\message")]);
        assert!(h.app.pending_save.is_some());
        h.app.cfg.unix_style_paths = !style;
        h.wait_for("first failed save", |msg| {
            matches!(msg, TurnMsg::SaveDone { .. })
        })
        .await;
        assert_eq!(
            h.app.session_save_error.as_deref(),
            Some(format!("writing {}", hrdr_tools::display_path(&path, style)).as_str())
        );
        assert!(h.app.save_in_flight, "pending snapshot was promoted");
        assert!(h.app.pending_save.is_none());
        h.wait_for("pending failed save", |msg| {
            matches!(msg, TurnMsg::SaveDone { .. })
        })
        .await;
        assert_eq!(
            h.app.session_save_error.as_deref(),
            Some(format!("writing {}", hrdr_tools::display_path(&path, !style)).as_str())
        );
        assert!(!h.app.save_in_flight);
        assert_eq!(h.app.state().cwd, cwd);
        assert_eq!(
            h.app.state().messages[0].content.as_deref(),
            Some(r"pending\message")
        );
        assert!(path.is_dir());
    }
}

/// A `/resume` of a session another live instance holds open refuses to open it
/// directly, but arms an offer to open a forked copy — and pressing `f` mints
/// the copy, swaps it in as the active session, and leaves the busy original
/// untouched. Esc-style cancel (any other key) just clears the offer.
#[tokio::test]
async fn a_busy_resume_offers_a_fork_that_f_accepts() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let cwd = h.app.current_cwd();

    // A saved session that a *different* live instance holds open.
    let st = hrdr_app::SessionState {
        name: "Other".into(),
        cwd: cwd.clone(),
        model: "local://test-model".parse().unwrap(),
        messages: vec![hrdr_agent::Message::user("hello there")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&st, true).unwrap().unwrap();
    let busy_id = outcome.id.clone();
    // The other instance's grip on the source — keep it held for the whole test.
    let _other = outcome.open_lock.expect("first save takes the open-lock");
    let path = hrdr_app::session_file_path(&cwd, &busy_id);

    // Explicit /resume of the busy session: refuses to open, arms the fork offer.
    h.app.resume_locked_path(busy_id.clone(), &path);
    assert!(
        h.app.pending_fork.is_some(),
        "a busy /resume arms the fork offer"
    );
    // The active session is unchanged (no id yet — nothing was resumed).
    assert!(
        h.app.state().id.is_none(),
        "the busy session was not swapped in"
    );

    // Press `f`: fork the copy and swap it in.
    h.press(KeyCode::Char('f'));
    assert!(h.app.pending_fork.is_none(), "the offer was consumed");

    let new_id = h
        .app
        .state()
        .id
        .clone()
        .expect("the fork became the active session");
    assert_ne!(
        new_id, busy_id,
        "the active session is the fork, not the busy original"
    );
    assert!(
        h.app.state().name.ends_with(" (fork)"),
        "the fork carries a ' (fork)' name: {}",
        h.app.state().name
    );
    assert_eq!(
        h.app.state().messages.len(),
        1,
        "the fork copied the source's conversation"
    );

    // The busy original is untouched: still its old name, still locked.
    let src = hrdr_app::Session::load(&cwd, &busy_id, true).expect("source file intact");
    assert_eq!(src.state.name, "Other", "source not renamed by the fork");
    match hrdr_app::Session::open_path(&path, true) {
        Err(hrdr_app::OpenError::Busy { .. }) => {}
        other => panic!("source's open-lock was disturbed: {other:?}"),
    }
}

/// A Ctrl+C that declines the offer is not the first or second of the two that quit.
#[tokio::test]
async fn a_ctrl_c_at_a_busy_resume_offer_leaves_quitting_disarmed() {
    let mut h = Harness::new(vec![]).await;
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    h.app.on_key(ctrl_c);
    assert!(h.app.quit_armed);
    h.app.pending_fork = Some(("busy".to_string(), h._tmp.path().join("busy.json")));
    h.app.on_key(ctrl_c);
    assert!(h.app.pending_fork.is_none(), "declined");
    assert!(!h.app.quit_armed && !h.app.should_quit);
}

/// A non-confirming key cancels the fork offer without forking.
#[tokio::test]
async fn a_busy_resume_offer_is_cancelled_by_any_other_key() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let cwd = h.app.current_cwd();

    let st = hrdr_app::SessionState {
        name: "Other".into(),
        cwd: cwd.clone(),
        model: "local://test-model".parse().unwrap(),
        messages: vec![hrdr_agent::Message::user("hello there")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&st, true).unwrap().unwrap();
    let busy_id = outcome.id.clone();
    let _other = outcome.open_lock.expect("first save takes the open-lock");
    let path = hrdr_app::session_file_path(&cwd, &busy_id);

    h.app.resume_locked_path(busy_id.clone(), &path);
    assert!(h.app.pending_fork.is_some());

    // Esc cancels: the offer clears and nothing is forked or swapped in.
    h.press(KeyCode::Esc);
    assert!(h.app.pending_fork.is_none(), "Esc cleared the offer");
    assert!(h.app.state().id.is_none(), "nothing was resumed or forked");
}

/// The app's state is the session file's payload: a turn's autosave writes it
/// to disk, and loading it back yields the same transcript, usage and identity —
/// no conversion layer in between.
#[tokio::test]
async fn autosave_writes_the_state_and_it_loads_back_identically() {
    let _data_home = isolated_data_home();

    let mut h = Harness::new(vec![MockReply::TextWithReasoning {
        reasoning: "think".into(),
        text: "**done**".into(),
    }])
    .await;
    h.submit("run it").await;
    // The save is written off-thread; wait for its SaveDone so the load below
    // reads the turn's state, not the first (mint) write.
    h.save_drain().await;

    // The turn-end autosave assigned an id and wrote the file.
    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("autosave assigned a session id");
    let loaded =
        hrdr_app::Session::load(&h.app.current_cwd(), &id, true).expect("session file written");

    // The transcript is rebuilt from the sibling jsonl — the fold of the agent's
    // event stream — so what persists is the model's own output: the user turn,
    // its reasoning, its reply (none of which, save the user turn, exists in
    // `messages`). Frontend chrome — the welcome Header, the per-turn Stats line,
    // "session saved as …" notices — is display-only and never written, so it does
    // NOT come back.
    //
    // Per-entry timestamps are NOT preserved: a jsonl line has a time (`at_ms`),
    // but the fold does not read it, so a rebuilt entry is stamped at fold time.
    // Content is what the fold preserves.
    let saved = &loaded.state.transcript;
    let kinds: Vec<&EntryKind> = saved.iter().map(|e| &e.kind).collect();
    assert!(
        matches!(
            kinds.as_slice(),
            [EntryKind::User(u), EntryKind::Reasoning { .. }, EntryKind::Assistant(a)]
                if u == "run it" && a.contains("done")
        ),
        "the event fold — user, reasoning, reply — round-trips in order: {kinds:?}"
    );
    // None of the frontend chrome is on disk — it is not part of the event fold.
    assert!(
        !saved.iter().any(|e| matches!(
            e.kind,
            EntryKind::Notice(_) | EntryKind::Stats(_) | EntryKind::Header
        )),
        "no chrome (notice/stats/header) persisted: {kinds:?}"
    );

    // …as did the status bar's counters and the session's identity.
    assert_eq!(loaded.state.usage, h.app.state().usage);
    assert_eq!(loaded.state.model, h.app.state().model);
    assert_eq!(
        loaded.state.id.as_deref(),
        Some(id.as_str()),
        "id from the file name"
    );
    assert_eq!(loaded.state.messages.len(), 3, "system + user + assistant");
}

/// The session save runs off the UI thread: a turn's end-of-turn handling
/// returns BEFORE its save lands, and the file catches up once the save
/// task's `SaveDone` is drained.
///
/// Regression against Slice 3: `persist_mid_turn`/`autosave` used to
/// `serde_json::to_string` + atomically write the whole session on the UI
/// thread, so by the time a turn settled the file was already current. The
/// write now runs on a spawned task behind a latest-wins coalescer — the
/// turn-end code must not wait for it (that is the stall being removed), and
/// the snapshot reaches disk via the `SaveDone` the task posts.
#[tokio::test]
async fn session_save_lands_off_thread_after_the_turn() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("done".into())]).await;
    h.submit("do the thing").await;

    let id = h.app.state().id.clone().expect("the turn minted an id");
    let cwd = h.app.current_cwd();

    // The turn-end handling (submit's pump) returned without waiting for the
    // save: the last snapshot is still queued on the coalescer, not on disk.
    assert!(
        h.app.save_in_flight || h.app.pending_save.is_some(),
        "the turn settled before its save landed"
    );

    // Drain until the save's SaveDone is processed — the file is written by
    // then.
    h.save_drain().await;
    assert!(
        !h.app.save_in_flight && h.app.pending_save.is_none(),
        "the coalescer drained every queued save"
    );
    let loaded = hrdr_app::Session::load(&cwd, &id, true).expect("the save landed");
    assert!(
        loaded.state.messages.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|c| c.contains("do the thing"))),
        "the user message reached disk"
    );
    assert!(
        loaded
            .state
            .messages
            .iter()
            .any(|m| m.content.as_deref().is_some_and(|c| c.contains("done"))),
        "the assistant reply reached disk"
    );
}

/// The shared sub-agent transcript cell starts empty (no id yet) and is
/// repointed at the session's dir once the first autosave assigns an id.
#[tokio::test]
async fn autosave_populates_the_child_transcript_dir() {
    let _data_home = isolated_data_home();

    let mut h = Harness::new(vec![MockReply::Text("done".into())]).await;
    // Before any save there is no id, so the cell stays empty.
    assert!(
        h.app.subagent_dir.lock().unwrap().is_none(),
        "cell empty until an id is assigned"
    );

    h.submit("go").await;

    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("autosave assigned a session id");
    let want = h
        .app
        .sessions
        .child_transcript_dir(&h.app.current_cwd(), &id);
    assert_eq!(
        *h.app.subagent_dir.lock().unwrap(),
        Some(want),
        "cell points at the session's sub-agent dir after autosave"
    );

    // `/clear` detaches the session, so the cell must be reset too — otherwise
    // the next session's early sub-agents would misfile into this dir.
    h.app.clear_all();
    assert!(
        h.app.subagent_dir.lock().unwrap().is_none(),
        "clear_all resets the sub-agent transcript cell"
    );
}

/// The session id — and so the sub-agent transcript dir — must exist before the
/// turn's first tool batch runs, not after it.
///
/// The id used to be assigned only when the agent emitted its first `History`
/// event, which lands *after* that round's tools have already executed. A
/// brand-new session's first delegated `task` therefore spawned with an empty dir
/// cell and its transcript was silently dropped — exactly the crash the
/// transcript exists to survive.
#[tokio::test]
async fn the_first_turn_reserves_the_session_id_before_any_tool_can_run() {
    let _data_home = isolated_data_home();

    let mut h = Harness::new(vec![MockReply::Text("done".into())]).await;
    assert!(h.app.state().id.is_none(), "a fresh session has no id");
    assert!(h.app.subagent_dir.lock().unwrap().is_none());

    // Send the message but do NOT pump: the turn has been launched and nothing
    // the agent produces has been processed yet — the same instant a first-round
    // `task` tool call would spawn its sub-agent.
    h.type_str("go");
    h.press(KeyCode::Enter);

    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("the id is reserved at turn start, before the agent runs");
    assert_eq!(
        *h.app.subagent_dir.lock().unwrap(),
        Some(
            h.app
                .sessions
                .child_transcript_dir(&h.app.current_cwd(), &id)
        ),
        "a sub-agent spawned in the first round already has somewhere to write"
    );

    h.pump().await;
    assert_eq!(
        h.app.state().id.as_deref(),
        Some(id.as_str()),
        "id is stable"
    );
}

/// An **empty** turn — the kind a `!command`'s output or a finished background task
/// rides in on — carries no message of its own, so it must not mint a session named
/// after one.
///
/// Regression: `launch_turn("")` reserved a session id, which seeds the saved mirror
/// with `Message::user("")`. `is_saveable()` sees a user message and writes the file;
/// under `session_naming = "msg"` that blank first message is the name — so running
/// `!ls` as the first thing in a fresh project left a `session.json` whose opening
/// turn is empty.
#[tokio::test]
async fn an_empty_turn_does_not_mint_a_blank_session() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    assert!(h.app.state().id.is_none(), "nothing saved yet");

    // What the background wake does once a `!command` ends: the delivery is
    // already in the agent's history, and an empty turn hands it to the model.
    h.app.reserve_session_id("");
    assert!(
        h.app.state().id.is_none(),
        "an empty turn reserves no session"
    );
    assert!(
        h.app.state().messages.is_empty(),
        "and seeds no blank user message into the saved conversation"
    );

    // A real message still does, exactly as before.
    h.app.reserve_session_id("read the config");
    assert!(h.app.state().id.is_some(), "a real turn reserves one");
}

/// `reserve_session_id` claims the session id on the caller's thread — so the
/// sub-agent transcript dir is named before the turn runs — but writes the
/// file off-thread, so the first Enter no longer blocks the UI on the disk
/// (the mint is synchronous; the serialize + two-fsync write is not). The
/// write still lands, and under the CURRENT cwd's slug, not the empty one a
/// brand-new state carries.
#[tokio::test]
async fn reserve_session_id_defers_the_first_write_off_thread() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;

    h.app.reserve_session_id("first message");
    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("the id is claimed synchronously");
    // The write is off-thread; wait for it to land before reading the file.
    h.app.await_saves().await.expect("saves should succeed");
    let loaded = hrdr_app::Session::load(&h.app.current_cwd(), &id, true)
        .expect("session file written after the deferred save");
    assert_eq!(
        loaded
            .state
            .messages
            .first()
            .and_then(|m| m.content.as_deref()),
        Some("first message"),
        "the seeded mirror round-trips"
    );
}

#[tokio::test]
async fn done_reasserts_the_durable_session_id_after_a_busy_refresh() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;

    // The reservation refreshes the durable id while a turn owns the agent mutex,
    // so the refresh is queued on the pending handover rather than waiting on
    // the running turn.
    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.reserve_session_id("keep this conversation together");
    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("reservation assigned a durable session id");
    assert_ne!(
        guard.session_id(),
        id,
        "the busy refresh leaves the agent on its construction id"
    );
    drop(guard);

    // A queued steer can launch another turn immediately from `Done`; its request
    // must see the durable id rather than the stale construction id.
    h.app.registry.enqueue(
        hrdr_agent::MAIN_KEY,
        hrdr_agent::Envelope::user(hrdr_agent::Steer::plain("continue")),
    );
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.finish_turn();

    assert_eq!(
        h.app.agent.lock().await.session_id(),
        id,
        "Done repairs the skipped refresh before launching queued steering"
    );
}

// ---------------------------------------------------------------------------
// Autosave on quit/cancel mid-turn
// ---------------------------------------------------------------------------

/// Pump the turn channel until a streamed chunk of assistant text has landed
/// in the transcript, then stop — proof that the agent already pushed the
/// user message into its own history (that happens synchronously, before any
/// network I/O) and that a partial reply is now visible, without waiting for
/// the turn to actually finish.
async fn pump_until_partial_reply(h: &mut Harness) {
    loop {
        let msg = h.rx.recv().await.expect("the mock server always replies");
        h.app.on_turn_msg(msg);
        if h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Assistant(t) if t.contains("partial")))
        {
            return;
        }
    }
}

/// Cancelling a running turn (Ctrl+C, Esc) autosaves immediately: the user's
/// message and whatever partial reply had streamed in before the cancel must
/// reach disk, since no `Done` will ever arrive to trigger the usual
/// end-of-turn autosave.
///
/// Regression: `cancel_turn` cleared the turn state and dropped the queue but
/// never called `autosave` — a turn cancelled mid-stream vanished from the
/// session file entirely.
#[tokio::test]
async fn cancelling_a_turn_autosaves_the_in_progress_transcript() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::MultiChunk(vec![
        "partial ".into(),
        "reply".into(),
    ])])
    .await;

    h.type_str("investigate the bug");
    h.press(KeyCode::Enter);
    assert!(h.app.running(), "the turn is in flight");
    pump_until_partial_reply(&mut h).await;

    h.app.cancel_turn();
    assert!(!h.app.running(), "cancelled");
    // `cancel_turn`'s save is best-effort (it `try_lock`s and skips while the
    // just-aborted turn task still holds the agent lock). Await the reap to
    // release it, then save — the deterministic equivalent of the catch-up save
    // a later checkpoint performs.
    h.app.reap_cancelled_turn().await;
    h.app.autosave();
    // The save is written off-thread; wait for its SaveDone before reading
    // the file.
    h.save_drain().await;

    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("cancel_turn autosaved and assigned a session id");
    let loaded =
        hrdr_app::Session::load(&h.app.current_cwd(), &id, true).expect("session file written");
    assert!(
        loaded
            .state
            .transcript
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t == "investigate the bug")),
        "the user's message survives the cancel"
    );
    assert!(
        loaded
            .state
            .transcript
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Assistant(t) if t.contains("partial"))),
        "the partial reply survives the cancel"
    );
}

/// Quitting mid-turn (Ctrl+Q, double Ctrl+C, `/exit`)
/// must not lose the in-progress transcript either: `App::request_quit`
/// cancels the running turn first (which autosaves) before arming
/// `should_quit`.
///
/// Regression: every quit path set `should_quit` directly, so the running
/// turn's background task — and the visible message + partial reply it
/// carried — was simply abandoned, and nothing ever autosaved it.
#[tokio::test]
async fn quitting_mid_turn_autosaves_the_in_progress_transcript() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::MultiChunk(vec![
        "partial ".into(),
        "reply".into(),
    ])])
    .await;

    h.type_str("investigate the bug");
    h.press(KeyCode::Enter);
    pump_until_partial_reply(&mut h).await;

    // Ctrl+Q: an immediate, deliberate quit while a turn is running.
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
    assert!(h.app.should_quit, "Ctrl+Q arms the quit");
    assert!(!h.app.running(), "the in-flight turn was cancelled first");

    // Finish the quit exactly as the run loop does on `should_quit`: reap the
    // cancelled turn (which releases the agent lock), then the graceful-exit
    // save, which writes the clean-shutdown marker to disk.
    h.app.reap_cancelled_turn().await;
    h.app
        .save_on_graceful_exit()
        .await
        .expect("graceful exit save should succeed");

    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("quitting mid-turn autosaved and assigned a session id");
    let loaded =
        hrdr_app::Session::load(&h.app.current_cwd(), &id, true).expect("session file written");
    assert!(
        loaded
            .state
            .transcript
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t == "investigate the bug")),
        "the user's message survives the quit"
    );
    assert!(
        loaded
            .state
            .transcript
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Assistant(t) if t.contains("partial"))),
        "the partial reply survives the quit"
    );
}

/// A session with one save being written and, if `queued`, a newer one, under the name
/// "renamed", waiting for it. Returns its id and file.
async fn a_session_being_saved(queued: bool) -> (Harness, String, std::path::PathBuf) {
    let mut h = late_ends::after_first_turn(vec![MockReply::Text("hi".to_string())]).await;
    h.save_drain().await;
    let id = h.app.state().id.clone().expect("saved");
    let path = hrdr_app::session_file_path(&h.app.state().cwd, &id);
    h.app.enqueue_save();
    if queued {
        h.app.state_mut().name = "renamed".to_string();
        h.app.enqueue_save();
    }
    assert!(h.app.save_in_flight);
    assert_eq!(h.app.pending_save.is_some(), queued);
    (h, id, path)
}

/// The newer save waits for the one being written, and by then `/new` has left the
/// session.
#[tokio::test]
async fn a_new_session_during_a_save_keeps_the_newer_one_of_the_old_session() {
    let _data_home = isolated_data_home();
    let (mut h, _, left) = a_session_being_saved(true).await;
    h.app.clear_all();
    h.app.await_saves().await.expect("both saves land");
    let file: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&left).unwrap()).unwrap();
    assert_eq!(file["name"], "renamed");
    assert!(h.app.state().id.is_none(), "the new session has no file");
}

/// Our own lock is no other window, and it is held until the last save is written.
#[tokio::test]
async fn resuming_the_session_just_left_says_that_it_is_still_being_saved() {
    let _data_home = isolated_data_home();
    for queued in [false, true] {
        let (mut h, id, path) = a_session_being_saved(queued).await;
        h.app.clear_all();
        assert!(
            matches!(
                hrdr_app::Session::open_path(&path, false),
                Err(hrdr_app::OpenError::Busy { .. })
            ),
            "nobody else opens it, queued: {queued}"
        );
        h.app.resume_locked_path(id.clone(), &path);
        let said = h.app.toasts.last_body().unwrap_or_default();
        assert!(said.contains("is still being saved"), "{said}");
        assert!(h.app.pending_fork.is_none(), "no copy is offered");
        let refused = h
            .app
            .resume_locked_path_origin(id.clone(), &path, true)
            .expect_err("the hub is told");
        assert!(refused.contains("is still being saved"), "{refused}");

        h.app.await_saves().await.expect("the saves land");
        h.app.resume_locked_path(id.clone(), &path);
        assert_eq!(h.app.state().id, Some(id), "free again, queued: {queued}");
    }
}

/// The save being written can be of a session left before this one, which has none.
#[tokio::test]
async fn a_session_without_a_save_is_free_as_soon_as_it_is_left() {
    let _data_home = isolated_data_home();
    let (mut h, _, first) = a_session_being_saved(false).await;
    let (_, second) = jail_resume::save_jailed_session(&h, "another");
    let (session, lock) = hrdr_app::Session::open_path(&second, false).expect("free");
    h.app.clear_all();
    h.app.active_lock = Some(lock);
    *h.app.state_mut() = session.state;
    h.app.state_mut().id = Some("another".to_string());
    h.app.clear_all();
    assert!(hrdr_app::Session::open_path(&second, false).is_ok());
    assert!(
        hrdr_app::Session::open_path(&first, false).is_err(),
        "the first is still being saved"
    );
    h.app.await_saves().await.expect("the save lands");
    assert!(hrdr_app::Session::open_path(&first, false).is_ok());
}

/// We hold the lock of a session that the jailed-resume question is about as well,
/// and nothing of it is being saved.
#[tokio::test]
async fn a_session_locked_for_another_reason_is_not_said_to_be_saved() {
    let _data_home = isolated_data_home();
    let (mut h, _, _) = a_session_being_saved(false).await;
    let (id, path) = jail_resume::save_jailed_session(&h, "asked about");
    let _lock = hrdr_app::Session::open_path(&path, false).expect("free");
    let refused = h
        .app
        .resume_locked_path_origin(id, &path, true)
        .expect_err("it is locked");
    assert!(!refused.contains("is still being saved"), "{refused}");
}

/// The first save of a session holds the name for it. It can be the one that waits
/// when `/new` leaves the session.
#[tokio::test]
async fn a_new_session_during_a_save_keeps_the_first_one_of_a_session_with_its_name() {
    let _data_home = isolated_data_home();
    let mut h = late_ends::after_first_turn(vec![MockReply::Text("hi".to_string())]).await;
    h.save_drain().await;
    h.app.enqueue_save();
    h.app.clear_all();
    h.app.reserve_session_id("a short one");
    let id = h.app.state().id.clone().expect("named");
    let path = hrdr_app::session_file_path(&h.app.state().cwd, &id);
    assert!(h.app.pending_reservation.is_some(), "its save waits");

    h.app.clear_all();
    assert!(h.app.pending_reservation.is_none());
    assert!(
        h.app.left_saves.last().unwrap().reserved(),
        "the name is held until the file is there"
    );
    h.app.await_saves().await.expect("both saves land");
    assert!(path.exists());
}
