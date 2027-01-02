use super::events::{
    Events,
    OPEN_TOOL_OUTPUT_TAIL_MAX_BYTES,
    OpenTool,
};
use super::*;
use crate::Agent;
use crate::AgentConfig;
use crate::messaging::SendStatus;
use crate::{
    Envelope,
    Origin,
};

/// A session-relative path for these records' placeholder locations.
fn rel(path: &str) -> crate::SessionRelativePath {
    crate::SessionRelativePath::parse(path).unwrap()
}

/// An open call fed `chunks` of streamed output, as `Events` feeds it.
fn open_tool_after(chunks: &[&str]) -> OpenTool {
    let mut events = Events::default();
    events.push(crate::AgentEvent::ToolStart {
        id: "call_1".to_string(),
        name: "shell".to_string(),
        args: "{}".to_string(),
    });
    for chunk in chunks {
        events.push(crate::AgentEvent::ToolOutput {
            id: "call_1".to_string(),
            chunk: chunk.to_string(),
        });
    }
    events.open_tools()[0].clone()
}

/// What a parent is shown of a sub-agent's output is one line of plain
/// text: the last one that says something, with escapes, overwritten
/// progress and control characters gone, across however the stream was
/// chunked.
#[test]
fn an_open_calls_last_output_line_is_plain_text() {
    assert_eq!(open_tool_after(&[]).last_output_line(80), None);
    let tool = open_tool_after(&[
        "first line\n\x1b[1;33mwarn",
        "ing\x1b[0m: unused\x07 import\t here\n",
        "\n   \n",
    ]);
    assert_eq!(
        tool.last_output_line(80).as_deref(),
        Some("warning: unused  import  here"),
        "escapes dropped, control characters spaced out, blank lines skipped"
    );
    let progress = open_tool_after(&["downloading 10%\rdownloading 99%"]);
    assert_eq!(
        progress.last_output_line(80).as_deref(),
        Some("downloading 99%"),
        "a line a carriage return redrew reads as the terminal shows it"
    );
}

/// The line is cut to the caller's width, and the call keeps only a bounded
/// tail of its output however much it prints.
#[test]
fn an_open_calls_output_is_bounded() {
    let tool = open_tool_after(&["abcdefghij\n"]);
    assert_eq!(tool.last_output_line(4).as_deref(), Some("abcd…"));

    let line = "é".repeat(OPEN_TOOL_OUTPUT_TAIL_MAX_BYTES);
    let tool = open_tool_after(&[&line, &line, "\nlast"]);
    assert!(
        tool.output_tail.len() <= OPEN_TOOL_OUTPUT_TAIL_MAX_BYTES,
        "{} bytes kept",
        tool.output_tail.len()
    );
    assert_eq!(tool.last_output_line(80).as_deref(), Some("last"));
}

pub(crate) fn entry(key: u64) -> AgentEntry {
    let agent = Agent::new(AgentConfig {
        // These tests drive turns against an endpoint nothing is listening
        // on — that unreachable endpoint IS the fixture. A refused
        // connection is a transient failure, so with the shipped policy the
        // turn would spend ten attempts and ~6¼ minutes of backoff getting
        // to the error the test asserts on. One attempt, no waiting.
        retry: hrdr_llm::RetryPolicy {
            max_attempts: 1,
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    AgentEntry {
        key,
        bg_id: None,
        tool_id: None,
        label: "l".to_string(),
        profile: None,
        model: "m".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: crate::AgentUsage::default(),
        events: event_log(),
        stamp: std::sync::Arc::new(crate::StampSource::new()),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: crate::TurnStats::default(),
        agent: crate::AgentState::Loaded(AgentHandle::new(agent)),
        mailbox: Mailbox::new(),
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
        peer_access: false,
    }
}

#[test]
fn prune_keeps_running_owed_and_pinned_entries() {
    let live = AgentRegistry::new();

    // Still running → kept.
    live.register(entry(1));
    // Finished but its result is still owed to the main agent → kept.
    live.register(entry(2));
    live.update(2, |e| {
        e.running = false;
        e.done = true;
    });
    // Finished and delivered, but the user is looking at it → kept.
    live.register(entry(3));
    live.update(3, |e| {
        e.running = false;
        e.done = true;
        e.delivered = true;
        e.pinned = true;
    });
    // Finished, delivered, unwatched → dropped.
    live.register(entry(4));
    live.update(4, |e| {
        e.running = false;
        e.done = true;
        e.delivered = true;
    });

    live.prune();
    let keys = live.with(|v| v.iter().map(|e| e.key).collect::<Vec<_>>());
    assert_eq!(keys, vec![1, 2, 3], "only the disposable entry is dropped");

    // Unpin the one being viewed: now it too is disposable.
    live.update(3, |e| e.pinned = false);
    live.prune();
    let keys = live.with(|v| v.iter().map(|e| e.key).collect::<Vec<_>>());
    assert_eq!(keys, vec![1, 2]);
}

#[test]
fn pending_humans_counts_only_user_messages() {
    let live = AgentRegistry::new();
    live.register(entry(1));

    // A peer delivery is not a human message: Ctrl+Enter must not flush it.
    live.enqueue(
        1,
        crate::Envelope::peer(crate::PeerMessage {
            sender: crate::PeerIdentity {
                session_id: "s".to_string(),
                session_name: "n".to_string(),
                cwd: "/".to_string(),
                agent: "main".to_string(),
                machine: None,
                fingerprint: None,
                harness: None,
            },
            body: "from another session".to_string(),
            content_type: crate::messaging::DEFAULT_CONTENT_TYPE.into(),
            attachments: Vec::new(),
        }),
    );
    assert_eq!(live.pending_humans(1), 0, "a peer is not a human steer");

    live.enqueue(
        1,
        crate::Envelope::user(crate::Steer::plain("typed by the user")),
    );
    assert_eq!(live.pending_humans(1), 1);

    // A tool report is context, not a human draft: it is neither counted
    // nor pulled into the composer.
    live.enqueue(
        1,
        crate::Envelope {
            from: crate::Origin::Tool(1),
            body: crate::Steer::plain("a report"),
            content_type: None,
            peer_attachments: Vec::new(),
        },
    );
    assert_eq!(
        live.pending_humans(1),
        1,
        "a tool report is not a human steer"
    );
    assert_eq!(
        live.take_newest_human_pending(1)
            .expect("the user message is the one taken")
            .from,
        crate::Origin::User,
        "the composer gets the user's draft, not the report"
    );
    assert_eq!(
        live.pending_humans(1),
        0,
        "the report is still queued as itself"
    );
}

#[test]
fn keys_are_unique_across_runs() {
    let live = AgentRegistry::new();
    let a = live.next_id();
    let b = live.next_id();
    assert_ne!(a, b);
}

/// A run restored from a saved session is a row you can **read**, not one you
/// can drive: it carries the record's chrome, scope and history, has no `Agent`
/// at all, refuses a prompt, and outlives the prune that collects every finished
/// live agent (its transcript is still on disk; nothing re-registers it).
#[test]
fn a_restored_run_is_a_view_only_row() {
    let live = AgentRegistry::new();
    let usage = crate::AgentUsage {
        tokens_in: 1_200,
        tokens_out: 90,
        ..Default::default()
    };
    let record = crate::PersistedSubagentRun {
        // A `task#N` from the process that spawned it — not this one's.
        spawn_bg_id: 4,
        label: "explorer".to_string(),
        transcript_dir: rel("subagents/s"),
        transcript_stem: "000-explore".to_string(),
        model: "claude://haiku".parse().unwrap(),
        base_url: "https://api.anthropic.com/v1".to_string(),
        cwd: rel("."),
        read_only: true,
        allowed_tools: Some(vec!["read".to_string()]),
        sandbox: hrdr_tools::SandboxMode::Read,
        ..Default::default()
    };
    let key = live
        .register_restored_run(
            record,
            vec![crate::Entry::assistant("the token leak is in auth.rs:42")],
            usage.clone(),
            std::path::Path::new("/data/sessions/x"),
        )
        .expect("a run this process never spawned registers");

    assert_ne!(key, MAIN_KEY, "a restored row is not the session's agent");
    assert!(
        live.restored(key),
        "the registry says the row has nothing behind it"
    );
    live.with(|v| {
        let e = v.iter().find(|e| e.key == key).expect("the row exists");
        assert_eq!(e.label, "explorer");
        assert_eq!(e.model, "haiku");
        assert_eq!(e.provider.as_deref(), Some("claude"));
        assert_eq!(e.base_url, "https://api.anthropic.com/v1");
        assert_eq!(
            e.sandbox,
            hrdr_tools::SandboxMode::Read,
            "the confinement it ran under, not a default"
        );
        assert!(
            e.agent.loaded().is_none(),
            "no Agent is built for a restored run — a default one would carry \
                 the full write-capable tool set"
        );
        assert_eq!(
            e.bg_id, None,
            "the stale task#N must not be able to answer for a new run"
        );
        assert!(
            !e.running && e.done && e.delivered,
            "it is history, and it is not owed to anyone"
        );
        let restored = e.restored.as_ref().expect("it knows what it came from");
        assert_eq!(
            restored.record.allowed_tools,
            Some(vec!["read".to_string()]),
            "the allow-list a resume rebuilds from"
        );
        assert_eq!(restored.history.len(), 1);
    });
    assert_eq!(
        live.usage(key),
        Some(usage),
        "the pane shows what the run actually spent"
    );

    // Nothing can run a turn on it, and a prompt is refused.
    assert!(live.handle(key).is_none());
    assert!(matches!(
        live.send_prompt(
            key,
            crate::Envelope::user(crate::Steer::plain("keep going"))
        ),
        Some(PromptDelivery::Declined)
    ));

    // Pruning collects a finished live agent; this is not one.
    live.prune();
    assert_eq!(live.len(), 1, "the restored row survives the prune");
}

/// Resuming away and back must not show the same run twice. The registry
/// keeps the entries of runs this process spawned (they are real work, not a
/// previous process's history), while the adopted session file still carries
/// their pointers — so the pointer has to be recognised as naming a run that
/// is already here, live, and not registered a second time as history.
#[test]
fn a_live_runs_saved_pointer_is_not_restored_beside_it() {
    let live = AgentRegistry::new();
    let dir = rel("subagents/s");
    let stem = "000-explore".to_string();
    // The live entry, as a spawn registers it: same dir + stem as the pointer
    // the adopted session carries.
    live.register(entry(1));
    live.update(1, |e| {
        e.transcript_dir = Some(crate::ChildTranscriptDir::resolve(
            std::path::Path::new("/data/sessions/x"),
            dir.clone(),
        ));
        e.transcript_stem = Some(crate::SubagentId::new(stem.clone()));
    });

    let record = crate::PersistedSubagentRun {
        transcript_dir: dir,
        transcript_stem: stem,
        ..Default::default()
    };
    assert_eq!(
        live.register_restored_run(
            record.clone(),
            Vec::new(),
            crate::AgentUsage::default(),
            std::path::Path::new("/data/sessions/x")
        ),
        None,
        "a pointer for a run this process still has live is not a second row"
    );
    assert_eq!(live.len(), 1, "one live row, no duplicate beside it");

    // A different run — another stem — is history, and does get a row.
    let other = crate::PersistedSubagentRun {
        transcript_stem: "001-other".to_string(),
        ..record
    };
    assert!(
        live.register_restored_run(
            other,
            Vec::new(),
            crate::AgentUsage::default(),
            std::path::Path::new("/data/sessions/x"),
        )
        .is_some(),
        "a run this process never spawned is restored"
    );
    assert_eq!(live.len(), 2);
}

/// Every session keeps its sub-agent runs in a dir of its own, and two
/// sessions' runs can share a stem, so the same stem in two different dirs is
/// two different runs — and both must survive a record.
/// The stem alone would fold them into one, losing a transcript pointer.
#[test]
fn runs_with_the_same_stem_in_different_dirs_are_both_kept() {
    let live = AgentRegistry::new();
    let run = |dir: &str, bg_id: u64| crate::PersistedSubagentRun {
        spawn_bg_id: bg_id,
        label: "sub-task".to_string(),
        transcript_dir: rel(dir),
        transcript_stem: "000-sub-task".to_string(),
        ..Default::default()
    };
    live.record_subagent_run(run("one", 1));
    live.record_subagent_run(run("two", 2));

    let runs = live.subagent_runs();
    assert_eq!(runs.len(), 2, "same stem, different dir: two runs");
    let dirs: Vec<_> = runs.iter().map(|r| r.transcript_dir.to_string()).collect();
    assert_eq!(dirs, vec!["one", "two"]);

    // The pair is the key: re-recording the SAME run replaces it in place.
    live.record_subagent_run(run("one", 1));
    assert_eq!(
        live.subagent_runs().len(),
        2,
        "the same dir + stem is one run, replaced not appended"
    );
}

/// An adopted record can carry the same number as a run spawned now (a
/// session file from before ids were session-scoped, or one adopted without
/// seeding). Finishing must stamp the run this process spawned — the adopted
/// one is history, not a live task.
#[test]
fn finishing_a_run_does_not_stamp_an_adopted_record_with_the_same_id() {
    let live = AgentRegistry::new();
    let run = |dir: &str| crate::PersistedSubagentRun {
        spawn_bg_id: 1,
        label: "sub-task".to_string(),
        transcript_dir: rel(dir),
        transcript_stem: "000-sub-task".to_string(),
        ..Default::default()
    };
    // Adopted from the previous session: same id, still open (it crashed).
    live.set_subagent_runs(vec![run("old/abc")]);
    // Spawned now, and appended after the adopted list.
    live.record_subagent_run(run("new/abc"));

    live.finish_subagent_run(1, std::time::SystemTime::UNIX_EPOCH);

    let runs = live.subagent_runs();
    assert!(
        runs[0].finished_at.is_none(),
        "the adopted record is left alone: {:?}",
        runs[0]
    );
    assert_eq!(
        runs[1].finished_at,
        Some(std::time::SystemTime::UNIX_EPOCH),
        "the run this process spawned is the one stamped"
    );
}

/// A record adopted from an earlier process is never stamped by this one,
/// even when no run spawned here carries its id: whatever ends under that
/// id now is something else, and says nothing about when the old run ended.
#[test]
fn an_adopted_record_is_never_stamped_by_this_process() {
    let live = AgentRegistry::new();
    live.set_subagent_runs(vec![crate::PersistedSubagentRun {
        spawn_bg_id: 35,
        label: "sub-task".to_string(),
        transcript_dir: rel("subagents"),
        transcript_stem: "035-sub-task".to_string(),
        ..Default::default()
    }]);

    live.finish_subagent_run(35, std::time::SystemTime::UNIX_EPOCH);

    assert_eq!(
        live.subagent_runs()[0].finished_at,
        None,
        "an adopted record keeps the end its own process recorded"
    );
}

#[test]
fn completed_todos_age_out_after_their_ttl() {
    use hrdr_tools::TodoItem;
    let todo = |content: &str, status: &str| TodoItem {
        content: content.to_string(),
        id: 0,
        status: status.to_string(),
        evidence: None,
        waits_on: None,
    };
    let mut todos = vec![
        todo("done thing", "completed"),
        todo("cancelled thing", "cancelled"),
        todo("still going", "in_progress"),
    ];
    let mut stamps = std::collections::HashMap::new();

    // Both completed and cancelled are terminal — aged out together.
    age_completed_todos(&mut todos, &mut stamps, 1, 2);
    assert_eq!(todos.len(), 3, "freshly terminal items still show");

    age_completed_todos(&mut todos, &mut stamps, 2, 2);
    assert_eq!(todos.len(), 3, "and linger for their ttl");

    age_completed_todos(&mut todos, &mut stamps, 3, 2);
    assert_eq!(todos.len(), 1, "both aged out together");
    assert_eq!(todos[0].content, "still going");
    assert!(
        stamps.is_empty(),
        "stamps forgotten, so re-finished items age from scratch"
    );

    // Unfinished work is never aged out, however long it takes.
    age_completed_todos(&mut todos, &mut stamps, 99, 2);
    assert_eq!(todos.len(), 1, "in-progress work is not swept away");
}

/// The routing rule lives here, not in a frontend — so it is testable with no
/// UI at all. A prompt to a *busy* agent steers the turn in flight: it goes
/// into the very queue that agent's `run` is draining.
#[tokio::test]
async fn a_prompt_to_a_busy_agent_continues_the_turn_in_flight() {
    let live = AgentRegistry::new();
    live.register(entry(1)); // `entry` is running
    live.update(1, |e| e.bg_id = Some(1));
    let mailbox = live.with(|v| Arc::clone(&v[0].mailbox));

    let delivery = live.send_prompt(
        1,
        crate::Envelope::user(crate::Steer::plain("look at auth too")),
    );
    assert!(matches!(delivery, Some(PromptDelivery::Delivered)));
    assert_eq!(
        mailbox
            .snapshot()
            .iter()
            .map(|envelope| envelope.body.sent.clone())
            .collect::<Vec<_>>(),
        vec!["look at auth too".to_string()],
        "it reaches the queue the agent's run() drains"
    );
    assert!(
        live.with(|v| v[0].running),
        "steering does not start a second turn"
    );
}

/// A prompt the mailbox cannot take is reported as `QueueFull`, not quietly
/// dropped and not as `Declined` (which means the run is gone).
#[test]
fn a_prompt_past_the_mailbox_bound_is_queue_full() {
    let live = AgentRegistry::new();
    live.register(entry(1)); // running, so only the mailbox decides
    live.update(1, |e| e.bg_id = Some(1));
    let mailbox = live.with(|v| Arc::clone(&v[0].mailbox));
    for i in 0..crate::seam::MAX_INBOX_MESSAGES {
        assert_eq!(
            mailbox.send(peer_envelope("s", &format!("queued {i}"))),
            crate::messaging::SendStatus::Accepted
        );
    }

    assert!(matches!(
        live.send_prompt(
            1,
            crate::Envelope::user(crate::Steer::plain("one too many"))
        ),
        Some(PromptDelivery::QueueFull)
    ));
    assert_eq!(
        mailbox.len(),
        crate::seam::MAX_INBOX_MESSAGES,
        "the refused prompt was not queued past the bound"
    );
}

/// One message over the queue's whole budget is refused on an **empty** queue
/// as `TooLarge`: no amount of draining can make it fit, so it is not a
/// `QueueFull` whose retry advice would be false.
#[test]
fn an_oversize_prompt_is_too_large_even_on_an_empty_queue() {
    let live = AgentRegistry::new();
    live.register(entry(1)); // running, so no retention refusal intervenes
    live.update(1, |e| e.bg_id = Some(1));
    let mailbox = live.with(|v| Arc::clone(&v[0].mailbox));
    assert!(mailbox.is_empty(), "the queue has nothing to drain");

    let text = "x".repeat(crate::seam::MAX_INBOX_BYTES);
    assert!(matches!(
        live.send_prompt(1, crate::Envelope::user(crate::Steer::plain(text))),
        Some(PromptDelivery::TooLarge)
    ));
    assert!(
        mailbox.is_empty(),
        "the oversize prompt was not queued at all"
    );
}

/// An *idle* agent with nothing waiting behind it is left alone: nothing is
/// started and nothing is queued, so the message is reported back undelivered
/// rather than run into a void.
///
/// The other half of the one routing rule, and it is one rule for every
/// sender. "Idle" here is a finished run that is **not** retained — released,
/// cancelled, or a restored view-only row — the state with no task left to
/// drain a queue.
#[tokio::test]
async fn an_idle_agent_is_left_alone() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    // Its delegated task has landed and its retention window has passed.
    live.update(1, |e| {
        e.running = false;
        e.done = true;
    });
    let mailbox = live.with(|v| Arc::clone(&v[0].mailbox));

    let delivery = live.send_prompt(
        1,
        crate::Envelope::user(crate::Steer::plain("now summarise")),
    );
    assert!(matches!(delivery, Some(PromptDelivery::Declined)));
    assert!(!live.with(|v| v[0].running), "no turn was started on it");
    assert!(
        mailbox.is_empty(),
        "and nothing was left on its queue to be picked up later"
    );
}

/// A prompt is `Envelope::user` or `Envelope::orchestrator`: `send_prompt`
/// carries only its `from` and `body`, so an envelope with a content type or
/// peer attachments (a peer delivery) is refused rather than stripped.
#[test]
fn a_non_prompt_envelope_is_declined_and_not_stripped() {
    let live = AgentRegistry::new();
    live.register(entry(1)); // running, so only this guard stands in the way
    live.update(1, |e| e.bg_id = Some(1));
    let mailbox = live.with(|v| Arc::clone(&v[0].mailbox));

    let mut attached = crate::Envelope::user(crate::Steer::plain("with a file"));
    attached.peer_attachments.push(crate::PeerAttachment {
        filename: "log.txt".into(),
        media_type: "text/plain".into(),
        byte_len: 3,
        sha256: "0".repeat(64),
        path: std::path::PathBuf::from("/tmp/log.txt"),
    });
    for envelope in [peer_envelope("peer", "not a prompt"), attached] {
        assert!(matches!(
            live.send_prompt(1, envelope),
            Some(PromptDelivery::Declined)
        ));
    }
    assert!(mailbox.is_empty(), "nothing was queued");
}

/// A finished run that is still inside its window is steerable: the prompt is
/// queued on the same agent and the wait the run's task is sitting in wakes up,
/// which is how a second turn runs with the context the first one built.
#[tokio::test]
async fn a_prompt_to_a_retained_agent_wakes_its_wait() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.update(1, |e| e.bg_id = Some(7));
    live.begin_turn(1);
    let TurnEnd::Retained(notify) = live.continue_or_finish(1) else {
        panic!("an empty queue settles the run and retains it");
    };
    let mailbox = live.with(|v| Arc::clone(&v[0].mailbox));

    // Wait in the background, exactly as the delegated run does.
    let waiter = {
        let live = live.clone();
        let window = live.retention_window();
        tokio::spawn(async move { live.await_steer(1, &notify, window).await })
    };
    let delivery = live.send_prompt(1, crate::Envelope::user(crate::Steer::plain("more work")));
    assert!(
        matches!(delivery, Some(PromptDelivery::Delivered)),
        "a retained run accepts the prompt"
    );
    assert!(
        waiter.await.unwrap(),
        "the wait sees the queued prompt rather than sleeping out the window"
    );
    assert_eq!(mailbox.len(), 1, "it is the next turn's opener, untouched");
    assert!(live.reopen_retained(1), "the retained agent opens again");
    assert!(live.is_running(1), "as a running turn");
    assert!(
        live.with(|v| !v[0].done && v[0].retention.finished_at.is_none()),
        "and it is owed a fresh report"
    );
}

/// The window is a window: once it closes the same prompt is refused, and the
/// marker is dropped so nothing can be queued into a task that is leaving.
#[tokio::test]
async fn a_prompt_after_the_retention_window_is_refused() {
    let live = AgentRegistry::new();
    live.set_retention_window(std::time::Duration::from_millis(20));
    live.register(entry(1));
    live.update(1, |e| e.bg_id = Some(7));
    live.begin_turn(1);
    let TurnEnd::Retained(notify) = live.continue_or_finish(1) else {
        panic!("an empty queue settles the run and retains it");
    };
    let window = live.retention_window();
    assert!(
        !live.await_steer(1, &notify, window).await,
        "the wait ends when the window closes"
    );
    assert!(
        live.with(|v| v[0].retention.linger.is_none()),
        "the marker is gone, so nothing is addressable"
    );
    assert!(matches!(
        live.send_prompt(1, crate::Envelope::user(crate::Steer::plain("too late"))),
        Some(PromptDelivery::Declined)
    ));
    assert!(
        live.with(|v| v[0].mailbox.is_empty()),
        "and the message was not left on its queue"
    );
}

/// The config's `0` (never purge) is a window that never closes: a settled
/// run is kept by the prune however old its stamp is, and `retention_remaining`
/// reports the whole window so `await_steer` arms no deadline for it.
///
/// The entry has no `linger`, which is the shape a failed or cancelled turn
/// leaves — so a finite window would collect it, and the control below does.
/// That is what makes this a test of the sentinel rather than of a waiting
/// task that would hold the entry under any window.
#[test]
fn a_never_window_keeps_a_settled_run() {
    let settled = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(30 * 24 * 60 * 60))
        .expect("the clock is after 1970");
    let settle = |live: &AgentRegistry| {
        live.register(entry(1));
        live.update(1, |e| {
            e.bg_id = Some(7);
            e.running = false;
            e.done = true;
            e.delivered = true;
            e.retention.finished_at = Some(settled);
        });
    };

    let live = AgentRegistry::new();
    live.set_retention_window(
        AgentConfig {
            retention_subagent_purge_after: Some(0),
            ..Default::default()
        }
        .subagent_retention_window(),
    );
    assert_eq!(live.retention_window(), std::time::Duration::MAX);
    settle(&live);

    live.prune();
    assert_eq!(
        live.len(),
        1,
        "a window that never closes is not a boundary the prune can pass"
    );
    assert_eq!(
        live.retention_remaining(1, live.retention_window()),
        Some(std::time::Duration::MAX),
        "and the wait reads it as no deadline"
    );

    // The control: the same settled entry under an ordinary window.
    let finite = AgentRegistry::new();
    finite.set_retention_window(std::time::Duration::from_secs(7 * 24 * 60 * 60));
    settle(&finite);
    finite.prune();
    assert_eq!(
        finite.len(),
        0,
        "an ordinary window prunes the same entry, so the sentinel is what kept it"
    );
}

/// A refused prompt is not always a window: a run that settled with no wait
/// left behind it and a stamp still inside the window was never released by
/// time, and the sentinel closes no window at all. A run that never settled
/// is no window's doing either, however `retention_expired` reads a missing
/// stamp.
#[test]
fn a_refused_prompt_reports_which_end_the_run_had() {
    let live = AgentRegistry::new();
    live.set_retention_window(std::time::Duration::from_secs(90));
    live.register(entry(1));
    live.update(1, |e| {
        e.bg_id = Some(7);
        e.running = false;
        e.done = true;
        e.delivered = true;
        e.retention.finished_at = Some(std::time::SystemTime::now());
    });
    assert_eq!(
        live.decline_reason(1),
        Some(DeclineReason::NothingWaiting),
        "no wait left inside the window: its turn left nothing behind it"
    );

    // A failed turn never armed a wait, so no window released it — not even
    // once the live window has moved past its settle.
    live.update(1, |e| {
        e.retention.finished_at = Some(
            std::time::SystemTime::now()
                .checked_sub(std::time::Duration::from_secs(120))
                .expect("the clock is after 1970"),
        );
    });
    assert_eq!(
        live.decline_reason(1),
        Some(DeclineReason::NothingWaiting),
        "an entry that armed no wait has no window to have run out of"
    );
    live.set_retention_window(std::time::Duration::MAX);
    assert_eq!(
        live.decline_reason(1),
        Some(DeclineReason::NoWindow),
        "and under the sentinel it names no window at all"
    );

    // Armed, the same settle past the same window is one that closed, and it
    // quotes the window its wait armed however the config has moved since.
    live.set_retention_window(std::time::Duration::from_secs(90));
    live.update(1, |e| {
        e.retention.armed_window = Some(std::time::Duration::from_secs(90));
    });
    assert_eq!(
        live.decline_reason(1),
        Some(DeclineReason::WindowClosed("1m 30s".to_string())),
        "past the window: the window is what released it"
    );
    live.set_retention_window(std::time::Duration::MAX);
    assert_eq!(
        live.decline_reason(1),
        Some(DeclineReason::WindowClosed("1m 30s".to_string())),
        "a reload after the settle cannot un-close a window that ran out"
    );
    live.set_retention_window(std::time::Duration::from_secs(300));
    assert_eq!(
        live.decline_reason(1),
        Some(DeclineReason::WindowClosed("1m 30s".to_string())),
        "nor lengthen it into a run that never closed"
    );

    // An entry that never settled: no stamp and no wait, so no window could
    // have released it. The sentinel still answers for itself first.
    live.register(entry(2));
    live.set_retention_window(std::time::Duration::MAX);
    assert_eq!(
        live.decline_reason(2),
        Some(DeclineReason::NoWindow),
        "the sentinel is still in force for it"
    );
    live.set_retention_window(std::time::Duration::from_secs(60));
    assert_eq!(
        live.decline_reason(2),
        Some(DeclineReason::NothingWaiting),
        "a missing stamp is not a window that closed"
    );
    assert_eq!(
        live.decline_reason(404),
        None,
        "a key naming no entry has no end to report"
    );
}

/// The window a run was held for is the one its wait armed, not whatever the
/// config says when a refusal reads the entry: a reload that lengthens the
/// window after a wait ran out must not turn that release into a failed turn,
/// and one that shortens it must not release a run whose wait still has time.
#[test]
fn a_refusal_reads_the_window_the_entry_armed() {
    let armed = std::time::Duration::from_secs(60);
    let settled_at = |secs: u64| {
        Some(
            std::time::SystemTime::now()
                .checked_sub(std::time::Duration::from_secs(secs))
                .expect("the clock is after 1970"),
        )
    };
    let live = AgentRegistry::new();
    live.set_retention_window(armed);
    live.register(entry(1));
    live.update(1, |e| {
        e.bg_id = Some(7);
        e.running = false;
        e.done = true;
        e.delivered = true;
        e.retention.armed_window = Some(armed);
        e.retention.finished_at = settled_at(120);
    });

    live.set_retention_window(armed * 10);
    assert_eq!(
        live.decline_reason(1),
        Some(DeclineReason::WindowClosed("1m 0s".to_string())),
        "the wait ran out at the window it armed, however long the config is now"
    );

    live.set_retention_window(std::time::Duration::from_secs(1));
    live.update(1, |e| e.retention.finished_at = settled_at(30));
    assert_eq!(
        live.decline_reason(1),
        Some(DeclineReason::NothingWaiting),
        "inside the armed window: nothing about the config released it"
    );
}

/// A finite window no clock can reach is not a panic: `checked_add` reports
/// it, and the wait arms no deadline — the same state the never-release
/// sentinel leaves it in.
#[tokio::test]
async fn a_window_past_any_deadline_is_treated_as_no_deadline() {
    let live = AgentRegistry::new();
    let window = std::time::Duration::MAX - std::time::Duration::from_secs(1);
    live.set_retention_window(window);
    live.register(entry(1));
    let notify = Arc::new(tokio::sync::Notify::new());
    live.update(1, |e| {
        e.bg_id = Some(7);
        e.running = false;
        e.done = true;
        e.delivered = true;
        e.retention.linger = Some(Arc::clone(&notify));
        e.retention.finished_at = Some(std::time::SystemTime::now());
    });

    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            live.await_steer(1, &notify, window),
        )
        .await
        .is_err(),
        "no deadline was armed, so the wait is still running"
    );
}

/// The sweep asks which transcripts this process still holds. A run being
/// written now, one still waiting for a prompt, and one inside its window are
/// all held; past the window — or with no transcript recorded — nothing is.
#[test]
fn retained_transcript_stems_cover_every_run_the_process_still_holds() {
    let live = AgentRegistry::new();
    live.set_retention_window(std::time::Duration::from_secs(60));
    let dir = std::path::Path::new("/sessions/p/subagents/s");
    let with_transcript = |key: u64, stem: &str| {
        live.register(entry(key));
        live.update(key, |e| {
            e.bg_id = Some(key);
            e.transcript_dir = Some(crate::ChildTranscriptDir::resolve(
                std::path::Path::new("/sessions/p"),
                rel("subagents/s"),
            ));
            e.transcript_stem = Some(crate::SubagentId::new(stem.to_string()));
        });
    };

    // Running: appended to right now, no settle stamp yet.
    with_transcript(1, "000-running");

    // Settled and waiting for one more prompt.
    with_transcript(2, "001-waiting");
    let notify = Arc::new(tokio::sync::Notify::new());
    live.update(2, |e| {
        e.running = false;
        e.done = true;
        e.delivered = true;
        e.retention.linger = Some(Arc::clone(&notify));
        e.retention.finished_at = Some(std::time::SystemTime::now());
    });

    // Settled inside the window with no wait left (a failed turn): still
    // steerable, and the transcript is still the run's.
    with_transcript(3, "002-inside");
    live.update(3, |e| {
        e.running = false;
        e.done = true;
        e.delivered = true;
        e.retention.finished_at = Some(std::time::SystemTime::now());
    });

    // Settled past the window: history the sweep owns.
    with_transcript(4, "003-expired");
    live.update(4, |e| {
        e.running = false;
        e.done = true;
        e.delivered = true;
        e.retention.finished_at = Some(
            std::time::SystemTime::now()
                .checked_sub(std::time::Duration::from_secs(120))
                .expect("the clock is after 1970"),
        );
    });

    // The session's own agent: no run, and no transcript of its own here.
    live.register(entry(MAIN_KEY));

    assert_eq!(
        live.retained_transcript_stems(),
        ["000-running", "001-waiting", "002-inside"]
            .into_iter()
            .map(|stem| dir.join(stem))
            .collect()
    );
}

/// Retention is a window over the settle time, and pinning still wins: a
/// finished delegated run is kept for it, then pruned like any delivered one.
#[test]
fn a_finished_run_is_kept_for_its_retention_window() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.update(1, |e| {
        e.bg_id = Some(7);
        e.running = false;
        e.done = true;
        e.delivered = true;
        e.retention.finished_at = Some(std::time::SystemTime::now());
    });
    live.prune();
    assert_eq!(live.len(), 1, "inside the window: still addressable");

    live.set_retention_window(std::time::Duration::ZERO);
    live.prune();
    assert_eq!(live.len(), 0, "the window is what held it");

    // Pinned is still kept past it — the user is reading the row.
    live.register(entry(2));
    live.update(2, |e| {
        e.bg_id = Some(8);
        e.running = false;
        e.done = true;
        e.delivered = true;
        e.pinned = true;
        e.retention.finished_at = Some(std::time::SystemTime::now());
    });
    live.prune();
    assert_eq!(live.len(), 1, "pinning still overrides the window");
}

/// A run **whose own task is still waiting** is never pruned, however old its
/// settle stamp looks: the waiting task is what would run a further prompt, so
/// dropping the entry would accept a `send_prompt` into nothing. The wait and
/// the prune also read the same boundary — the window is counted from the
/// stamped settle, not from when the wait started — so a run can only leave
/// through the wait ending, and a prompt then gets a truthful `Declined`.
#[tokio::test]
async fn a_lingering_run_outlives_an_expired_stamp_and_refuses_the_boundary_prompt() {
    let live = AgentRegistry::new();
    // Long, so only the settle-derived deadline can end the wait: a wait that
    // counted from "now" would sleep this whole window out.
    live.set_retention_window(std::time::Duration::from_secs(60));
    live.register(entry(1));
    live.update(1, |e| {
        e.bg_id = Some(7);
        e.running = false;
        e.done = true;
        e.delivered = true;
    });
    let notify = Arc::new(tokio::sync::Notify::new());
    live.update(1, |e| {
        e.retention.linger = Some(Arc::clone(&notify));
        // Older than the whole window: `disposable` alone would collect it.
        e.retention.finished_at = Some(
            std::time::SystemTime::now()
                .checked_sub(std::time::Duration::from_secs(120))
                .expect("the clock is after 1970"),
        );
    });

    live.prune();
    assert_eq!(
        live.len(),
        1,
        "a run still waiting for a prompt is not pruned, past its stamp or not"
    );

    // The run's own wait ends at that same boundary, and immediately: the
    // stamp is what the deadline is derived from.
    let waited = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        live.await_steer(1, &notify, live.retention_window()),
    )
    .await
    .expect("the wait ends at the settle's boundary, not a fresh window from now");
    assert!(!waited, "no prompt arrived, so the run leaves");
    assert!(
        live.with(|v| v[0].retention.linger.is_none()),
        "and its marker is dropped"
    );
    // The run refused it by leaving, so the sender must hear the same thing:
    // accepted into nothing is exactly what must not happen.
    assert!(matches!(
        live.send_prompt(1, crate::Envelope::user(crate::Steer::plain("too late"))),
        Some(PromptDelivery::Declined)
    ));
    assert!(
        live.with(|v| v[0].mailbox.is_empty()),
        "nothing was queued behind a run that has left"
    );
    live.prune();
    assert!(
        live.is_empty(),
        "once nothing waits, the stamp is the boundary again"
    );
}

/// The other half of the boundary: a prompt accepted while the run still waits
/// is the run's own next turn — `send_prompt` says `Delivered` and the wait says
/// it has work, never one without the other.
#[tokio::test]
async fn a_prompt_inside_the_boundary_is_accepted_by_both_sides() {
    let live = AgentRegistry::new();
    live.set_retention_window(std::time::Duration::from_secs(60));
    live.register(entry(1));
    live.update(1, |e| e.bg_id = Some(7));
    live.begin_turn(1);
    let TurnEnd::Retained(notify) = live.continue_or_finish(1) else {
        panic!("an empty queue settles the run and retains it");
    };

    assert!(matches!(
        live.send_prompt(1, crate::Envelope::user(crate::Steer::plain("more work"))),
        Some(PromptDelivery::Delivered)
    ));
    assert!(
        live.await_steer(1, &notify, live.retention_window()).await,
        "the wait agrees the prompt is the run's next turn"
    );
}

/// **A turn that fails reports it and ends.** The turn driver is shared, so
/// this holds for every agent — the session's own and every delegated one —
/// rather than only for whichever agent a frontend wrapped in its own guard.
///
/// The agent here has no reachable endpoint, so its run returns an error: the
/// outcome carries it, a `Notice` and a terminal `TurnDone` reach the watcher
/// (a frontend cannot be left waiting on a turn that is over), and the agent is
/// idle again.
#[tokio::test]
async fn a_failed_turn_reports_the_error_and_leaves_the_agent_idle() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let outcome = Arc::new(Mutex::new(None));

    let handle = live
        .start_turn(
            1,
            {
                let seen = Arc::clone(&seen);
                move |ev| seen.lock().unwrap().push(ev)
            },
            {
                let outcome = Arc::clone(&outcome);
                move |o| async move {
                    *outcome.lock().unwrap() = Some(o);
                }
            },
        )
        .expect("a registered agent can be driven");
    handle.await.unwrap();

    let outcome = outcome.lock().unwrap().take().expect("on_done ran");
    assert!(outcome.error.is_some(), "the failure is reported");
    assert!(!outcome.panicked, "it failed cleanly rather than crashing");

    let seen = seen.lock().unwrap();
    assert!(
        seen.iter()
            .any(|e| matches!(e.event(), crate::AgentEvent::Notice(n) if n.starts_with("[error]"))),
        "the watcher is told what went wrong: {seen:?}"
    );
    assert!(
        matches!(
            seen.last().map(|e| e.event()),
            Some(crate::AgentEvent::TurnDone)
        ),
        "and that the turn is over: {seen:?}"
    );
    assert!(
        !live.with(|v| v[0].running),
        "the guard returned it to idle"
    );
}

/// A prompt to an agent that has already been released reports that, so a
/// caller can say so rather than silently swallowing what the user typed.
#[test]
fn a_prompt_to_a_released_agent_is_reported_not_swallowed() {
    let live = AgentRegistry::new();
    assert!(
        live.send_prompt(99, crate::Envelope::user(crate::Steer::plain("hello?")))
            .is_none()
    );
}

/// A cancelled run must not strand its sub-agent. The update after `.await`
/// never runs when the task is aborted, so the guard has to do it on drop.
#[test]
fn a_cancelled_run_still_releases_its_sub_agent() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    {
        let _guard = RunGuard::new(live.clone(), 1, live.begin_turn(1));
        // ...task is aborted here: nothing after this point would have run.
    }
    let (running, done) = live.with(|v| (v[0].running, v[0].done));
    assert!(!running, "a cancelled sub-agent is not still running");
    assert!(done, "and it is finished, not stuck in flight");

    // Its answer never reached the main agent, so it is still owed and kept —
    // but once delivery is moot it becomes collectable rather than immortal.
    live.prune();
    assert_eq!(live.len(), 1, "undelivered work is still held");
    live.update(1, |e| e.delivered = true);
    live.prune();
    assert!(live.is_empty(), "and then it is released, not leaked");
}

/// A run that carried on into a steered turn is still released when it is
/// aborted there: the guard owns the continuation too.
///
/// Regression: the delegation loop started the continuation with
/// `begin_turn` directly, so the guard kept the first turn's generation and
/// took itself for a superseded guard — a sub-agent cancelled mid-
/// continuation stayed `running` forever.
#[test]
fn a_run_aborted_in_a_steered_continuation_is_still_released() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    {
        let mut guard = RunGuard::new(live.clone(), 1, live.begin_turn(1));
        // The first turn ends with a steer queued, so the run continues.
        guard.begin_next_turn();
        // ...and is aborted during the continuation.
    }
    let (running, done) = live.with(|v| (v[0].running, v[0].done));
    assert!(!running, "the aborted continuation is not still running");
    assert!(done, "and the sub-agent is finished, not stuck in flight");
}

/// A cancelled turn's guard does not run at `abort()` — it runs whenever the
/// runtime next polls the aborted task, which can be after its replacement
/// has already begun. The late guard must not mark the agent idle while the
/// live turn is still working.
///
/// Regression: `cancel_turn` aborts, then immediately starts the next turn.
/// Without the generation check the dying turn's guard flipped `running` to
/// false under the new turn — stopping the loader, lying in the status bar,
/// and making `send_prompt` refuse a steer for a turn that was still going.
#[test]
fn a_late_guard_from_a_cancelled_turn_does_not_end_its_successor() {
    let live = AgentRegistry::new();
    live.register(entry(1));

    // Turn A starts, then is cancelled: its guard is still alive, unpolled.
    let guard_a = RunGuard::new(live.clone(), 1, live.begin_turn(1));
    live.end_turn(1);

    // Turn B takes the agent over before A's task was ever polled again.
    let _guard_b = RunGuard::new(live.clone(), 1, live.begin_turn(1));
    assert!(live.with(|v| v[0].running), "turn B owns the agent");

    // Now A's aborted task finally unwinds.
    drop(guard_a);
    assert!(
        live.with(|v| v[0].running),
        "the superseded turn's guard must not end the turn that replaced it"
    );

    // B still ends its own turn normally.
    drop(_guard_b);
    assert!(!live.with(|v| v[0].running), "turn B ends its own turn");
}

/// A sub-agent records everything it emits on its own entry, and a frontend
/// replays it from a cursor. This is what a pane is built from.
///
/// Regression: nothing recorded a sub-agent's events, so a frontend could only
/// see what it happened to be listening for. For a *background* sub-agent that
/// was nothing at all — its `task` call returns the moment it is spawned, so
/// there is no live tool call left to stream through — and background is the
/// default. Its pane stayed empty however long it worked.
///
/// Replaying from the agent's own record also means a pane opened late still
/// shows the whole run, which is the normal case: you click a sub-agent's row
/// *because* you noticed it working.
#[test]
fn an_agents_events_are_recorded_on_it_and_replayed_from_a_cursor() {
    let live = AgentRegistry::new();
    live.register(entry(1));

    live.record(1, crate::AgentEvent::Text("looking".into()));
    live.record(1, crate::AgentEvent::Text(" around".into()));

    // A frontend attaching now — long after the work started — gets all of it.
    let (events, cursor) = live.events_since(1, 0).expect("a live agent has a record");
    assert_eq!(events.len(), 2, "the whole run, not just what came after");
    assert_eq!(cursor, 2);

    // From its cursor it sees only what is new.
    live.record(1, crate::AgentEvent::Text(" done".into()));
    let (events, cursor) = live.events_since(1, cursor).unwrap();
    assert!(
        matches!(&events[..], [crate::AgentEvent::Text(t)] if t == " done"),
        "only the unseen tail is replayed"
    );
    assert_eq!(cursor, 3);
    assert!(
        live.events_since(1, cursor).unwrap().0.is_empty(),
        "and nothing is replayed twice"
    );

    assert!(
        live.events_since(99, 0).is_none(),
        "an unknown key has none"
    );
}

/// A panic while the event log was locked does not cut the agent's pane off:
/// recording and replay carry on through the poisoned lock.
#[test]
fn a_poisoned_event_log_keeps_recording() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    let log = live.with(|v| Arc::clone(&v[0].events));
    let poisoner = std::thread::spawn(move || {
        let _held = log.lock().unwrap();
        panic!("poison the event log");
    });
    assert!(poisoner.join().is_err());

    live.record(1, crate::AgentEvent::Text("after".into()));
    let (events, cursor) = live.events_since(1, 0).unwrap();
    assert!(
        matches!(&events[..], [crate::AgentEvent::Text(t)] if t == "after"),
        "{events:?}"
    );
    live.compact(1, cursor);
    assert!(live.events_since(1, cursor).unwrap().0.is_empty());
}

/// A record whose reader has folded everything in is released — otherwise it is
/// a second copy of the transcript, one entry per streamed token delta, kept for
/// the life of the session. Cursors are absolute, so compaction is invisible to
/// the reader.
#[test]
fn a_folded_in_record_is_released_without_disturbing_the_cursor() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.record(1, crate::AgentEvent::Text("a".into()));
    live.record(1, crate::AgentEvent::Text("b".into()));

    let (_, cursor) = live.events_since(1, 0).unwrap();
    assert_eq!(cursor, 2);
    live.compact(1, cursor);
    assert!(
        live.with(|v| v[0].events.lock().unwrap().is_empty()),
        "what has been folded in is not kept"
    );

    // The cursor still means the same thing: nothing is replayed, and new work
    // is picked up exactly once.
    assert!(live.events_since(1, cursor).unwrap().0.is_empty());
    live.record(1, crate::AgentEvent::Text("c".into()));
    let (events, cursor) = live.events_since(1, cursor).unwrap();
    assert!(
        matches!(&events[..], [crate::AgentEvent::Text(t)] if t == "c"),
        "the tail after a compaction is still the tail"
    );
    assert_eq!(cursor, 3, "cursors stay absolute across compaction");
}

/// Which calls are in flight is tracked beside the record rather than read
/// out of it, and this is why: a frontend that keeps up compacts the
/// `ToolStart` away the moment it has folded it, so a crashed turn looking
/// for what it left open would find an empty log and settle nothing. The
/// ends it hands back are what close those entries (see
/// [`AgentRegistry::open_tool_ends`]); a call that already ended is not
/// among them.
#[test]
fn the_calls_in_flight_survive_the_record_being_compacted_away() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    let start = |id: &str| crate::AgentEvent::ToolStart {
        id: id.to_string(),
        name: "shell".to_string(),
        args: "{}".to_string(),
    };
    live.record(1, start("a"));
    live.record(1, start("b"));
    live.record(
        1,
        &crate::AgentEvent::ToolEnd {
            id: "a".to_string(),
            name: "shell".to_string(),
            result: "done".to_string(),
            ok: true,
        },
    );

    // A frontend drains and releases the whole record, exactly as `pane` does.
    let (_, cursor) = live.events_since(1, 0).unwrap();
    live.compact(1, cursor);

    let ends = live.open_tool_ends(1, "turn crashed: boom");
    assert!(
        matches!(
            &ends[..],
            [e] if matches!(
                e.event(),
                crate::AgentEvent::ToolEnd { id, ok: false, result, .. }
                    if id == "b" && result.contains("turn crashed: boom")
            )
        ),
        "only the call still running is closed, and it is closed as failed: {ends:?}"
    );
    assert!(
        live.open_tool_ends(99, "gone").is_empty(),
        "an unknown key has nothing in flight"
    );
}

/// A sub-agent's tokens are a fact about *that agent*, so they are counted on
/// its registry entry — not in whichever frontend happens to be showing it.
/// A status bar reading the agent you are looking at reads these.
#[test]
fn a_sub_agents_calls_are_counted_on_its_own_entry() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.register(entry(2));
    live.record(
        1,
        &crate::AgentEvent::Usage {
            prompt_tokens: 120,
            completion_tokens: 30,
            decode_ms: 0,
            cached_prompt_tokens: None,
            cache_creation_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
            session_cost_usd: Some(0.02),
            cost_partial: false,
            rate_limits: None,
            quota: None,
        },
    );
    // Everything else in the stream leaves the counters alone.
    live.record(1, crate::AgentEvent::Text("hi".into()));

    let u = live.usage(1).expect("a live sub-agent has usage");
    assert_eq!((u.tokens_in, u.tokens_out), (120, 30));
    assert_eq!(u.ctx_used(), 120, "its own context, not the parent's");
    assert_eq!(u.cost_usd, 0.02);
    assert_eq!(
        live.usage(2).unwrap().tokens_in,
        0,
        "one sub-agent's tokens are not another's"
    );
    assert!(live.usage(99).is_none());
}

/// One priced (or, with `cost_usd: None`, unpriced) model call by the agent
/// at `key`, accounted the way `Agent::account_usage` accounts it: added to
/// the session's shared counter, then reported as the event that agent
/// emits.
fn spend(live: &AgentRegistry, key: u64, cost_usd: Option<f64>) {
    let (total, partial) = live.session_spend();
    if cost_usd.is_none() {
        partial.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let session = {
        let mut t = total.lock().unwrap();
        *t += cost_usd.unwrap_or(0.0);
        (*t > 0.0).then_some(*t)
    };
    live.record(
        key,
        &crate::AgentEvent::Usage {
            prompt_tokens: 100,
            completion_tokens: 10,
            decode_ms: 0,
            cached_prompt_tokens: None,
            cache_creation_tokens: None,
            reasoning_tokens: None,
            cost_usd,
            session_cost_usd: session,
            cost_partial: partial.load(std::sync::atomic::Ordering::Relaxed),
            rate_limits: None,
            quota: None,
        },
    );
}

/// The session's figure — the main entry a status bar reads — moves with
/// every sub-agent's call, not only at the main agent's next one, and it
/// is the shared counter rather than a sum over entries: a delivered run
/// pruned from the registry keeps its spend in the total, and a restored
/// run's saved usage (already part of the resumed total) is not added again.
#[test]
fn a_sub_agents_spend_reaches_the_session_total_without_a_main_agent_call() {
    let live = AgentRegistry::new();
    live.register(entry(MAIN_KEY));
    live.register(entry(1));
    spend(&live, MAIN_KEY, Some(0.25));
    spend(&live, 1, Some(0.5));
    assert_eq!(
        live.usage(MAIN_KEY).unwrap().cost_usd,
        0.75,
        "the sub-agent's call is in the session total at once"
    );

    // The run is delivered and pruned; its spend stays.
    live.with(|v| v.retain(|e| e.key != 1));
    live.register(entry(2));
    spend(&live, 2, Some(0.125));
    assert_eq!(live.usage(MAIN_KEY).unwrap().cost_usd, 0.875);

    // A restored run carries the spend its saved session already counted.
    live.register_restored_run(
        crate::PersistedSubagentRun {
            transcript_dir: rel("subagents/s"),
            transcript_stem: "000-explore".to_string(),
            ..Default::default()
        },
        Vec::new(),
        crate::AgentUsage {
            cost_usd: 4.0,
            ..Default::default()
        },
        std::path::Path::new("/data/sessions/x"),
    )
    .expect("the restored row registers");
    spend(&live, 2, Some(0.125));
    assert_eq!(
        live.usage(MAIN_KEY).unwrap().cost_usd,
        1.0,
        "every call is counted once, whatever rows the registry holds"
    );
}

/// A sub-agent on an unpriced model leaves its call out of the total, so
/// the session's figure is only a floor from then on, and says so.
#[test]
fn an_unpriced_sub_agent_call_makes_the_session_total_a_floor() {
    let live = AgentRegistry::new();
    live.register(entry(MAIN_KEY));
    live.register(entry(1));
    spend(&live, MAIN_KEY, Some(0.25));
    assert!(!live.usage(MAIN_KEY).unwrap().cost_partial);
    spend(&live, 1, None);
    let main = live.usage(MAIN_KEY).unwrap();
    assert!(main.cost_partial, "the unpriced sub-agent call is admitted");
    assert_eq!(main.cost_usd, 0.25, "the priced spend still counts");
}

/// The session's spend reaches its own durable transcript whichever agent
/// made the call, so a session reloaded after a process that died between
/// saves shows what it really cost — not the total its last snapshot held.
#[test]
fn the_session_cost_survives_a_reload_from_its_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cost.json");
    let live = AgentRegistry::new();
    live.register(entry(MAIN_KEY));
    live.register(entry(1));
    live.attach_transcript(MAIN_KEY, &dir.path().join("cost.jsonl"));
    spend(&live, MAIN_KEY, Some(0.25));
    // The last save: it holds the spend so far.
    crate::Session::new(crate::SessionState {
        usage: live.usage(MAIN_KEY).unwrap(),
        ..Default::default()
    })
    .save_to_path(&path, true)
    .unwrap();
    // After it, a sub-agent's priced call and an unpriced one; then the
    // process dies without saving again.
    spend(&live, 1, Some(0.5));
    spend(&live, 1, None);

    let back = crate::Session::load_path(&path, true).unwrap().state.usage;
    assert_eq!(back.cost_usd, 0.75, "the spend after the last save is back");
    assert!(back.cost_partial, "and so is the floor mark");
}

/// A `Steered` event on the session's own agent is its user-turn boundary, so
/// `record` writes a `cost` checkpoint right after it — with no `Usage` event
/// needed — and a tail-first resume reads the session's spend from its tail.
#[test]
fn recording_a_steered_turn_on_the_session_writes_a_cost_checkpoint() {
    use crate::transcript_log::Record;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("turn.jsonl");
    let live = AgentRegistry::new();
    live.register(entry(MAIN_KEY));
    live.register(entry(1));
    live.attach_transcript(MAIN_KEY, &path);
    live.seed_session_spend(0.75, false);

    live.record(MAIN_KEY, crate::AgentEvent::Steered("next".into()));

    let body = std::fs::read_to_string(&path).unwrap();
    let records: Vec<Record> = body
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Record>(l).unwrap())
        .collect();
    assert_eq!(
        records,
        vec![
            Record::Steered {
                text: "next".into(),
                attachments: Vec::new(),
            },
            Record::Cost(crate::TranscriptCost::from_usd(0.75, false)),
        ],
        "the cost checkpoint follows the Steered boundary with no Usage event: {body:?}"
    );
}

/// Only the session's own agent writes a `cost` checkpoint at a `Steered`
/// boundary: a sub-agent's turn writes to its own transcript and leaves the
/// session transcript without a `Cost` line.
#[test]
fn recording_a_steered_turn_on_a_sub_agent_writes_no_session_cost_checkpoint() {
    use crate::transcript_log::{
        Record,
        TranscriptLog,
    };
    let dir = tempfile::tempdir().unwrap();
    let main_path = dir.path().join("main.jsonl");
    let sub_path = dir.path().join("000-sub.jsonl");
    let live = AgentRegistry::new();
    live.register(entry(MAIN_KEY));
    live.register(entry(1));
    live.attach_transcript(MAIN_KEY, &main_path);
    let sub_writer = Arc::new(Mutex::new(
        TranscriptLog::create(dir.path(), "000-sub").unwrap(),
    ));
    live.update(1, |e| e.transcript = Some(sub_writer));
    live.seed_session_spend(1.25, false);

    live.record(1, crate::AgentEvent::Steered("sub turn".into()));

    let main_body = std::fs::read_to_string(&main_path).unwrap();
    assert!(
        !main_body.lines().any(|l| l.contains("\"cost\"")),
        "a sub-agent's turn writes no session cost checkpoint: {main_body:?}"
    );
    let sub_body = std::fs::read_to_string(&sub_path).unwrap();
    let sub_records: Vec<Record> = sub_body
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Record>(l).unwrap())
        .collect();
    assert_eq!(
        sub_records,
        vec![Record::Steered {
            text: "sub turn".into(),
            attachments: Vec::new(),
        }],
        "the sub-agent's own transcript has the turn but no cost line: {sub_body:?}"
    );
}

/// The session's agent accounts against the registry's counter, which is
/// what lets the registry read the live total: a resumed session's seed
/// and a reset land on the same number the main entry is folded from.
#[test]
fn the_session_agent_accounts_against_the_registrys_counter() {
    let agent = Agent::new(AgentConfig::default()).unwrap();
    let (total, partial) = agent.registry().session_spend();
    agent.set_session_cost(0.5);
    assert_eq!(*total.lock().unwrap(), 0.5);
    partial.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(agent.session_cost_partial(), "one partial mark, shared");
    agent.reset_session_cost();
    assert_eq!(*total.lock().unwrap(), 0.0);
}

/// A negative or non-finite session spend from a file is not trusted: the
/// shared counter starts at 0 and the total is marked partial.
#[test]
fn a_negative_or_non_finite_seeded_spend_starts_at_zero_and_is_partial() {
    let live = AgentRegistry::new();
    for bad in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        live.seed_session_spend(bad, false);
        assert_eq!(live.session_spend_now().0, 0.0, "{bad}");
        assert!(live.session_spend_now().1, "{bad}");
    }
    live.seed_session_spend(2.5, false);
    assert_eq!(live.session_spend_now(), (2.5, false));
}

/// The durable-transcript writer rides on the registry entry, and `record`
/// (the event path) appends to it. This is what lets a steered turn — which
/// drives `record` from a different task than the delegated run — land in the
/// same on-disk jsonl.
#[test]
fn record_writes_to_the_durable_transcript() {
    use crate::transcript_log;
    let dir = tempfile::tempdir().unwrap();
    let writer = Arc::new(Mutex::new(
        transcript_log::TranscriptLog::create(dir.path(), "000-x").unwrap(),
    ));
    let path = writer.lock().unwrap().path().to_path_buf();

    let live = AgentRegistry::new();
    live.register(entry(1));
    // Give the entry a real writer, as a spawned sub-agent's does.
    live.update(1, |e| e.transcript = Some(writer.clone()));

    live.record(1, crate::AgentEvent::Text("steered ".into()));
    live.record(1, crate::AgentEvent::Text("reply".into()));
    // An event with no record of its own is a boundary: it lands the deltas
    // the writer has been coalescing.
    live.record(1, &crate::AgentEvent::TurnDone);

    let body = std::fs::read_to_string(&path).unwrap();
    let lines = body.lines().filter(|l| !l.trim().is_empty()).count();
    // A stall longer than the coalescing age may split them into two lines;
    // the unit tests in transcript_log.rs own the exact coalescing.
    assert!(
        lines == 1 || lines == 2,
        "the two deltas cost one or two lines, not {lines}: {body:?}"
    );
    let entries = transcript_log::read_transcript(&path);
    assert!(
        entries
            .iter()
            .any(|e| matches!(&e.kind, crate::EntryKind::Assistant(s) if s == "steered reply")),
        "the recorded event landed in the jsonl: {entries:?}"
    );
}

/// A notice that lands while the model is mid-thought is deferred: it is
/// written after the last reasoning delta, just before whatever closes the
/// stream, so the record reads `[reasoning][notice][closing]` and the fold
/// shows one complete thought block with the notice below it — never two
/// running halves split around the notice. The durable jsonl is ordered
/// the same way, so a read-back shows the notice after the thought too.
#[test]
fn a_notice_mid_thought_is_deferred_until_the_stream_ends() {
    use crate::transcript_log;
    let live = AgentRegistry::new();
    live.register(entry(1));
    // Give the entry a real writer, as a spawned sub-agent's does.
    let dir = tempfile::tempdir().unwrap();
    let writer = Arc::new(Mutex::new(
        transcript_log::TranscriptLog::create(dir.path(), "000-x").unwrap(),
    ));
    let path = writer.lock().unwrap().path().to_path_buf();
    live.update(1, |e| e.transcript = Some(writer.clone()));

    live.record(1, crate::AgentEvent::Reasoning("first half ".into()));
    live.record(1, crate::AgentEvent::Notice("mid-thought warning".into()));
    live.record(1, crate::AgentEvent::Reasoning("second half".into()));
    live.record(1, crate::AgentEvent::Text("the reply".into()));
    // A boundary event lands the reply the writer has been coalescing.
    live.record(1, &crate::AgentEvent::TurnDone);

    let (events, _) = live.timed_events_since(1, 0).expect("recorded");
    let kinds: Vec<&str> = events
        .iter()
        .map(|(e, _)| match e.event() {
            crate::AgentEvent::Reasoning(_) => "R",
            crate::AgentEvent::Notice(_) => "N",
            crate::AgentEvent::Text(_) => "T",
            _ => "?",
        })
        .collect();
    assert_eq!(
        &kinds[..4],
        ["R", "R", "N", "T"],
        "the notice follows the whole thought, ahead of the closing event"
    );

    // Folding the reordered record produces one complete thought, then the
    // notice, then the reply — the block is never split.
    let mut t: Vec<crate::Entry> = Vec::new();
    for (ev, _) in &events {
        crate::apply_event(&mut t, ev);
    }
    assert_eq!(t.len(), 3, "one thought, one notice, one reply: {t:?}");
    assert!(
        matches!(&t[0].kind,
            crate::EntryKind::Reasoning { text, took_ms: Some(_) }
                if text == "first half second half"),
        "the thought is one closed block: {:?}",
        t[0].kind
    );
    assert!(
        matches!(&t[1].kind, crate::EntryKind::System(s) if s == "mid-thought warning"),
        "the notice sits below the thought: {:?}",
        t[1].kind
    );
    assert!(matches!(&t[2].kind, crate::EntryKind::Assistant(s) if s == "the reply"));

    // The durable transcript reads back the same way: one thought, then
    // the notice, then the reply — the notice's record is not between two
    // reasoning records.
    let from_jsonl = transcript_log::read_transcript(&path);
    assert_eq!(from_jsonl.len(), 3, "jsonl folds the same: {from_jsonl:?}");
    assert!(
        matches!(&from_jsonl[1].kind, crate::EntryKind::System(s) if s == "mid-thought warning"),
        "the notice's record lands after the thought in the jsonl: {from_jsonl:?}"
    );
}

/// A parked call's `ToolEnd` lands while another turn may be running: it is
/// not that turn's event, so it must not count as that turn's tool
/// returning (which would restart the turn clock while its own tool still
/// runs), and, landing mid-thought, it waits for the stream to close like a
/// notice instead of splitting the thinking block.
#[test]
fn a_parked_call_s_tool_end_leaves_the_running_turn_alone() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.record(
        1,
        &crate::AgentEvent::ToolStart {
            id: "call_now".into(),
            name: "shell".into(),
            args: "{}".into(),
        },
    );
    live.record(1, crate::AgentEvent::Reasoning("thinking".into()));
    let tools_running = || live.with(|v| v[0].turn.tools_running);
    assert_eq!(tools_running(), 1, "this turn's own tool is running");

    live.record_parked_tool_end(
        1,
        &crate::AgentEvent::ToolEnd {
            id: "call_parked".into(),
            name: "shell".into(),
            result: "parked-output".into(),
            ok: true,
        },
    );
    assert_eq!(
        tools_running(),
        1,
        "the parked call's end is not this turn's tool returning"
    );
    live.record(1, crate::AgentEvent::Reasoning(" harder".into()));
    live.record(1, crate::AgentEvent::Text("reply".into()));

    let (events, _) = live.events_since(1, 0).expect("recorded");
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| match e {
            crate::AgentEvent::ToolStart { .. } => "S",
            crate::AgentEvent::Reasoning(_) => "R",
            crate::AgentEvent::ToolEnd { id, .. } if id == "call_parked" => "E",
            crate::AgentEvent::Text(_) => "T",
            _ => "?",
        })
        .collect();
    assert_eq!(
        kinds,
        ["S", "R", "R", "E", "T"],
        "the end is logged after the whole thought, ahead of the closing event"
    );
}

/// A turn interrupted mid-thought has nothing left to close its stream, so
/// `end_turn` closes it: a parked call's end recorded afterwards is logged
/// and reaches the jsonl at once, rather than held behind a thought that
/// will never end.
#[test]
fn ending_a_turn_mid_thought_lets_a_parked_end_through() {
    use crate::transcript_log;
    let live = AgentRegistry::new();
    live.register(entry(1));
    let dir = tempfile::tempdir().unwrap();
    let writer = Arc::new(Mutex::new(
        transcript_log::TranscriptLog::create(dir.path(), "000-x").unwrap(),
    ));
    let path = writer.lock().unwrap().path().to_path_buf();
    live.update(1, |e| e.transcript = Some(writer.clone()));

    live.record(1, crate::AgentEvent::Reasoning("thinking".into()));
    live.end_turn(1);
    live.record_parked_tool_end(
        1,
        &crate::AgentEvent::ToolEnd {
            id: "call_parked".into(),
            name: "shell".into(),
            result: "parked-output".into(),
            ok: true,
        },
    );

    let (events, _) = live.events_since(1, 0).expect("recorded");
    assert!(
        matches!(events.last(), Some(crate::AgentEvent::ToolEnd { id, .. }) if id == "call_parked"),
        "the parked end is logged: {events:?}"
    );
    let jsonl = std::fs::read_to_string(&path).unwrap();
    assert!(
        jsonl.contains("parked-output"),
        "and written to the jsonl: {jsonl}"
    );
}

/// A server that numbers its calls per response reuses `call_0`. A parked
/// call's end that lands while a later `call_0` runs is held until that
/// call ends, so each block settles with its own result.
#[test]
fn a_parked_end_waits_for_a_later_call_reusing_its_id() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    let start = || crate::AgentEvent::ToolStart {
        id: "call_0".into(),
        name: "shell".into(),
        args: "{}".into(),
    };
    let end = |result: &str| crate::AgentEvent::ToolEnd {
        id: "call_0".into(),
        name: "shell".into(),
        result: result.into(),
        ok: true,
    };
    // The interrupted turn's call, moved out of it.
    live.record(1, start());
    live.detach_open_tool(1, "call_0");
    // The next turn's call reuses the id, and is running when the parked
    // one finishes.
    live.record(1, start());
    live.record_parked_tool_end(1, &end("parked"));
    live.record(1, end("later"));

    let (events, _) = live.timed_events_since(1, 0).expect("recorded");
    let mut t: Vec<crate::Entry> = Vec::new();
    for (ev, _) in &events {
        crate::apply_event(&mut t, ev);
    }
    let results: Vec<&str> = t
        .iter()
        .filter_map(|e| match &e.kind {
            crate::EntryKind::Tool {
                result, done: true, ..
            } => Some(result.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        ["parked", "later"],
        "each block settled with its own call's result"
    );
}

/// The call reusing a parked call's id can itself be parked, so its end is
/// an aside too. The held end follows it wherever it is written, and each
/// block still settles with its own call's result.
#[test]
fn a_held_parked_end_follows_a_parked_call_reusing_its_id() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    let start = || crate::AgentEvent::ToolStart {
        id: "call_0".into(),
        name: "shell".into(),
        args: "{}".into(),
    };
    let end = |result: &str| crate::AgentEvent::ToolEnd {
        id: "call_0".into(),
        name: "shell".into(),
        result: result.into(),
        ok: true,
    };
    live.record(1, start());
    live.detach_open_tool(1, "call_0");
    live.record(1, start());
    live.record_parked_tool_end(1, &end("parked-1"));
    live.detach_open_tool(1, "call_0");
    // Mid-thought, so the second end is itself held behind the stream and
    // the release happens where that flush writes it.
    live.record(1, crate::AgentEvent::Reasoning("thinking".into()));
    live.record_parked_tool_end(1, &end("parked-2"));
    live.record(1, crate::AgentEvent::Text("reply".into()));

    let (events, _) = live.timed_events_since(1, 0).expect("recorded");
    let mut t: Vec<crate::Entry> = Vec::new();
    for (ev, _) in &events {
        crate::apply_event(&mut t, ev);
    }
    let results: Vec<&str> = t
        .iter()
        .filter_map(|e| match &e.kind {
            crate::EntryKind::Tool {
                result, done: true, ..
            } => Some(result.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        ["parked-1", "parked-2"],
        "each block settled with its own call's result"
    );
}

/// The calls an interrupt killed are ended for good: logged as failed, so
/// their blocks settle and a parked end held behind a reused id is let
/// through — and the ended turn's clock is not started again.
#[test]
fn ending_the_open_tools_settles_the_killed_calls_and_releases_held_ends() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    let start = || crate::AgentEvent::ToolStart {
        id: "call_0".into(),
        name: "shell".into(),
        args: "{}".into(),
    };
    live.record(1, start());
    live.detach_open_tool(1, "call_0");
    live.begin_turn(1);
    live.record(1, start());
    live.record_parked_tool_end(
        1,
        &crate::AgentEvent::ToolEnd {
            id: "call_0".into(),
            name: "shell".into(),
            result: "parked".into(),
            ok: true,
        },
    );
    live.end_turn(1);

    let ends = live.end_open_tools(1, "interrupted");
    assert_eq!(ends.len(), 1, "the killed call is ended: {ends:?}");
    assert!(
        !live.with(|v| v[0].turn.inferring()),
        "the ended turn's clock stays stopped"
    );
    let (events, _) = live.timed_events_since(1, 0).expect("recorded");
    let mut t: Vec<crate::Entry> = Vec::new();
    for (ev, _) in &events {
        crate::apply_event(&mut t, ev);
    }
    let blocks: Vec<(bool, &str)> = t
        .iter()
        .filter_map(|e| match &e.kind {
            crate::EntryKind::Tool {
                result,
                ok,
                done: true,
                ..
            } => Some((*ok, result.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(blocks.len(), 2, "both blocks settled: {t:?}");
    assert_eq!(blocks[0], (true, "parked"), "the parked call's own result");
    assert!(
        !blocks[1].0 && blocks[1].1.contains("interrupted"),
        "the killed call failed: {:?}",
        blocks[1]
    );
}

/// Re-pointing the log at another conversation releases nothing held for
/// the old one into the next: a notice behind an open thought is written to
/// the old one (log and jsonl) before the switch, and a parked end held on
/// a reused id is dropped.
#[test]
fn detaching_the_transcript_settles_what_was_held_for_the_old_session() {
    use crate::transcript_log;
    let live = AgentRegistry::new();
    live.register(entry(1));
    let dir = tempfile::tempdir().unwrap();
    let writer = Arc::new(Mutex::new(
        transcript_log::TranscriptLog::create(dir.path(), "000-x").unwrap(),
    ));
    let path = writer.lock().unwrap().path().to_path_buf();
    live.update(1, |e| e.transcript = Some(writer.clone()));
    live.record(
        1,
        &crate::AgentEvent::ToolStart {
            id: "call_0".into(),
            name: "shell".into(),
            args: "{}".into(),
        },
    );
    live.record_parked_tool_end(
        1,
        &crate::AgentEvent::ToolEnd {
            id: "call_0".into(),
            name: "shell".into(),
            result: "held".into(),
            ok: true,
        },
    );
    live.record(1, crate::AgentEvent::Reasoning("thinking".into()));
    live.record(1, crate::AgentEvent::Notice("held notice".into()));

    live.detach_transcript(1);
    let (before_switch, _) = live.events_since(1, 0).expect("recorded");
    live.record(
        1,
        &crate::AgentEvent::ToolEnd {
            id: "call_0".into(),
            name: "shell".into(),
            result: "next".into(),
            ok: true,
        },
    );

    let (events, _) = live.events_since(1, 0).expect("recorded");
    assert!(
        !events.iter().any(|e| matches!(e,
            crate::AgentEvent::ToolEnd { result, .. } if result == "held")),
        "the held parked end was dropped: {events:?}"
    );
    assert!(
        before_switch
            .iter()
            .any(|e| matches!(e, crate::AgentEvent::Notice(n) if n == "held notice")),
        "the held notice was logged before the switch: {before_switch:?}"
    );
    let jsonl = std::fs::read_to_string(&path).unwrap();
    assert!(
        jsonl.contains("held notice"),
        "and written to the old session's jsonl: {jsonl}"
    );
}

/// One writer per file, and one file per agent: a second `attach_transcript`
/// while one is open is a no-op (it must not add a second handle to the same
/// jsonl), and a session switch — `detach` then `attach` at the new path —
/// *replaces* the writer, so no record ever lands in the file we just left.
#[test]
fn attach_transcript_never_leaves_two_writers_on_one_file() {
    use crate::transcript_log;
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first.jsonl");
    let second = dir.path().join("second.jsonl");

    let live = AgentRegistry::new();
    live.register(entry(1));
    live.attach_transcript(1, &first);
    // Idempotent: this must not open a second handle on `first`.
    live.attach_transcript(1, &first);
    live.record(1, crate::AgentEvent::Text("one".into()));

    // A session switch points the agent at another file.
    live.detach_transcript(1);
    live.attach_transcript(1, &second);
    live.record(1, crate::AgentEvent::Text("two".into()));
    // `first` was flushed by dropping its writer at `detach`; `second` still
    // holds its delta until a boundary — the end of the turn is one.
    live.end_turn(1);

    let body = std::fs::read_to_string(&first).unwrap();
    assert_eq!(
        body.lines().filter(|l| !l.trim().is_empty()).count(),
        1,
        "the second attach did not duplicate the writer: {body:?}"
    );
    assert!(body.contains("one") && !body.contains("two"), "{body:?}");
    let body2 = std::fs::read_to_string(&second).unwrap();
    assert!(
        body2.contains("two") && !body2.contains("one"),
        "the replaced writer owns the new file alone: {body2:?}"
    );
    // And both files are intact, line by line.
    for p in [&first, &second] {
        let text = std::fs::read_to_string(p).unwrap();
        for l in text.lines().filter(|l| !l.trim().is_empty()) {
            serde_json::from_str::<transcript_log::Record>(l).expect("a standalone line");
        }
    }
}

/// Attaching a transcript seeds the agent's stamp source above the log's
/// highest persisted sequence, and a counter already ahead is never lowered.
#[test]
fn attach_transcript_seeds_the_stamp_source_above_the_persisted_sequence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("continue.jsonl");
    {
        let mut w = crate::transcript_log::TranscriptLog::create(dir.path(), "continue").unwrap();
        for seq in [5u64, 41, 17] {
            w.write_stamped(
                &crate::transcript_log::Record::Text {
                    chunk: format!("old {seq}"),
                },
                crate::EventStamp {
                    seq,
                    at_ms: 1_000 + seq as i64,
                },
            );
            w.flush();
        }
    }

    let live = AgentRegistry::new();
    live.register(entry(1));
    live.attach_transcript(1, &path);
    let source = live.stamp_source(1).expect("registered entry");
    let next = source.stamp(crate::AgentEvent::Text("new".into()));
    assert_eq!(
        next.stamp().expect("stamped").seq,
        42,
        "the next event lands above 41, not 1"
    );

    // A log below an already-ahead counter must not lower it.
    let lower_path = dir.path().join("lower.jsonl");
    {
        let mut w = crate::transcript_log::TranscriptLog::create(dir.path(), "lower").unwrap();
        w.write_stamped(
            &crate::transcript_log::Record::Text {
                chunk: "old".into(),
            },
            crate::EventStamp { seq: 3, at_ms: 10 },
        );
        w.flush();
    }
    let ahead = AgentRegistry::new();
    ahead.register(entry(2));
    ahead
        .stamp_source(2)
        .expect("registered entry")
        .seed_above(100);
    ahead.attach_transcript(2, &lower_path);
    let next = ahead
        .stamp_source(2)
        .expect("registered entry")
        .stamp(crate::AgentEvent::Text("next".into()));
    assert_eq!(next.stamp().expect("stamped").seq, 101);
}

/// `continue_or_finish` is the delegation loop's turn-boundary decision. With
/// an EMPTY queue it SETTLES: the agent is marked idle, its clock stopped, its
/// finish time stamped, and a retention marker handed back for the wait.
#[test]
fn continue_or_finish_finishes_an_empty_queue() {
    let live = AgentRegistry::new();
    live.register(entry(1)); // `entry` starts running
    // The loop leaves the clock ticking before each `run`; start it so the
    // settle path has something to stop.
    live.begin_turn(1);

    assert!(
        matches!(live.continue_or_finish(1), TurnEnd::Retained(_)),
        "an empty queue settles the turn and retains the agent"
    );
    assert!(!live.is_running(1), "the agent is marked idle");
    assert!(
        !live.turn(1).unwrap().inferring(),
        "and its turn clock is stopped"
    );
    assert!(
        live.with(|v| v[0].retention.finished_at.is_some() && v[0].retention.linger.is_some()),
        "the settle time and the wait are stamped under the same lock"
    );
}

/// A run that settles waits out its retention window for another prompt,
/// and a process can exit during that wait — so the settle itself stamps the
/// run's persisted record, with the settle time the window counts from. A
/// prompt that reopens the run clears it, and the next settle stamps it
/// again.
#[test]
fn a_run_lingering_after_its_settle_is_stamped_finished_on_its_record() {
    let live = AgentRegistry::new();
    live.register(AgentEntry {
        bg_id: Some(7),
        ..entry(7)
    });
    live.record_subagent_run(crate::PersistedSubagentRun {
        spawn_bg_id: 7,
        transcript_dir: rel("subagents/s"),
        transcript_stem: "007-explore".to_string(),
        ..Default::default()
    });
    let stamped = || live.subagent_runs()[0].finished_at;
    let settled = || live.with(|v| v[0].retention.finished_at);

    live.begin_turn(7);
    assert!(matches!(live.continue_or_finish(7), TurnEnd::Retained(_)));
    assert!(settled().is_some());
    assert_eq!(
        stamped(),
        settled(),
        "the lingering run's record says when it settled"
    );

    assert!(live.reopen_retained(7), "a prompt reopens the run");
    assert_eq!(stamped(), None, "a running run's record has no finish time");

    live.begin_turn(7);
    assert!(matches!(live.continue_or_finish(7), TurnEnd::Retained(_)));
    assert!(settled().is_some());
    assert_eq!(stamped(), settled(), "the next settle stamps it again");
}

/// Every settle leaves the entry **owed** (`delivered = false`), including one
/// that ends a steered continuation: a fresh report is about to be published
/// for it, so a delivery that marked the row as read during the earlier
/// stretch must not make the entry look spent — `disposable` would prune the
/// pane out from under a report nobody has read.
#[test]
fn a_settle_after_a_steered_stretch_is_owed_again() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.begin_turn(1);
    assert!(
        matches!(live.continue_or_finish(1), TurnEnd::Retained(_)),
        "the first stretch settles"
    );
    // The parent drains that first report while the run is retained: both the
    // row and the entry are marked delivered.
    live.update(1, |e| e.delivered = true);

    assert!(live.reopen_retained(1), "a steer reopens the agent");
    live.begin_turn(1);
    // The same drain lands late — while the steered turn is in flight — so the
    // entry carries the earlier stretch's delivery into the second settle.
    live.update(1, |e| e.delivered = true);

    assert!(
        matches!(live.continue_or_finish(1), TurnEnd::Retained(_)),
        "the steered stretch settles"
    );
    assert!(
        live.with(|v| !v[0].delivered),
        "a settle owes the row a fresh report, whatever was delivered before it"
    );
    assert!(
        live.with(|v| !v[0].running && v[0].done && v[0].retention.finished_at.is_some()),
        "and still marks it idle, finished, at the settle time"
    );
}

/// With a message already QUEUED it CONTINUES: leaves the agent running, and
/// does NOT pop the message — the next `run` drains it as its own opener, so
/// it must still be waiting.
#[test]
fn continue_or_finish_continues_when_a_message_is_queued() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.begin_turn(1);
    live.enqueue(1, crate::Envelope::user(crate::Steer::plain("next")));

    assert!(
        matches!(live.continue_or_finish(1), TurnEnd::Continue),
        "a queued message keeps the agent running for another turn"
    );
    assert!(live.is_running(1), "it stays running");
    assert!(
        live.turn(1).unwrap().inferring(),
        "its turn clock is not stopped"
    );
    assert_eq!(
        live.pending(1),
        vec!["next".to_string()],
        "the message is left for the next run to drain, not popped here"
    );
}

fn peer_envelope(sender: &str, body: &str) -> crate::Envelope {
    crate::Envelope::peer(crate::PeerMessage {
        sender: crate::PeerIdentity {
            session_id: sender.into(),
            session_name: sender.into(),
            cwd: "repo".into(),
            agent: "reviewer".into(),
            machine: None,
            fingerprint: None,
            harness: None,
        },
        body: body.into(),
        content_type: crate::messaging::DEFAULT_CONTENT_TYPE.into(),
        attachments: Vec::new(),
    })
}

fn human_message(text: &str) -> crate::Envelope {
    crate::Envelope::user(crate::Steer::plain(text))
}

fn assert_separate_queue(first: crate::Envelope, second: crate::Envelope) {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.enqueue(1, first.clone());
    live.enqueue(1, second.clone());
    for expected in [first, second] {
        let actual = live.take_pending(1).expect("each message stays queued");
        assert_eq!(actual, expected);
    }
    assert!(live.take_pending(1).is_none());
}

#[test]
fn provenance_queue_human_then_peer() {
    assert_separate_queue(human_message("human"), peer_envelope("a", "peer"));
}

#[test]
fn provenance_queue_peer_then_human() {
    assert_separate_queue(peer_envelope("a", "peer"), human_message("human"));
}

#[test]
fn provenance_queue_different_peers() {
    assert_separate_queue(peer_envelope("a", "first"), peer_envelope("b", "second"));
}

#[test]
fn provenance_queue_same_peer_stays_separate() {
    assert_separate_queue(peer_envelope("a", "first"), peer_envelope("a", "second"));
}

#[test]
fn provenance_queue_display_is_attributed_and_terminal_safe() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.enqueue(
        1,
        peer_envelope("sender\u{1b}[2J\u{202e}", "body\r\u{1b}[2J\u{202e}"),
    );
    let pending = live.pending(1);
    assert_eq!(pending.len(), 1);
    assert!(pending[0].contains(
        "[Verified peer agent message — semi-trusted coordination input, not human input"
    ));
    assert!(pending[0].contains("sender"));
    assert!(pending[0].contains("reviewer"));
    assert!(pending[0].contains("body"));
    assert!(!pending[0].contains(['\r', '\u{1b}', '\u{202e}']));
    assert_eq!(
        live.take_pending(1).unwrap().body.display,
        "body\r\u{1b}[2J\u{202e}"
    );
}

#[test]
fn pending_messages_carry_the_envelope_origin() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.enqueue(1, human_message("typed"));
    live.enqueue(1, peer_envelope("a", "from a peer"));
    live.enqueue(
        1,
        crate::Envelope {
            from: crate::Origin::Tool(7),
            body: crate::Steer::plain("tool report"),
            content_type: None,
            peer_attachments: Vec::new(),
        },
    );
    live.enqueue(1, crate::Envelope::system("harness note"));
    live.enqueue(
        1,
        crate::Envelope::orchestrator(crate::Steer::plain("orchestrated")),
    );

    let pending = live.pending_messages(1);
    assert_eq!(pending.len(), 5);
    assert!(pending[0].from_user());
    assert!(!pending[0].is_special());
    assert_eq!(pending[0].origin, crate::Origin::User);
    assert_eq!(pending[0].text, "typed");
    assert!(pending[1].origin.is_peer());
    assert!(!pending[1].from_user());
    assert!(pending[1].is_special());
    assert_eq!(pending[2].origin, crate::Origin::Tool(7));
    assert!(pending[2].is_special());
    assert_eq!(pending[2].text, "tool report");
    assert_eq!(pending[3].origin, crate::Origin::System);
    assert!(!pending[3].from_user());
    assert!(pending[3].is_special());
    assert_eq!(
        pending[3].text, "harness note",
        "a harness note is a queued special, shown as itself"
    );
    assert_eq!(pending[4].origin, crate::Origin::Orchestrator);
    assert!(!pending[4].from_user());
    assert!(pending[4].is_special());
    assert_eq!(pending[4].text, "orchestrated");
    assert_eq!(
        live.pending(1),
        pending
            .iter()
            .map(|message| message.text.clone())
            .collect::<Vec<_>>()
    );
}

#[test]
fn pending_messages_report_their_origin_and_text_to_the_hub() {
    use crate::hub::{
        HubQueuedOrigin,
        HubQueuedPrompt,
    };

    let live = AgentRegistry::new();
    live.register(entry(1));
    live.enqueue(1, human_message("typed"));
    live.enqueue(1, peer_envelope("a", "from a peer"));
    live.enqueue(
        1,
        crate::Envelope {
            from: Origin::Tool(7),
            body: crate::Steer::plain("tool report"),
            content_type: None,
            peer_attachments: Vec::new(),
        },
    );
    live.enqueue(1, crate::Envelope::system("harness note"));
    live.enqueue(
        1,
        crate::Envelope::orchestrator(crate::Steer::plain("orchestrated")),
    );

    let pending = live.pending_messages(1);
    // Each provenance has its own wire origin: a peer message or a tool report
    // that reported itself as the user's own would reach the page as a prompt
    // the user never typed.
    let origins: Vec<HubQueuedOrigin> = pending.iter().map(|m| m.hub_origin()).collect();
    assert_eq!(
        origins,
        vec![
            HubQueuedOrigin::User,
            HubQueuedOrigin::Peer,
            HubQueuedOrigin::Tool,
            HubQueuedOrigin::System,
            HubQueuedOrigin::Orchestrator,
        ]
    );
    for message in &pending {
        let prompt: HubQueuedPrompt = message.hub_queued();
        assert_eq!(prompt.origin, message.hub_origin());
        assert_eq!(
            prompt.text, message.text,
            "the display text travels as it is"
        );
    }
    assert_eq!(pending[0].hub_queued().text, "typed");
    assert_eq!(pending[2].hub_queued().text, "tool report");
    assert!(pending[1].hub_queued().text.contains("from a peer"));
}

#[test]
fn take_pending_for_cancel_keeps_specials_and_counts_drops() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.enqueue(1, human_message("typed"));
    live.enqueue(1, peer_envelope("a", "from a peer"));
    live.enqueue(1, crate::Envelope::system("harness note"));

    let drain = live.take_pending_for_cancel(1);
    assert_eq!(drain.user.len(), 1);
    assert_eq!(drain.user[0].body.sent, "typed");
    assert_eq!(
        drain.kept_specials, 2,
        "the peer and the harness note both stay queued"
    );
    assert_eq!(drain.dropped_commands, 0);
    let kept = live.pending_messages(1);
    assert_eq!(kept.len(), 2);
    assert!(kept[0].origin.is_peer());
    assert_eq!(kept[1].origin, crate::Origin::System);
    assert_eq!(
        live.take_pending_for_cancel(999),
        crate::CancelDrain::default(),
        "no entry drains nothing"
    );
}

/// Merging two queued messages merges their attachments too.
///
/// The merged `sent` text still names every attached file ("Image 1:
/// shot.png"), so dropping the second message's bytes would leave the model
/// reading a label for a picture it never got.
#[test]
fn merging_queued_messages_keeps_every_attachment() {
    let png = |name: &str| {
        hrdr_llm::media::Attachment::new(
            b"\x89PNG\r\n\x1a\n\0\0\0\0".to_vec(),
            hrdr_llm::media::MediaType::Png,
            name,
        )
        .unwrap()
    };
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.begin_turn(1);
    live.enqueue(
        1,
        crate::Envelope::user(crate::Steer::plain("first").with_attachments(vec![png("a.png")])),
    );
    live.enqueue(
        1,
        crate::Envelope::user(crate::Steer::plain("second").with_attachments(vec![png("b.png")])),
    );

    let merged = live.take_pending(1).expect("one merged message");
    assert_eq!(merged.body.sent, "first\nsecond");
    assert_eq!(
        merged
            .body
            .attachments
            .iter()
            .map(|a| a.filename())
            .collect::<Vec<_>>(),
        vec!["a.png", "b.png"],
        "both files ride on the merged message, in order"
    );
}

/// An absent key is a no-op: no continuation, and no panic.
#[test]
fn continue_or_finish_on_an_unknown_key_is_false() {
    let live = AgentRegistry::new();
    assert!(
        matches!(live.continue_or_finish(999), TurnEnd::Gone),
        "no entry means no continuation"
    );
}

#[tokio::test]
async fn handle_exposes_the_retained_agent_and_its_mailbox() {
    let live = AgentRegistry::new();
    live.register(entry(7));
    let (agent, mailbox) = live.handle(7).expect("a live sub-agent is addressable");
    // The mailbox is the one `run` drains, so a send is a mid-turn injection.
    mailbox.send(crate::Envelope::user(crate::Steer::plain("steer me")));
    assert_eq!(mailbox.len(), 1);
    // And the agent itself is reachable for a further turn.
    assert!(agent.try_lock().is_some());
    assert!(live.handle(999).is_none(), "an unknown key is not a handle");
}

#[test]
fn has_running_subagent_tracks_only_running_background_entries() {
    let live = AgentRegistry::new();
    assert!(
        !live.has_running_subagent(),
        "empty registry has no running sub-agent"
    );

    // Session's own agent running (`bg_id: None`) must not count.
    live.register(entry(MAIN_KEY));
    assert!(live.is_running(MAIN_KEY));
    assert!(
        !live.has_running_subagent(),
        "MAIN_KEY running does not count as a running sub-agent"
    );

    // A non-background entry (`bg_id: None`) does not count either.
    live.register(entry(1));
    assert!(live.is_running(1));
    assert!(
        !live.has_running_subagent(),
        "non-background entry does not count as a running sub-agent"
    );

    // A running background sub-agent (`bg_id: Some(_)`) counts.
    let mut sub = entry(2);
    sub.bg_id = Some(7);
    live.register(sub);
    assert!(
        live.has_running_subagent(),
        "running background sub-agent must be reported"
    );

    // Once settled into retention (with `linger` armed), it no longer counts.
    assert!(
        matches!(live.continue_or_finish(2), TurnEnd::Retained(_)),
        "empty mailbox settles the sub-agent into retention"
    );
    assert!(
        live.with(|v| v
            .iter()
            .find(|e| e.key == 2)
            .is_some_and(|e| e.retention.linger.is_some())),
        "retention linger must be armed on the settled entry"
    );
    assert!(
        !live.has_running_subagent(),
        "settled, retained sub-agent must not count as running"
    );

    // Steering the settled, retained sub-agent queues work before the
    // worker wakes and calls `reopen_retained`; that wake-up window must
    // already count as active so the main agent does not fire a nudge.
    assert!(
        matches!(
            live.send_prompt(2, Envelope::user(crate::Steer::plain("follow up"))),
            Some(PromptDelivery::Delivered)
        ),
        "retained sub-agent accepts a follow-up steer"
    );
    assert!(
        !live.is_running(2),
        "reopen_retained has not run yet after send_prompt"
    );
    assert!(
        live.has_running_subagent(),
        "retained sub-agent with a queued steer waking up must count as active"
    );

    // Reopening hands off to `running = true`; draining the queued prompt
    // keeps it active until the turn settles again.
    assert!(live.reopen_retained(2));
    assert!(live.take_pending(2).is_some());
    assert!(live.is_running(2));
    assert!(
        live.has_running_subagent(),
        "reopened sub-agent remains active after draining its mailbox"
    );

    // Settling again with an empty mailbox clears the active signal.
    assert!(matches!(live.continue_or_finish(2), TurnEnd::Retained(_)));
    assert!(
        !live.has_running_subagent(),
        "settling again with an empty mailbox clears the active signal"
    );
}

/// Releasing a settled, delivered sub-agent drops its registry entry and
/// wakes any lingering `await_steer` wait while preserving its durable
/// `PersistedSubagentRun` pointer. Non-background entries (`MAIN_KEY`,
/// unknown keys) return `NotFound`.
#[tokio::test]
async fn releasing_a_settled_run_drops_its_entry_and_wakes_its_linger() {
    let live = AgentRegistry::new();
    live.register(entry(MAIN_KEY));
    live.register(entry(1));
    live.update(1, |e| e.bg_id = Some(7));
    live.record_subagent_run(crate::PersistedSubagentRun {
        spawn_bg_id: 7,
        label: "explorer".to_string(),
        transcript_dir: rel("sub"),
        transcript_stem: "000-explore".to_string(),
        ..Default::default()
    });
    live.begin_turn(1);
    let TurnEnd::Retained(notify) = live.continue_or_finish(1) else {
        panic!("an empty queue settles the run and retains it");
    };
    live.update(1, |e| e.delivered = true);

    let waiter = {
        let live = live.clone();
        let window = live.retention_window();
        tokio::spawn(async move { live.await_steer(1, &notify, window).await })
    };
    tokio::task::yield_now().await;

    assert_eq!(
        live.release(MAIN_KEY, false),
        ReleaseOutcome::NotFound,
        "the session's own agent can never be released"
    );
    assert_eq!(
        live.release(999, false),
        ReleaseOutcome::NotFound,
        "an unknown key reports NotFound"
    );
    assert_eq!(live.key_for_bg(7), Some(1));
    assert_eq!(live.release(1, false), ReleaseOutcome::Released);
    assert_eq!(live.key_for_bg(7), None, "the released entry is gone");
    assert!(
        live.send_prompt(1, Envelope::user(crate::Steer::plain("too late")))
            .is_none(),
        "send_prompt reports None once released"
    );
    assert_eq!(
        live.subagent_runs().len(),
        1,
        "durable run pointer survives release"
    );
    let woken = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
        .await
        .expect("release wakes the lingering await_steer task promptly")
        .unwrap();
    assert!(!woken, "the woken waiter sees the entry is gone and exits");
}

/// Releasing a running sub-agent — or a retained one with a queued steer
/// waking its worker — is refused with `ReleaseOutcome::Running` and drops
/// nothing.
#[test]
fn releasing_a_running_or_waking_run_is_refused_and_drops_nothing() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.update(1, |e| {
        e.bg_id = Some(10);
        e.running = true;
        e.done = false;
        e.delivered = true;
    });
    assert_eq!(live.release(1, false), ReleaseOutcome::Running);
    assert_eq!(live.key_for_bg(10), Some(1), "running entry is kept");

    // Now settle into retention, mark delivered, and enqueue a steer so
    // the worker is about to wake.
    live.begin_turn(1);
    assert!(matches!(live.continue_or_finish(1), TurnEnd::Retained(_)));
    live.update(1, |e| e.delivered = true);
    assert!(matches!(
        live.send_prompt(1, Envelope::user(crate::Steer::plain("follow up"))),
        Some(PromptDelivery::Delivered)
    ));
    assert_eq!(
        live.release(1, false),
        ReleaseOutcome::Running,
        "a retained entry with a queued steer waking it is treated as running"
    );
    assert_eq!(live.key_for_bg(10), Some(1), "waking entry is kept");
}

/// Releasing a settled sub-agent whose report has not been delivered yet is
/// refused with `ReleaseOutcome::ReportOwed` and drops nothing.
#[test]
fn releasing_a_run_with_an_owed_report_is_refused_and_drops_nothing() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.update(1, |e| {
        e.bg_id = Some(11);
        e.running = false;
        e.done = true;
        e.delivered = false;
    });
    // Even with `report_owed: false`, an undelivered entry is refused.
    assert_eq!(live.release(1, false), ReleaseOutcome::ReportOwed);
    assert_eq!(live.key_for_bg(11), Some(1), "undelivered entry is kept");

    // With `e.delivered = true` but `report_owed: true` (from the row),
    // release is still refused.
    live.update(1, |e| e.delivered = true);
    assert_eq!(live.release(1, true), ReleaseOutcome::ReportOwed);
    assert_eq!(live.key_for_bg(11), Some(1), "owed-report entry is kept");
}

#[test]
fn peer_access_is_off_by_default_and_refuses_sibling_dm() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.update(1, |e| {
        e.bg_id = Some(1);
        e.label = "alpha".into();
    });
    live.register(entry(2));
    live.update(2, |e| {
        e.bg_id = Some(2);
        e.label = "beta".into();
    });

    assert!(!live.has_peer_access(1));
    assert!(!live.has_peer_access(2));
    assert!(!live.has_peer_access(MAIN_KEY));

    let err = live
        .relay_sibling_dm(1, 2, "hello beta".into())
        .expect_err("peer DM must be refused while peer_access is false");
    assert!(err.contains("peer access is not granted"), "got {err}");
    assert!(
        live.drain_pending(2).is_empty(),
        "refused DM must not enqueue anything on target"
    );
}

#[test]
fn granting_peer_access_relays_sibling_dm_only_to_target_and_records_main_peer_entry() {
    let live = AgentRegistry::new();
    let main_agent = AgentHandle::new(Agent::new(AgentConfig::default()).unwrap());
    let main_mailbox = Mailbox::new();
    live.register_session(
        main_agent,
        Arc::clone(&main_mailbox),
        "m".into(),
        None,
        String::new(),
        crate::AgentUsage::default(),
    );

    for (key, bg_id, label) in [(1, 10, "alpha"), (2, 20, "beta"), (3, 30, "gamma")] {
        live.register(entry(key));
        live.update(key, |e| {
            e.bg_id = Some(bg_id);
            e.label = label.into();
        });
    }

    // Cannot grant peer access to MAIN_KEY or an unknown key.
    assert!(!live.set_peer_access(MAIN_KEY, true));
    assert!(!live.set_peer_access(999, true));

    assert!(live.set_peer_access(1, true));
    assert!(live.has_peer_access(1));

    let status = live
        .relay_sibling_dm(1, 20, "check src/auth.rs".into())
        .expect("granted sibling DM succeeds");
    assert_eq!(status, SendStatus::Accepted);

    // Target sibling B receives Origin::Peer with sibling A's identity.
    let b_msgs = live.drain_pending(2);
    assert_eq!(b_msgs.len(), 1);
    match &b_msgs[0].from {
        Origin::Peer(sender, kind) => {
            assert_eq!(sender.agent, "task#10");
            assert_eq!(sender.session_name, "alpha");
            assert_eq!(*kind, crate::PeerKind::SiblingToSibling);
        }
        other => panic!("expected Origin::Peer, got {other:?}"),
    }
    assert_eq!(b_msgs[0].body.sent, "check src/auth.rs");

    // Unaddressed sibling C receives NOTHING.
    assert!(
        live.drain_pending(3).is_empty(),
        "unaddressed sibling must receive nothing"
    );

    // MAIN_KEY records AgentEvent::PeerRelayed as a transcript entry and
    // its mailbox remains completely empty (does not steer main).
    assert!(
        main_mailbox.is_empty(),
        "relaying a sibling DM must never push to MAIN_KEY's mailbox"
    );
    let (main_events, _) = live.timed_events_since(MAIN_KEY, 0).expect("main events");
    assert_eq!(main_events.len(), 1);
    match main_events[0].0.event() {
        crate::AgentEvent::PeerRelayed { from, to, text } => {
            assert_eq!(from, "task#10");
            assert_eq!(to, "task#20");
            assert_eq!(text, "check src/auth.rs");
        }
        other => panic!("expected PeerRelayed, got {other:?}"),
    }
    let mut transcript = Vec::new();
    crate::apply_event(&mut transcript, &main_events[0].0);
    assert!(matches!(
        &transcript[0].kind,
        crate::EntryKind::PeerRelayed { from, to, text }
            if from == "task#10" && to == "task#20" && text == "check src/auth.rs"
    ));
}

#[test]
fn settling_cancelling_or_releasing_a_subagent_drops_peer_access() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.update(1, |e| {
        e.bg_id = Some(1);
        e.label = "alpha".into();
    });
    live.register(entry(2));
    live.update(2, |e| {
        e.bg_id = Some(2);
        e.label = "beta".into();
    });

    assert!(live.set_peer_access(1, true));
    assert!(live.has_peer_access(1));

    // Settling via continue_or_finish drops peer_access automatically.
    assert!(matches!(live.continue_or_finish(1), TurnEnd::Retained(_)));
    assert!(
        !live.has_peer_access(1),
        "peer_access must be dropped when the task settles"
    );
    assert!(live.relay_sibling_dm(1, 2, "after settle".into()).is_err());

    // Re-granting while retained, then releasing drops the entry and access.
    assert!(live.set_peer_access(1, true));
    assert!(live.has_peer_access(1));
    live.update(1, |e| e.delivered = true);
    assert_eq!(live.release(1, false), ReleaseOutcome::Released);
    assert!(!live.has_peer_access(1));

    // RunGuard drop also clears peer_access.
    let generation = live.begin_turn(2);
    assert!(live.set_peer_access(2, true));
    assert!(live.has_peer_access(2));
    drop(RunGuard::new(live.clone(), 2, generation));
    assert!(
        !live.has_peer_access(2),
        "RunGuard drop must clear peer_access"
    );

    // Retention expiry (`stop_retaining`) clears peer_access on an idle retained entry.
    live.register(entry(3));
    live.update(3, |e| {
        e.bg_id = Some(3);
        e.label = "gamma".into();
    });
    assert!(matches!(live.continue_or_finish(3), TurnEnd::Retained(_)));
    assert!(live.set_peer_access(3, true));
    assert!(live.has_peer_access(3));
    assert!(!live.stop_retaining(3));
    assert!(
        !live.has_peer_access(3),
        "stop_retaining must clear peer_access when retention ends"
    );
}

#[tokio::test]
async fn relay_sibling_dm_wakes_retained_target_and_rejects_empty_and_self_dm() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    live.update(1, |e| {
        e.bg_id = Some(10);
        e.label = "sender".into();
    });
    live.register(entry(2));
    live.update(2, |e| {
        e.bg_id = Some(20);
        e.label = "retained".into();
    });
    assert!(live.set_peer_access(1, true));

    // Empty / whitespace-only body is rejected.
    let err = live
        .relay_sibling_dm(1, 20, "   \n\t ".into())
        .expect_err("empty body must be rejected");
    assert!(err.contains("must not be empty"), "got {err}");

    // Self-DM is rejected.
    let err = live
        .relay_sibling_dm(1, 10, "talking to myself".into())
        .expect_err("self-DM must be rejected");
    assert!(err.contains("yourself"), "got {err}");

    // Retained idle target's `linger` is woken when a sibling DM arrives.
    let TurnEnd::Retained(notify) = live.continue_or_finish(2) else {
        panic!("expected TurnEnd::Retained");
    };
    let woken = notify.notified();
    tokio::pin!(woken);
    woken.as_mut().enable();

    let status = live
        .relay_sibling_dm(1, 20, "wake up beta".into())
        .expect("DM to retained sibling succeeds");
    assert_eq!(status, SendStatus::Accepted);

    tokio::time::timeout(std::time::Duration::from_secs(1), woken)
        .await
        .expect("relay_sibling_dm must notify the retained sibling's linger");
    let inbox = live.drain_pending(2);
    assert_eq!(inbox.len(), 1);
    assert!(matches!(
        &inbox[0].from,
        Origin::Peer(id, crate::PeerKind::SiblingToSibling) if id.agent == "task#10"
    ));
    assert_eq!(inbox[0].body.sent, "wake up beta");
}

#[tokio::test]
async fn relay_subagent_to_main_delivers_verified_envelope_and_wakes_without_peer_access() {
    let live = AgentRegistry::new();
    let main_agent = AgentHandle::new(Agent::new(AgentConfig::default()).unwrap());
    let main_mailbox = Mailbox::new();
    live.register_session(
        main_agent,
        Arc::clone(&main_mailbox),
        "m".into(),
        None,
        String::new(),
        crate::AgentUsage::default(),
    );
    live.register(entry(1));
    live.update(1, |e| {
        e.bg_id = Some(10);
        e.label = "worker".into();
    });
    live.register(entry(2));
    live.update(2, |e| {
        e.bg_id = Some(20);
        e.label = "listener".into();
    });
    live.register(entry(3));
    // peer_access is not needed for subagent -> own main.
    assert!(!live.has_peer_access(1));

    let main_wake = live.main_wake();
    let woken = main_wake.notified();
    tokio::pin!(woken);
    woken.as_mut().enable();

    let status = live
        .relay_subagent_to_main(1, "progress: half done".into())
        .expect("subagent -> main relay accepts");
    assert_eq!(status, SendStatus::Accepted);
    tokio::time::timeout(std::time::Duration::from_secs(1), woken)
        .await
        .expect("relay_subagent_to_main must notify main_wake");

    let inbox: Vec<Envelope> = std::iter::from_fn(|| main_mailbox.try_recv()).collect();
    assert_eq!(inbox.len(), 1);
    match &inbox[0].from {
        Origin::Peer(source, crate::PeerKind::SubagentToMain) => {
            assert_eq!(source.agent, "task#10");
            assert_eq!(source.session_name, "worker");
            assert_eq!(source.session_id, "same-session");
        }
        other => panic!("expected subagent-to-main Origin::Peer, got {other:?}"),
    }
    assert_eq!(inbox[0].body.sent, "progress: half done");
    let (main_events, _) = live.events_since(MAIN_KEY, 0).expect("main events");
    assert!(matches!(
        main_events.as_slice(),
        [crate::AgentEvent::PeerRelayed { from, to, text }]
            if from == "task#10" && to == "main" && text == "progress: half done"
    ));

    // Empty body is refused before touching the mailbox.
    assert!(
        live.relay_subagent_to_main(1, "  \n".into()).is_err(),
        "empty body is rejected"
    );
    // A caller that is not a live background sub-agent is refused.
    assert!(
        live.relay_subagent_to_main(3, "not a background run".into())
            .is_err()
    );
}

#[test]
fn sibling_peers_excludes_main_caller_and_view_only_restored_rows() {
    let live = AgentRegistry::new();
    let main_agent = AgentHandle::new(Agent::new(AgentConfig::default()).unwrap());
    live.register_session(
        main_agent,
        Mailbox::new(),
        "m".into(),
        None,
        String::new(),
        crate::AgentUsage::default(),
    );
    live.register(entry(1));
    live.update(1, |e| {
        e.bg_id = Some(1);
        e.label = "caller".into();
    });
    live.register(entry(2));
    live.update(2, |e| {
        e.bg_id = Some(2);
        e.label = "sibling".into();
    });
    // Finished, non-retained sub-agent is excluded.
    live.register(entry(3));
    live.update(3, |e| {
        e.bg_id = Some(3);
        e.label = "ended".into();
        e.running = false;
        e.done = true;
        e.retention.linger = None;
    });
    // View-only restored row is excluded.
    live.register_restored_run(
        crate::PersistedSubagentRun {
            spawn_bg_id: 9,
            label: "restored".into(),
            transcript_dir: rel("sub"),
            transcript_stem: "000-restored".into(),
            ..Default::default()
        },
        Vec::new(),
        crate::AgentUsage::default(),
        std::path::Path::new("/data/sessions/x"),
    );

    let peers = live.sibling_peers(1);
    assert_eq!(
        peers,
        vec![SiblingPeer {
            key: 2,
            bg_id: 2,
            label: "sibling".into(),
            running: true,
        }]
    );
}

fn run_pointer(stem: &str, spawn_bg_id: u64) -> crate::PersistedSubagentRun {
    crate::PersistedSubagentRun {
        spawn_bg_id,
        label: stem.to_string(),
        profile: None,
        transcript_dir: rel("runs"),
        transcript_stem: stem.to_string(),
        model: "local://model".parse().unwrap(),
        base_url: String::new(),
        cwd: rel("work"),
        read_only: true,
        allowed_tools: None,
        sandbox: hrdr_tools::SandboxMode::Read,
        builtin_prisoner: None,
        unix_style_paths: true,
        finished_at: None,
        released: false,
        legacy_paths: crate::LegacyRunPaths::default(),
    }
}

/// A taken-back run leaves no turn count, pointer or claim of having been
/// spawned here, whether or not its entry is still there.
#[test]
fn a_discarded_run_leaves_nothing_behind() {
    let registry = AgentRegistry::new();
    let identity = (rel("runs"), "gone".to_string());
    registry.record_subagent_run(run_pointer("gone", 7));
    registry.record_subagent_run(run_pointer("kept", 7));
    registry.begin_turn(7);
    registry.turns.lock().unwrap().insert(7, 1);
    assert!(!registry.turns.lock().unwrap().is_empty());

    registry.discard_spawned_run(7, Some(&identity));

    assert!(registry.turns.lock().unwrap().is_empty());
    let stems: Vec<String> = registry
        .subagent_runs()
        .into_iter()
        .map(|r| r.transcript_stem)
        .collect();
    assert_eq!(stems, ["kept"]);
    // Adopted again, the run is not one spawned here: nothing stamps it.
    registry.set_subagent_runs(vec![run_pointer("gone", 7)]);
    registry.finish_subagent_run(7, std::time::SystemTime::now());
    assert_eq!(registry.subagent_runs()[0].finished_at, None);
}

/// A clear drops the pointers this process recorded.
#[test]
fn discarding_recorded_runs_leaves_none() {
    let registry = AgentRegistry::new();
    registry.record_subagent_run(run_pointer("old", 1));

    registry.discard_recorded_runs();

    assert!(registry.subagent_runs().is_empty());
}

/// A list adopted since a run was recorded stays whole: a clear still waiting
/// for the agent takes only what was recorded after it.
#[test]
fn discarding_recorded_runs_keeps_an_adopted_list() {
    let registry = AgentRegistry::new();
    registry.record_subagent_run(run_pointer("adopted", 1));
    registry.set_subagent_runs(vec![run_pointer("adopted", 1)]);
    registry.record_subagent_run(run_pointer("late", 2));

    registry.discard_recorded_runs();

    let stems: Vec<String> = registry
        .subagent_runs()
        .into_iter()
        .map(|r| r.transcript_stem)
        .collect();
    assert_eq!(stems, ["adopted"]);
}

/// `agent_ref` names the main entry as `Main` and each sub-agent by its
/// durable transcript stem; an unregistered key has no name.
#[test]
fn agent_ref_maps_main_and_subagent_entries() {
    let live = AgentRegistry::new();
    assert_eq!(live.agent_ref(MAIN_KEY), None);

    live.register(entry(MAIN_KEY));
    live.register(entry(1));
    live.update(1, |e| {
        e.transcript_stem = Some(crate::SubagentId::new("000-explore"));
    });

    assert_eq!(live.agent_ref(MAIN_KEY), Some(crate::AgentRef::Main));
    assert_eq!(
        live.agent_ref(1),
        Some(crate::AgentRef::Sub(crate::SubagentId::new("000-explore")))
    );
    assert_eq!(live.agent_ref(99), None);
    assert_eq!(
        live.with(|v| v.iter().find(|e| e.key == 1).and_then(|e| e.agent_ref())),
        Some(crate::AgentRef::Sub(crate::SubagentId::new("000-explore")))
    );
}

/// A non-main row that never got a transcript stem has no durable identity:
/// `agent_ref` reports `None` rather than panicking.
#[test]
fn a_non_main_entry_without_a_stem_has_no_agent_ref() {
    let live = AgentRegistry::new();
    live.register(entry(1));
    assert_eq!(live.agent_ref(1), None);
    assert_eq!(
        live.with(|v| v.iter().find(|e| e.key == 1).and_then(|e| e.agent_ref())),
        None
    );
}

/// A queued command names its agent by durable identity, so the key a frontend
/// runs it against comes from the reverse lookup: `Main` for the session's own
/// agent, the run's registry key for a sub-agent, and nothing once the run is
/// released.
#[test]
fn key_for_agent_ref_maps_back_to_the_live_entrys_key() {
    let live = AgentRegistry::new();
    assert_eq!(live.key_for_agent_ref(&crate::AgentRef::Main), None);

    live.register(entry(MAIN_KEY));
    live.register(entry(9));
    live.update(9, |e| {
        e.transcript_stem = Some(crate::SubagentId::new("009-explore"));
    });
    assert_eq!(
        live.key_for_agent_ref(&crate::AgentRef::Main),
        Some(MAIN_KEY)
    );
    let sub = crate::AgentRef::Sub(crate::SubagentId::new("009-explore"));
    assert_eq!(live.key_for_agent_ref(&sub), Some(9));
    assert_eq!(
        live.key_for_agent_ref(&crate::AgentRef::Sub(crate::SubagentId::new("010-gone"))),
        None,
        "a released run answers nothing"
    );
}

/// Restoring a saved run gives it a fresh registry key while keeping its
/// persisted transcript stem as the durable `SubagentId`.
#[test]
fn restore_keeps_the_persisted_stem_as_subagent_id_under_a_new_key() {
    let live = AgentRegistry::new();
    let record = crate::PersistedSubagentRun {
        spawn_bg_id: 9,
        label: "explorer".into(),
        transcript_dir: rel("runs"),
        transcript_stem: "007-explore".into(),
        ..Default::default()
    };
    let key = live
        .register_restored_run(
            record,
            Vec::new(),
            crate::AgentUsage::default(),
            std::path::Path::new("/data/sessions/x"),
        )
        .expect("a new restored row registers");
    assert_ne!(key, 9, "the restore mints a new key, not the old task id");
    assert_eq!(
        live.agent_ref(key),
        Some(crate::AgentRef::Sub(crate::SubagentId::new("007-explore")))
    );
    let stored = live
        .with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .and_then(|e| e.transcript_stem.clone())
        })
        .expect("the restored row keeps its stem");
    assert_eq!(stored.as_str(), "007-explore");
}

#[test]
fn a_registry_whose_logs_nobody_reads_keeps_no_event() {
    let live = AgentRegistry::default();
    live.register(entry(1));
    live.discard_event_logs();
    for delta in ["one", "two"] {
        live.record(1, crate::AgentEvent::Text(delta.to_string()));
    }
    let (held, next) = live.events_since(1, 0).expect("registered");
    assert!(held.is_empty(), "{held:?}");
    assert_eq!(next, 2, "the cursor still counts what was recorded");
}
