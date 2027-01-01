//! Watched file changes: which pane a change is shown in.

use super::*;

/// Watched-file changes during a turn emit concise notice lines (`changed`,
/// `created`, `deleted`) plus unified diffs attributed to the in-flight tool or
/// to the turn, skip `WALK_SKIP_DIRS`, dedupe native `edit`/`write`/`replace`
/// changes, and coalesce rapid bursts via debounce.
#[tokio::test]
async fn watched_file_changes_emit_notices_and_diffs_in_transcript_and_dedupe_native_edits() {
    let mut h = Harness::new(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let tracked = root.join("src/app.rs");
    std::fs::create_dir_all(tracked.parent().unwrap()).unwrap();
    std::fs::write(&tracked, "fn main() {\n    println!(\"old\");\n}\n").unwrap();

    let doomed = root.join("obsolete.txt");
    std::fs::write(&doomed, "remove me\n").unwrap();

    let skipped = root.join("target/debug/out.txt");
    std::fs::create_dir_all(skipped.parent().unwrap()).unwrap();
    std::fs::write(&skipped, "build artifact\n").unwrap();

    // Point the app at the temp workspace and start a turn baseline.
    h.app.apply_cwd_view(root);
    h.app.file_watch.begin_turn();

    // 1. Native `edit` change is deduped — no duplicate watcher notice or diff.
    h.app.apply_event(hrdr_agent::AgentEvent::ToolStart {
        id: "edit-1".to_string(),
        name: "edit".to_string(),
        args: r#"{"path":"src/app.rs"}"#.to_string(),
    });
    std::fs::write(&tracked, "fn main() {\n    println!(\"native\");\n}\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    h.app.apply_event(hrdr_agent::AgentEvent::ToolEnd {
        id: "edit-1".to_string(),
        name: "edit".to_string(),
        result: "Replaced 1 occurrence(s) in src/app.rs\n--- a/src/app.rs\n+++ b/src/app.rs\n"
            .to_string(),
        ok: true,
    });
    // Delayed watcher event after native edit is also deduped.
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(!h.app.flush_due_file_watch(
        std::time::Instant::now() + hrdr_app::WATCH_DEBOUNCE + std::time::Duration::from_millis(10),
    ));

    // 2. Created + deleted + binary files outside any active tool call (turn-attributed).
    // Before the `shell` call below: a write seen just after a call ends is put
    // down to that call.
    let created = root.join("added.txt");
    std::fs::write(&created, "one\ntwo\n").unwrap();
    std::fs::remove_file(&doomed).unwrap();
    let binary = root.join("blob.bin");
    std::fs::write(&binary, [0u8, 1, 2, 3]).unwrap();

    h.app.on_turn_msg(TurnMsg::FileWatchEvents(vec![
        created.clone(),
        doomed.clone(),
        binary.clone(),
    ]));
    assert!(h.app.file_watch_deadline().is_some());
    assert!(h.app.flush_due_file_watch(
        std::time::Instant::now() + hrdr_app::WATCH_DEBOUNCE + std::time::Duration::from_millis(10),
    ));

    // 3. Subsequent `shell` edit to the same file + skipped `target/` write.
    h.app.apply_event(hrdr_agent::AgentEvent::ToolStart {
        id: "sh-1".to_string(),
        name: "shell".to_string(),
        args: r#"{"command":"sed -i 's/native/shell/' src/app.rs"}"#.to_string(),
    });
    std::fs::write(&tracked, "fn main() {\n    println!(\"shell\");\n}\n").unwrap();
    std::fs::write(&skipped, "updated build artifact\n").unwrap();
    h.app.on_turn_msg(TurnMsg::FileWatchEvents(vec![
        tracked.clone(),
        skipped.clone(),
    ]));
    // Index is invalidated when FileWatchEvents arrives.
    assert!(h.app.file_index_dirty);
    h.app.apply_event(hrdr_agent::AgentEvent::ToolEnd {
        id: "sh-1".to_string(),
        name: "shell".to_string(),
        result: "exit 0".to_string(),
        ok: true,
    });

    let transcript = h.app.panes.main().transcript();
    let systems: Vec<&str> = transcript
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::System(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    let diffs: Vec<&str> = transcript
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::Diff(d) => Some(d.as_str()),
            _ => None,
        })
        .collect();

    assert!(
        systems.contains(&"[shell] changed src/app.rs (+1 −1)"),
        "expected shell change notice, got: {systems:?}"
    );
    assert!(
        systems.contains(&"[turn] created added.txt (2 lines)"),
        "expected created notice, got: {systems:?}"
    );
    assert!(
        systems.contains(&"[turn] deleted obsolete.txt"),
        "expected deleted notice, got: {systems:?}"
    );
    assert!(
        systems.contains(&"[turn] created blob.bin (binary)"),
        "expected binary notice-only, got: {systems:?}"
    );
    assert!(
        !systems.iter().any(|s| s.contains("target/debug/out.txt")),
        "WALK_SKIP_DIRS path must not appear: {systems:?}"
    );
    assert!(
        diffs
            .iter()
            .any(|d| d.contains("-    println!(\"native\");")
                && d.contains("+    println!(\"shell\");")),
        "expected unified diff against post-edit baseline, got: {diffs:?}"
    );
    assert!(
        !diffs.iter().any(|d| d.contains("blob.bin")),
        "binary file must not emit a diff: {diffs:?}"
    );
}

/// Every watched-file notice in `transcript`, in order.
fn watched_notices(transcript: &[Entry]) -> Vec<&str> {
    transcript
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::System(s) => Some(s.as_str()),
            _ => None,
        })
        .collect()
}

/// A watched-file test workspace with one tracked file, the app pointed at it
/// and a main turn's baseline taken.
fn watched_workspace(h: &mut Harness) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let tracked = dir.path().join("notes.txt");
    std::fs::write(&tracked, "one\n").unwrap();
    h.app.apply_cwd_view(dir.path());
    h.app.file_watch.begin_turn();
    (dir, tracked)
}

/// The instant a watched change made now has finished its debounce.
fn after_debounce() -> std::time::Instant {
    std::time::Instant::now() + hrdr_app::WATCH_DEBOUNCE + std::time::Duration::from_millis(10)
}

/// A sub-agent's file changes belong to its own pane. Its native `edit` is
/// already shown by its own tool block, so the watcher says nothing about it
/// anywhere — even when the debounce comes due before any frame has synced the
/// panes; a change its `shell` made is noticed in its pane. The main pane,
/// whose turn is running, hears about neither.
#[tokio::test]
async fn a_subagent_edit_shows_in_its_own_pane_and_not_in_mains() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.sync_panes();

    // Native edit, recorded on the sub-agent's entry the way its run records
    // it, with no pane sync between the write and the debounce flush.
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-1".to_string(),
            name: "edit".to_string(),
            args: r#"{"path":"notes.txt"}"#.to_string(),
        },
    );
    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(
        !h.app.flush_due_file_watch(after_debounce()),
        "an in-flight sub-agent edit is not flushed"
    );
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolEnd {
            id: "call-1".to_string(),
            name: "edit".to_string(),
            result: "--- a/notes.txt\n+++ b/notes.txt\n".to_string(),
            ok: true,
        },
    );
    h.app.sync_panes();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(!h.app.flush_due_file_watch(after_debounce()));

    // A shell write, flushed by the debounce while the call is still running.
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-2".to_string(),
            name: "shell".to_string(),
            args: r#"{"command":"echo three > notes.txt"}"#.to_string(),
        },
    );
    std::fs::write(&tracked, "three\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(h.app.flush_due_file_watch(after_debounce()));

    let sub = h.app.panes.pane_for(sub_key).unwrap().transcript();
    assert_eq!(
        watched_notices(sub),
        vec!["[shell] changed notes.txt (+1 −1)"],
        "only the shell write is noticed, in the sub-agent's pane"
    );
    assert!(
        sub.iter()
            .any(|e| matches!(&e.kind, EntryKind::Diff(d) if d.contains("+three"))),
        "the shell write's diff is in the sub-agent's pane"
    );
    let main = h.app.panes.main().transcript();
    assert!(
        !main
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::System(_) | EntryKind::Diff(_))),
        "the main pane shows none of the sub-agent's changes: {:?}",
        watched_notices(main)
    );
    drop(dir);
}

/// A sub-agent edit the panes have not caught up with when the main agent's
/// turn ends is still known as the sub-agent's before the turn's last flush,
/// so it does not land in the main pane.
#[tokio::test]
async fn a_subagent_edit_not_yet_synced_at_turn_end_stays_out_of_main() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.sync_panes();
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-1".to_string(),
            name: "edit".to_string(),
            args: r#"{"path":"notes.txt"}"#.to_string(),
        },
    );
    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));

    h.app.end_watched_turn();
    assert!(watched_notices(h.app.panes.main().transcript()).is_empty());
    drop(dir);
}

/// A sub-agent's `shell` write whose watcher event arrives only after the call
/// has ended — the end reaches the panes first — is still the sub-agent's, even
/// while the main agent's own `task` call is running around it.
#[tokio::test]
async fn a_subagent_write_seen_after_its_call_ended_still_shows_in_its_pane() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    h.app.apply_event(hrdr_agent::AgentEvent::ToolStart {
        id: "parent-task".to_string(),
        name: "task".to_string(),
        args: "{}".to_string(),
    });
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-1".to_string(),
            name: "shell".to_string(),
            args: r#"{"command":"echo two > notes.txt"}"#.to_string(),
        },
    );
    h.app.sync_panes();
    std::fs::write(&tracked, "two\n").unwrap();
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolEnd {
            id: "call-1".to_string(),
            name: "shell".to_string(),
            result: "exit 0".to_string(),
            ok: true,
        },
    );
    h.app.sync_panes();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(h.app.flush_due_file_watch(after_debounce()));

    assert_eq!(
        watched_notices(h.app.panes.pane_for(sub_key).unwrap().transcript()),
        vec!["[shell] changed notes.txt (+1 −1)"]
    );
    assert!(watched_notices(h.app.panes.main().transcript()).is_empty());
    drop(dir);
}

/// When the main agent's turn ends while a sub-agent's multi-file `replace` is
/// still running, the changes the watcher holds are not thrown away: they are
/// shown once the `replace` ends, less the files it reports it changed. A
/// change made after the turn ended is not among them.
#[tokio::test]
async fn changes_held_by_a_subagent_replace_at_turn_end_show_once_it_ends() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let replaced = dir.path().join("replaced.txt");
    std::fs::write(&replaced, "old\n").unwrap();
    h.app.file_watch.begin_turn();
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-1".to_string(),
            name: "replace".to_string(),
            args: r#"{"pattern":"old","replace":"new"}"#.to_string(),
        },
    );
    h.app.sync_panes();
    std::fs::write(&tracked, "two\n").unwrap();
    std::fs::write(&replaced, "new\n").unwrap();
    h.app.on_turn_msg(TurnMsg::FileWatchEvents(vec![
        tracked.clone(),
        replaced.clone(),
    ]));

    h.app.end_watched_turn();
    assert!(
        watched_notices(h.app.panes.main().transcript()).is_empty(),
        "nothing can be told apart from the running `replace` yet"
    );
    // Made after the main agent's turn ended: between turns, so not watched.
    let late = dir.path().join("late.txt");
    std::fs::write(&late, "late\n").unwrap();
    h.app.on_turn_msg(TurnMsg::FileWatchEvents(vec![late]));

    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolEnd {
            id: "call-1".to_string(),
            name: "replace".to_string(),
            result: "--- a/replaced.txt\n+++ b/replaced.txt\n".to_string(),
            ok: true,
        },
    );
    h.app.sync_panes();
    assert_eq!(
        watched_notices(h.app.panes.main().transcript()),
        vec!["[turn] changed notes.txt (+1 −1)"]
    );
    assert!(watched_notices(h.app.panes.pane_for(sub_key).unwrap().transcript()).is_empty());
    drop(dir);
}

/// A sub-agent `shell` call that starts and ends while the main agent's own
/// `shell` call is writing does not claim main's write: it was seen before the
/// sub-agent's call started.
#[tokio::test]
async fn a_subagent_call_ending_does_not_claim_a_main_write() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.sync_panes();

    h.app.apply_event(hrdr_agent::AgentEvent::ToolStart {
        id: "main-call".to_string(),
        name: "shell".to_string(),
        args: r#"{"command":"echo two > notes.txt"}"#.to_string(),
    });
    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    for ev in [
        hrdr_agent::AgentEvent::ToolStart {
            id: "sub-call".to_string(),
            name: "shell".to_string(),
            args: r#"{"command":"true"}"#.to_string(),
        },
        hrdr_agent::AgentEvent::ToolEnd {
            id: "sub-call".to_string(),
            name: "shell".to_string(),
            result: "exit 0".to_string(),
            ok: true,
        },
    ] {
        h.app.registry.record(sub_key, &ev);
        h.app.sync_panes();
    }
    h.app.apply_event(hrdr_agent::AgentEvent::ToolEnd {
        id: "main-call".to_string(),
        name: "shell".to_string(),
        result: "exit 0".to_string(),
        ok: true,
    });

    assert_eq!(
        watched_notices(h.app.panes.main().transcript()),
        vec!["[shell] changed notes.txt (+1 −1)"]
    );
    assert!(watched_notices(h.app.panes.pane_for(sub_key).unwrap().transcript()).is_empty());
    drop(dir);
}

/// An editor save seen before a sub-agent's `shell` call started is not put
/// down to that call, though it is still running when the save is flushed.
#[tokio::test]
async fn an_editor_save_before_a_subagent_call_started_stays_in_main() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.sync_panes();

    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "sub-call".to_string(),
            name: "shell".to_string(),
            args: r#"{"command":"sleep 5"}"#.to_string(),
        },
    );
    h.app.sync_panes();
    assert!(h.app.flush_due_file_watch(after_debounce()));

    assert_eq!(
        watched_notices(h.app.panes.main().transcript()),
        vec!["[turn] changed notes.txt (+1 −1)"]
    );
    assert!(watched_notices(h.app.panes.pane_for(sub_key).unwrap().transcript()).is_empty());
    drop(dir);
}

/// Of two sub-agents' running `shell` calls, a change is put down to the one
/// that started last, even when the panes saw it first.
#[tokio::test]
async fn a_change_goes_to_the_call_that_started_last_not_the_one_seen_last() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    // Registered first, so its pane is synced first.
    let later = 7;
    let earlier = 8;
    for key in [later, earlier] {
        h.app
            .registry
            .register(subagent_entry(key, format!("parent-{key}"), true));
    }
    h.app.sync_panes();
    for key in [earlier, later] {
        h.app.registry.record(
            key,
            &hrdr_agent::AgentEvent::ToolStart {
                id: "call-1".to_string(),
                name: "shell".to_string(),
                args: r#"{"command":"sleep 5"}"#.to_string(),
            },
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    h.app.sync_panes();
    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(h.app.flush_due_file_watch(after_debounce()));

    assert_eq!(
        watched_notices(h.app.panes.pane_for(later).unwrap().transcript()),
        vec!["[shell] changed notes.txt (+1 −1)"]
    );
    assert!(watched_notices(h.app.panes.pane_for(earlier).unwrap().transcript()).is_empty());
    drop(dir);
}

/// Changes a closing turn still holds — a sub-agent's `replace` was running
/// when the main agent's turn ended — carry into the next turn, diffed against
/// what they were seen against, and show once the `replace` ends.
#[tokio::test]
async fn changes_held_at_turn_end_carry_into_the_next_turn() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-1".to_string(),
            name: "replace".to_string(),
            args: r#"{"pattern":"x","replace":"y"}"#.to_string(),
        },
    );
    h.app.sync_panes();
    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    h.app.end_watched_turn();
    h.app.file_watch.begin_turn();

    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolEnd {
            id: "call-1".to_string(),
            name: "replace".to_string(),
            result: String::new(),
            ok: true,
        },
    );
    h.app.sync_panes();
    assert!(h.app.flush_due_file_watch(after_debounce()));
    assert_eq!(
        watched_notices(h.app.panes.main().transcript()),
        vec!["[turn] changed notes.txt (+1 −1)"]
    );
    drop(dir);
}

/// The main agent's own file changes still land in the main pane — also while
/// a sub-agent's `shell` call with the same call id is running beside them —
/// and ending main's call leaves the sub-agent's running.
#[tokio::test]
async fn a_main_agent_edit_still_shows_in_main_beside_a_running_subagent() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-1".to_string(),
            name: "shell".to_string(),
            args: r#"{"command":"sleep 5"}"#.to_string(),
        },
    );
    h.app.sync_panes();

    h.app.apply_event(hrdr_agent::AgentEvent::ToolStart {
        id: "call-1".to_string(),
        name: "shell".to_string(),
        args: r#"{"command":"echo two > notes.txt"}"#.to_string(),
    });
    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    h.app.apply_event(hrdr_agent::AgentEvent::ToolEnd {
        id: "call-1".to_string(),
        name: "shell".to_string(),
        result: "exit 0".to_string(),
        ok: true,
    });

    assert_eq!(
        watched_notices(h.app.panes.main().transcript()),
        vec!["[shell] changed notes.txt (+1 −1)"]
    );
    assert!(
        watched_notices(h.app.panes.pane_for(sub_key).unwrap().transcript()).is_empty(),
        "the main agent's change is not the sub-agent's"
    );

    // Main's `call-1` ended, not the sub-agent's call of the same id: once the
    // ended call's window has passed, a write is put down to the sub-agent's
    // `call-1`, which is still running.
    std::thread::sleep(hrdr_app::WATCH_DEBOUNCE + std::time::Duration::from_millis(50));
    std::fs::write(&tracked, "three\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(h.app.flush_due_file_watch(after_debounce()));
    assert_eq!(
        watched_notices(h.app.panes.pane_for(sub_key).unwrap().transcript()),
        vec!["[shell] changed notes.txt (+1 −1)"]
    );
    assert_eq!(watched_notices(h.app.panes.main().transcript()).len(), 1);
    drop(dir);
}

/// A change no agent's tool call made — the user's editor — is still noticed
/// in the main pane, attributed to the turn, with a sub-agent present that has
/// made calls but is idle.
#[tokio::test]
async fn an_external_change_still_shows_in_main_with_a_subagent_present() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    register_subagent_with_tool(&mut h.app, sub_key, "sub-call", "ok");
    // Past the window in which its ended call could claim a change.
    std::thread::sleep(hrdr_app::WATCH_DEBOUNCE + std::time::Duration::from_millis(50));

    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(h.app.flush_due_file_watch(after_debounce()));

    assert_eq!(
        watched_notices(h.app.panes.main().transcript()),
        vec!["[turn] changed notes.txt (+1 −1)"]
    );
    assert!(watched_notices(h.app.panes.pane_for(sub_key).unwrap().transcript()).is_empty());
    drop(dir);
}

/// A sub-agent that stopped with a `replace` still open — a cancelled run never
/// ends its calls — stops holding back every watched change once its pane is no
/// longer running.
#[tokio::test]
async fn a_subagent_that_stopped_mid_replace_no_longer_holds_back_changes() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-1".to_string(),
            name: "replace".to_string(),
            args: r#"{"pattern":"one","replace":"two"}"#.to_string(),
        },
    );
    h.app.sync_panes();
    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(
        !h.app.flush_due_file_watch(after_debounce()),
        "an open `replace` may touch any file, so nothing flushes while it runs"
    );

    h.app.registry.update(sub_key, |e| {
        e.running = false;
        e.done = true;
    });
    h.app.sync_panes();
    assert!(h.app.flush_due_file_watch(after_debounce()));
    assert_eq!(
        watched_notices(h.app.panes.main().transcript()),
        vec!["[turn] changed notes.txt (+1 −1)"]
    );
    drop(dir);
}

/// A bulk change — more paths than the tracker's threshold in one flush — shows
/// as a single summary entry in the transcript: no per-path notices, no diffs.
#[tokio::test]
async fn a_bulk_change_shows_one_summary_entry_and_no_diffs() {
    let mut h = Harness::new(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let count = hrdr_app::WATCH_BULK_PATH_THRESHOLD + 4;
    let mut paths = Vec::new();
    for i in 0..count {
        let path = root.join(format!("src/f{i}.rs"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("fn v{i}() {{}}\n")).unwrap();
        paths.push(path);
    }
    h.app.apply_cwd_view(root);
    h.app.file_watch.begin_turn();

    h.app.apply_event(hrdr_agent::AgentEvent::ToolStart {
        id: "checkout".to_string(),
        name: "shell".to_string(),
        args: r#"{"command":"git checkout other"}"#.to_string(),
    });
    for (i, path) in paths.iter().enumerate() {
        std::fs::write(path, format!("fn v{i}() -> u8 {{ {i} }}\n")).unwrap();
    }
    h.app.on_turn_msg(TurnMsg::FileWatchEvents(paths));
    h.app.apply_event(hrdr_agent::AgentEvent::ToolEnd {
        id: "checkout".to_string(),
        name: "shell".to_string(),
        result: "exit 0".to_string(),
        ok: true,
    });

    let transcript = h.app.panes.main().transcript();
    let expected = format!("[shell] changed {count} files (bulk change)");
    assert_eq!(
        watched_notices(transcript),
        vec![expected.as_str()],
        "one summary entry, no per-path notices"
    );
    assert!(
        !transcript
            .iter()
            .any(|e| matches!(e.kind, EntryKind::Diff(_))),
        "a bulk change carries no per-file diffs"
    );
    drop(dir);
}
