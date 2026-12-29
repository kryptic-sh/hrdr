use std::io::Write;
use std::time::Duration;

use hrdr_agent::{Agent, AgentConfig, AgentEvent, TurnEndReason};

use crate::{
    chrome_line, colour_stderr, emit_run_json_error, headless_messaging,
    run_exit::{HeadlessFailure, RunExitClass, classify_run_error},
};

/// Emit the `--json` `done` event carrying why the turn ended.
fn emit_done_json(reason: TurnEndReason) {
    println!(
        "{}",
        serde_json::json!({"type": "done", "reason": reason.as_str()})
    );
    let _ = std::io::stdout().flush();
}

/// Account for one `agent.run` in `run_headless`: remember a step-limited end
/// and emit the `done` event the turn's `TurnDone` deferred.
fn note_headless_turn_end(
    agent: &Agent,
    json: bool,
    saw_turn_done: &std::cell::Cell<bool>,
    hit_max_steps: &mut bool,
) {
    if agent.last_turn_end() == TurnEndReason::MaxSteps {
        *hit_max_steps = true;
    }
    if json && saw_turn_done.get() {
        emit_done_json(agent.last_turn_end());
        saw_turn_done.set(false);
    }
}

/// Strip control characters that could act on the user's terminal — an OSC
/// sequence (`ESC ] 52 ; …` writes the clipboard), title spoofing, cursor
/// motion — from text headed for a headless stdout/stderr sink, keeping the
/// layout whitespace (`\t`, `\n`). The TUI path never needs this (ratatui
/// drops control-char graphemes), but `hrdr run` / `hrdr -p` print raw
/// strings: a file the model reproduces verbatim, or a hostile provider's
/// reply, would otherwise reach the terminal unfiltered. Borrowed when the
/// text is already clean, so the hot path allocates nothing.
fn sanitize_terminal_text(text: &str) -> std::borrow::Cow<'_, str> {
    let keep = |c: char| c == '\t' || c == '\n' || !c.is_control();
    if text.chars().all(keep) {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(text.chars().filter(|&c| keep(c)).collect())
}

/// A chrome fragment with no newline — streamed tool output, which arrives in
/// chunks that must not each become a line.
fn chrome_fragment(colour: crossterm::style::Color, text: &str) {
    use crossterm::style::{Print, ResetColor, SetForegroundColor};
    let mut err = std::io::stderr();
    if colour_stderr() {
        let _ = crossterm::execute!(err, SetForegroundColor(colour), Print(text), ResetColor);
    } else {
        let _ = write!(err, "{text}");
    }
    let _ = err.flush();
}

/// Never returns once a signal is ending the process: the commands it killed
/// make the run fail, and the run has no ending of its own to report.
async fn leave_the_end_to_the_signal() {
    if hrdr_tools::process_groups_ended() {
        std::future::pending::<()>().await;
    }
}

/// Headless single-turn run. Default: reply text on stdout, tool/usage chrome
/// (including periodic `[waiting …]` heartbeats while waiting on background
/// work) on stderr. `--json`: newline-delimited JSON events on stdout
/// (scripting), with heartbeats as `notice` events. `--quiet`: text only, with
/// heartbeats suppressed (without `--json`, which takes precedence). Returns
/// the exit class on success (`MaxSteps` if any turn hit the limit, even if a
/// later delivery turn completed); a failure has already emitted its `--json`
/// `error` event.
pub(crate) async fn run_headless(
    config: AgentConfig,
    prompt: String,
    json: bool,
    quiet: bool,
) -> std::result::Result<RunExitClass, HeadlessFailure> {
    // A jailed agent may not use an ACP provider: the ACP server runs its own
    // agent binary and tools outside hrdr's jail. Refuse before any spawn and
    // before the turn, with the config class, so `--json` scripts see the same
    // reason the agent-level gate produces.
    if config.is_jailed()
        && let Some(spec) = config.resolve_acp_provider(config.model.provider().as_str())
    {
        let error = anyhow::Error::new(hrdr_agent::acp::jail_refusal(&spec.name));
        return Err(headless_failure(json, RunExitClass::Config, error));
    }
    // Before anything is spawned: a run ended from outside takes what it
    // started with it.
    if let Err(error) = hrdr_tools::end_groups_on_shutdown(
        &[
            hrdr_tools::Shutdown::Interrupt,
            hrdr_tools::Shutdown::Terminate,
            hrdr_tools::Shutdown::Hangup,
        ],
        || {},
    ) {
        let error = anyhow::Error::new(error).context("installing the signal handlers");
        return Err(headless_failure(json, RunExitClass::Provider, error));
    }
    // The endpoint's advertised context window (drives the auto-compaction
    // threshold) is probed here, before the turn — but ONLY when the catalog
    // couldn't answer, and `context_window_for` is a network-free cache read.
    // A catalogued model (the usual `hrdr run`) thus never touches the network
    // at startup, exactly like the TUI; the one case that probes is an
    // uncatalogued model on a local server (llama.cpp/vLLM), whose endpoint is
    // on the same machine and answers in milliseconds.
    let mut config = config;
    if config.context_window.is_none()
        && config
            .resolve_acp_provider(config.model.provider().as_str())
            .is_none()
        && config.base_url != hrdr_agent::CHATGPT_CODEX_BASE_URL
        && hrdr_agent::context_window_for(
            Some(config.model.provider().as_str()),
            &config.base_url,
            config.model.model(),
        )
        .is_none()
    {
        let probe = hrdr_llm::Client::new(
            config.base_url.clone(),
            config.api_key.clone(),
            config.model.model().to_string(),
        );
        // Same 3s budget as the startup probe that used to sit in `main` — a
        // firewall-DROPped endpoint must not hold the run open, and a timeout is
        // simply "we cannot know".
        config.context_window =
            tokio::time::timeout(Duration::from_secs(3), probe.context_window())
                .await
                .ok()
                .flatten();
    }
    let session_messaging = config.session_messaging;
    let headless_model = config.model.model().to_string();
    let headless_provider = Some(config.model.provider().to_string());
    let headless_base_url = config.base_url.clone();
    let session_id = headless_messaging::session_id();
    // Point sub-agent transcripts at this run's session directory (matching the
    // TUI layout) regardless of whether IPC session messaging is enabled.
    let subagent_dir =
        hrdr_agent::child_transcript_dir(&config.cwd.display().to_string(), &session_id);
    config.child_transcript_dir = Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
        subagent_dir,
    ))));
    // The idle-wait timer's config read once here: a live config reload is the
    // interactive TUI's, not this run's.
    let idle_nudge_timeout_secs = config.idle_nudge_timeout_secs;
    let mut idle_nudge = hrdr_agent::IdleNudgeTracker::default();
    let mut agent = match Agent::new(config) {
        Ok(mut agent) => {
            agent.set_after_turn_end(hrdr_tools::AfterTurnEnd::WaitedFor);
            agent
        }
        Err(error) => return Err(headless_failure(json, RunExitClass::Config, error)),
    };
    // Prepare the outgoing prompt: expand `@file` mentions and route any
    // `@agent` mention to the matching sub-agent (parity with the TUI), and
    // expand `todo#N` / `task#N` references against this agent's own list.
    let todos = agent.todos_owned();
    let policy = agent.sandbox_policy();
    let outgoing = hrdr_app::prepare_outgoing_tracked(
        &policy,
        &prompt,
        agent.agent_names(),
        &agent.cwd(),
        agent.project_instructions(),
        &todos,
        agent.unix_style_paths(),
    );
    // Connect any configured MCP servers before the turn (their tools join the
    // set); surface the per-server status (and the jail notices with it) as
    // `notice` events under `--json`, or on stderr otherwise unless quiet.
    let connected = agent.connect_mcp().await;
    leave_the_end_to_the_signal().await;
    for notice in connected {
        emit_startup_notice(&notice, json, quiet);
    }
    // A headless run is a one-turn session: session hooks bracket the turn.
    let started = agent
        .run_session_hooks(hrdr_tools::HookEvent::SessionStart)
        .await;
    leave_the_end_to_the_signal().await;
    for note in started {
        emit_startup_notice(&note, json, quiet);
    }
    // Headless runs have no interactive steering: enqueue the prompt as the
    // turn's opener (the same queue an interactive steer would use) and run.
    let mailbox = hrdr_agent::Mailbox::new();
    // Sent and displayed forms are the same here (nothing echoes a headless
    // prompt back), so the expanded text is both — plus any `@image.png` /
    // `@doc.pdf` attachments, which ride on the message rather than in it.
    let display = outgoing.text().to_string();
    let notices = outgoing.notices().to_vec();
    // The mailbox is bounded, unlike the queue this replaced: a prompt whose own
    // text (attachments are not counted) overflows it cannot be handed to the
    // turn at all, and saying so is better than running a turn that never sees
    // the question.
    if mailbox.send(hrdr_agent::Envelope::user(outgoing.into_steer(display)))
        != hrdr_agent::messaging::SendStatus::Accepted
    {
        let error = anyhow::anyhow!(
            "the prompt is too large for the agent's message queue ({} bytes of queued text)",
            hrdr_agent::seam::MAX_INBOX_BYTES
        );
        return Err(headless_failure(json, RunExitClass::Config, error));
    }
    for notice in &notices {
        emit_startup_notice(notice, json, quiet);
    }
    let messaging = headless_messaging::HeadlessMessaging::start(
        session_messaging,
        session_id,
        &agent.cwd(),
        &prompt,
        &mailbox,
        quiet,
    )
    .await;
    let registry = agent.registry();
    let sandbox_mode = agent.sandbox_policy().mode;
    registry.register_headless_main(
        mailbox.clone(),
        headless_model,
        headless_provider,
        headless_base_url,
        sandbox_mode,
        agent.stamp_source(),
    );
    if let Some(messaging) = &messaging {
        // Headless runs wire local IPC session messaging only; `[[peers]]`
        // remote discovery/outbox is set up by the interactive frontend.
        registry.set_cross_session_messaging(Some(hrdr_agent::CrossSessionPeerContext {
            messaging: messaging.view(),
            peer_discovery: None,
            remote: None,
        }));
    }
    let main_wake = registry.main_wake();
    let background_tasks = agent.background_tasks();
    let main_notices = std::sync::Arc::new(std::sync::Mutex::new(
        headless_messaging::MainNoticeSink::new(registry.clone()),
    ));
    let event_notices = std::sync::Arc::clone(&main_notices);
    let recorder = registry.clone();
    // The first queued input is this run's prompt; later queued input is a
    // steer. `TurnDone` is emitted after `agent.run` returns so it can carry
    // the turn's end reason.
    let mut first_input = true;
    let saw_turn_done = std::cell::Cell::new(false);
    let mut on_event = |ev: hrdr_agent::StampedEvent| {
        // Nothing is reported once a signal is ending the run: what the killed
        // commands would answer is not part of it.
        if hrdr_tools::process_groups_ended() {
            return;
        }
        if matches!(ev.event(), AgentEvent::PeerDelivered { .. }) {
            // An accepted message's `PeerRelayed` notice is recorded before the
            // turn delivers it, so emit it before the `PeerDelivered` event
            // reaches the output (and before the turn ends).
            drain_headless_notices(&event_notices, json, quiet);
            recorder.record(hrdr_agent::MAIN_KEY, &ev);
        }
        if json {
            if matches!(ev.event(), AgentEvent::TurnDone) {
                saw_turn_done.set(true);
                return;
            }
            if let Some(line) = event_json(&ev, first_input) {
                println!("{line}");
                let _ = std::io::stdout().flush();
            }
            if matches!(ev.event(), AgentEvent::Steered(_)) {
                first_input = false;
            }
            return;
        }
        match ev.into_event() {
            AgentEvent::Text(t) => {
                print!("{}", sanitize_terminal_text(&t));
                let _ = std::io::stdout().flush();
            }
            AgentEvent::Reasoning(_) => {}
            AgentEvent::ToolStart { name, args, .. } if !quiet => {
                chrome_line(
                    crossterm::style::Color::DarkYellow,
                    &format!("⚙ {name}"),
                    &format!(" {}", hrdr_tools::truncate_inline(&args, 120)),
                );
            }
            AgentEvent::ToolOutput { chunk, .. } if !quiet => {
                chrome_fragment(
                    crossterm::style::Color::DarkGrey,
                    &sanitize_terminal_text(&chunk),
                );
                let _ = std::io::stderr().flush();
            }
            AgentEvent::Notice(text) if !quiet => {
                chrome_line(crossterm::style::Color::DarkGrey, &format!("[{text}]"), "")
            }
            AgentEvent::PeerRelayed { from, to, text } if !quiet => chrome_line(
                crossterm::style::Color::DarkGrey,
                &sanitize_terminal_text(&format!("[peer DM {from} → {to}] {text}")),
                "",
            ),
            AgentEvent::ToolEnd { name, ok, .. } if !quiet => {
                let (mark, colour) = if ok {
                    ("✓", crossterm::style::Color::DarkGreen)
                } else {
                    ("✗", crossterm::style::Color::DarkRed)
                };
                chrome_line(colour, mark, &format!(" {name}"));
            }
            AgentEvent::Usage {
                prompt_tokens,
                completion_tokens,
                cached_prompt_tokens,
                reasoning_tokens,
                session_cost_usd,
                cost_partial,
                ..
            } if !quiet => {
                let cached = cached_prompt_tokens
                    .map(|c| format!(" ({c} cached)"))
                    .unwrap_or_default();
                let reasoning = reasoning_tokens
                    .map(|r| format!(" · reasoning {r}"))
                    .unwrap_or_default();
                let cost = session_cost_usd
                    .map(|c| {
                        format!(
                            " · est. {}",
                            hrdr_app::fmt_cost_maybe_partial(c, cost_partial)
                        )
                    })
                    .unwrap_or_default();
                chrome_line(
                    crossterm::style::Color::DarkGrey,
                    &format!(
                        "[usage] ctx {prompt_tokens}{cached} · out {completion_tokens}{reasoning}{cost}"
                    ),
                    "",
                );
            }
            AgentEvent::TurnDone => println!(),
            _ => {}
        }
    };
    // The prompt's turn, then any queued accepted peer or sub-agent message
    // and owed background reports: the command ends once that bounded work
    // drains. Cross-session admission closes after the prompt's turn;
    // same-session sub-agent ingress keeps the main mailbox (and `main_wake`)
    // live while background work runs.
    let mut hit_max_steps = false;
    let mut result = agent.run(mailbox.clone(), &mut on_event).await;
    leave_the_end_to_the_signal().await;
    note_headless_turn_end(&agent, json, &saw_turn_done, &mut hit_max_steps);
    idle_nudge.reset();
    let mut messaging_closed = false;
    loop {
        drain_headless_notices(&main_notices, json, quiet);
        if result.is_err() {
            break;
        }
        if !messaging_closed {
            if let Some(messaging) = &messaging {
                let _ = messaging.next_turn(&mailbox).await;
                leave_the_end_to_the_signal().await;
            }
            messaging_closed = true;
        }
        if !headless_messaging::main_has_deliverable_work(&mailbox, &background_tasks) {
            let snapshot = || agent.idle_nudge_snapshot();
            let notice = headless_messaging::wait_for_main_work(
                &mailbox,
                &registry,
                &background_tasks,
                &main_wake,
                snapshot,
                &mut idle_nudge,
                idle_nudge_timeout_secs,
                Duration::from_secs(headless_messaging::HEADLESS_WAIT_HEARTBEAT_SECS),
                |line| {
                    // A run that a signal is ending says no more.
                    if !hrdr_tools::process_groups_ended() {
                        emit_headless_heartbeat(line, json, quiet);
                    }
                },
            );
            let notice = notice.await;
            // A command the signal killed reports too, which ends the wait.
            leave_the_end_to_the_signal().await;
            if let Some(notice) = notice {
                emit_startup_notice(&notice, json, quiet);
            }
            drain_headless_notices(&main_notices, json, quiet);
        }
        if !headless_messaging::main_has_deliverable_work(&mailbox, &background_tasks) {
            break;
        }
        result = agent.run(mailbox.clone(), &mut on_event).await;
        leave_the_end_to_the_signal().await;
        note_headless_turn_end(&agent, json, &saw_turn_done, &mut hit_max_steps);
        idle_nudge.reset();
    }
    // Also a signal that landed while the run waited for background work.
    leave_the_end_to_the_signal().await;
    drain_headless_notices(&main_notices, json, quiet);
    if let Some(messaging) = messaging {
        let undelivered = messaging.finish().await;
        leave_the_end_to_the_signal().await;
        if undelivered > 0 && !quiet {
            chrome_line(
                crossterm::style::Color::DarkGrey,
                &format!("[{undelivered} peer message(s) were not delivered]"),
                "",
            );
        }
    }
    let ended = agent
        .run_session_hooks(hrdr_tools::HookEvent::SessionEnd)
        .await;
    leave_the_end_to_the_signal().await;
    for note in ended {
        if !quiet {
            chrome_line(crossterm::style::Color::DarkGrey, &format!("[{note}]"), "");
        }
    }
    if let Err(error) = result {
        let class = classify_run_error(&error);
        return Err(headless_failure(json, class, error));
    }
    Ok(if hit_max_steps {
        RunExitClass::MaxSteps
    } else {
        RunExitClass::Completed
    })
}

/// Surface one startup notice (the MCP/hooks notes `connect_mcp` returns and
/// `session_start` hook failure notes): a `notice` event on stdout under
/// `--json`, otherwise stderr chrome unless quiet.
fn emit_startup_notice(notice: &str, json: bool, quiet: bool) {
    if json {
        println!("{}", serde_json::json!({"type": "notice", "text": notice}));
        let _ = std::io::stdout().flush();
    } else if !quiet {
        chrome_line(
            crossterm::style::Color::DarkGrey,
            &format!("[{notice}]"),
            "",
        );
    }
}

#[derive(Debug, PartialEq, Eq)]
enum HeartbeatSink {
    Json,
    Chrome,
    Silent,
}

fn heartbeat_sink(json: bool, quiet: bool) -> HeartbeatSink {
    if json {
        HeartbeatSink::Json
    } else if quiet {
        HeartbeatSink::Silent
    } else {
        HeartbeatSink::Chrome
    }
}

/// Emit one periodic background-work wait heartbeat. Default mode writes stderr
/// chrome rather than stdout so reply text on stdout stays clean; `--json`
/// emits a `notice` event (taking precedence over `--quiet`) and `--quiet`
/// suppresses the beat entirely otherwise.
fn emit_headless_heartbeat(line: &str, json: bool, quiet: bool) {
    match heartbeat_sink(json, quiet) {
        HeartbeatSink::Json => {
            println!("{}", serde_json::json!({"type": "notice", "text": line}));
            let _ = std::io::stdout().flush();
        }
        HeartbeatSink::Chrome => {
            chrome_line(
                crossterm::style::Color::DarkGrey,
                &format!("[{}]", sanitize_terminal_text(line)),
                "",
            );
        }
        HeartbeatSink::Silent => {}
    }
}

/// Report a headless failure: emit the `--json` `error` event when requested
/// and carry the class for the exit status.
fn headless_failure(json: bool, class: RunExitClass, error: anyhow::Error) -> HeadlessFailure {
    if json {
        emit_run_json_error(class, &format!("{error:#}"));
    }
    HeadlessFailure { class, error }
}

fn drain_headless_notices(
    sink: &std::sync::Mutex<headless_messaging::MainNoticeSink>,
    json: bool,
    quiet: bool,
) {
    let notices = sink
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .drain_notices();
    emit_headless_main_notices(notices, json, quiet);
}

/// Print accepted-message notices for a headless run. `PeerRelayed` is
/// recorded outside the turn's event stream on `MAIN_KEY` (so the turn never
/// printed it); `PeerDelivered` already travelled through the turn's `on_event`
/// sink (and was recorded there), so it is not printed twice.
fn emit_headless_main_notices(notices: Vec<hrdr_agent::StampedEvent>, json: bool, quiet: bool) {
    for event in notices {
        if !matches!(event.event(), AgentEvent::PeerRelayed { .. }) {
            continue;
        }
        if json {
            if let Some(line) = event_json(&event, false) {
                println!("{line}");
                let _ = std::io::stdout().flush();
            }
        } else if !quiet && let AgentEvent::PeerRelayed { from, to, text } = event.event() {
            chrome_line(
                crossterm::style::Color::DarkGrey,
                &sanitize_terminal_text(&format!("[peer DM {from} → {to}] {text}")),
                "",
            );
        }
    }
}

#[test]
fn peer_event_json_preserves_sender_and_distinguishes_human_input() {
    let source = hrdr_agent::StampSource::new();
    let sender = hrdr_agent::PeerIdentity {
        session_id: "peer-1".into(),
        session_name: "review\n\u{1b}".into(),
        cwd: "repo".into(),
        agent: "reviewer".into(),
        machine: None,
        fingerprint: None,
        harness: None,
    };
    let delivered = source.stamp(AgentEvent::PeerDelivered {
        sender: sender.clone(),
        text: "framed peer text".into(),
    });
    let stamp = delivered.stamp().expect("a peer message is stamped");
    assert_eq!(stamp.seq, 1);
    let encoded = event_json(&delivered, false).expect("a peer message is on the stream");
    assert!(!encoded.contains(['\n', '\u{1b}']));
    let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "type": "peer",
            "sender": sender,
            "text": "framed peer text",
            "seq": stamp.seq,
            "at_ms": stamp.at_ms
        })
    );
    let prompt_ev = source.stamp(AgentEvent::Steered("human".into()));
    let prompt_stamp = prompt_ev.stamp().expect("stamped");
    assert_eq!(prompt_stamp.seq, 2);
    let prompt: serde_json::Value =
        serde_json::from_str(&event_json(&prompt_ev, true).unwrap()).unwrap();
    assert_eq!(
        prompt,
        serde_json::json!({
            "type": "prompt",
            "text": "human",
            "seq": prompt_stamp.seq,
            "at_ms": prompt_stamp.at_ms
        })
    );
    let steer_ev = source.stamp(AgentEvent::Steered("human".into()));
    let steer_stamp = steer_ev.stamp().expect("stamped");
    assert_eq!(steer_stamp.seq, 3);
    let steer: serde_json::Value =
        serde_json::from_str(&event_json(&steer_ev, false).unwrap()).unwrap();
    assert_eq!(
        steer,
        serde_json::json!({
            "type": "steer",
            "text": "human",
            "seq": steer_stamp.seq,
            "at_ms": steer_stamp.at_ms
        })
    );
}

#[test]
fn peer_relayed_event_json_preserves_from_to_and_text() {
    let source = hrdr_agent::StampSource::new();
    let relayed = source.stamp(AgentEvent::PeerRelayed {
        from: "task#1".into(),
        to: "task#2".into(),
        text: "found it".into(),
    });
    let stamp = relayed.stamp().expect("a relayed peer message is stamped");
    let encoded = event_json(&relayed, false).expect("a relayed peer message is on the stream");
    let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "type": "peer_relayed",
            "from": "task#1",
            "to": "task#2",
            "text": "found it",
            "seq": stamp.seq,
            "at_ms": stamp.at_ms
        })
    );
}

#[test]
fn bookkeeping_events_encode_without_stamps() {
    let source = hrdr_agent::StampSource::new();
    let usage = source.stamp(AgentEvent::Usage {
        prompt_tokens: 1,
        completion_tokens: 2,
        decode_ms: 3,
        cached_prompt_tokens: None,
        cache_creation_tokens: None,
        reasoning_tokens: None,
        cost_usd: None,
        session_cost_usd: None,
        cost_partial: false,
        rate_limits: None,
        quota: None,
    });
    assert!(usage.stamp().is_none());
    for (ev, want_type) in [
        (usage, "usage"),
        (source.stamp(AgentEvent::TodoUpdated(Vec::new())), "todo"),
        (
            source.stamp(AgentEvent::History(std::sync::Arc::new(Vec::new()))),
            "history",
        ),
    ] {
        let value: serde_json::Value =
            serde_json::from_str(&event_json(&ev, false).expect("bookkeeping encodes")).unwrap();
        assert_eq!(value["type"], want_type);
        assert!(value.get("seq").is_none(), "{want_type}: {value}");
        assert!(value.get("at_ms").is_none(), "{want_type}: {value}");
    }
}

#[test]
fn stamped_notice_encodes_with_its_stamp() {
    let source = hrdr_agent::StampSource::new();
    let notice = source.stamp(AgentEvent::Notice("hello".into()));
    let stamp = notice.stamp().expect("a notice is stamped");
    assert_eq!(stamp.seq, 1);
    let value: serde_json::Value =
        serde_json::from_str(&event_json(&notice, false).expect("a notice encodes")).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "type": "notice",
            "text": "hello",
            "seq": stamp.seq,
            "at_ms": stamp.at_ms
        })
    );
}

#[test]
fn unstamped_canonical_events_encode_without_a_stamp() {
    for (ev, want_type) in [
        (
            hrdr_agent::StampedEvent::from(AgentEvent::Notice("hello".into())),
            "notice",
        ),
        (
            hrdr_agent::StampedEvent::from(AgentEvent::Text("hello".into())),
            "text",
        ),
    ] {
        assert!(
            ev.stamp().is_none(),
            "an event built through From starts unstamped"
        );
        let value: serde_json::Value =
            serde_json::from_str(&event_json(&ev, false).expect("canonical encodes")).unwrap();
        assert_eq!(value["type"], want_type);
        assert!(
            value.get("seq").is_none() && value.get("at_ms").is_none(),
            "{want_type} encodes neither seq nor at_ms: {value}"
        );
    }
}

/// One [`hrdr_agent::StampedEvent`] as a single-line JSON object (`hrdr run --json`), or
/// `None` for an event the stream does not carry. `first_input` labels a
/// [`AgentEvent::Steered`] as `prompt` for the run's opening input and `steer`
/// for later queued input. Canonical events carry the producer's `seq` and
/// `at_ms` when stamped; bookkeeping events carry neither.
/// [`AgentEvent::TurnDone`] is emitted by [`emit_done_json`] so it can carry
/// the turn's end reason.
fn event_json(ev: &hrdr_agent::StampedEvent, first_input: bool) -> Option<String> {
    use serde_json::json;
    let mut v = match ev.event() {
        AgentEvent::Text(t) => json!({"type": "text", "text": t}),
        AgentEvent::Reasoning(t) => json!({"type": "reasoning", "text": t}),
        AgentEvent::ToolStart { id, name, args } => {
            json!({"type": "tool_start", "id": id, "name": name, "args": args})
        }
        AgentEvent::ToolOutput { id, chunk } => {
            json!({"type": "tool_output", "id": id, "chunk": chunk})
        }
        AgentEvent::ToolEnd {
            id,
            name,
            result,
            ok,
        } => {
            json!({"type": "tool_end", "id": id, "name": name, "ok": ok, "result": result})
        }
        AgentEvent::History(msgs) => json!({"type": "history", "messages": msgs.len()}),
        AgentEvent::Notice(text) => json!({"type": "notice", "text": text}),
        AgentEvent::Steered(text) => {
            let kind = if first_input { "prompt" } else { "steer" };
            json!({"type": kind, "text": text})
        }
        AgentEvent::PeerDelivered { sender, text } => {
            json!({"type": "peer", "sender": sender, "text": text})
        }
        AgentEvent::PeerRelayed { from, to, text } => {
            json!({"type": "peer_relayed", "from": from, "to": to, "text": text})
        }
        AgentEvent::TodoUpdated(todos) => json!({"type": "todo", "todos": todos}),
        AgentEvent::Usage {
            prompt_tokens,
            completion_tokens,
            decode_ms,
            cached_prompt_tokens,
            cache_creation_tokens,
            reasoning_tokens,
            cost_usd,
            session_cost_usd,
            cost_partial,
            // The provider's quota report is the status line's business, not
            // this event stream's.
            ..
        } => {
            json!({
                "type": "usage",
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
                "decode_ms": decode_ms,
                "cached_prompt_tokens": cached_prompt_tokens,
                "cache_creation_tokens": cache_creation_tokens,
                "reasoning_tokens": reasoning_tokens,
                "cost_usd": cost_usd,
                "session_cost_usd": session_cost_usd,
                "cost_partial": cost_partial,
            })
        }
        AgentEvent::TurnDone => return None,
        // The provider's quota report is the status line's business, as on
        // `Usage` above.
        AgentEvent::Quota(_) => return None,
    };
    if ev.is_canonical()
        && let Some(stamp) = ev.stamp()
    {
        v["seq"] = json!(stamp.seq);
        v["at_ms"] = json!(stamp.at_ms);
    }
    Some(v.to_string())
}

#[cfg(test)]
mod sanitize_tests {
    use super::sanitize_terminal_text;
    use std::borrow::Cow;

    /// An OSC 52 clipboard-write sequence's ESC and BEL are control chars and
    /// drop; without the ESC prefix the payload `]52;c;ZGVtbw==` is inert
    /// printed text, so no clipboard write reaches the terminal. The
    /// surrounding text survives.
    #[test]
    fn osc_52_clipboard_write_is_stripped() {
        assert_eq!(
            sanitize_terminal_text("hi \x1b]52;c;ZGVtbw==\x07 there"),
            "hi ]52;c;ZGVtbw== there"
        );
    }

    /// Layout whitespace survives the filter.
    #[test]
    fn tab_and_newline_survive() {
        assert_eq!(sanitize_terminal_text("a\tb\nc"), "a\tb\nc");
    }

    /// Clean text is returned borrowed — the hot path allocates nothing.
    #[test]
    fn clean_text_is_borrowed() {
        assert!(matches!(
            sanitize_terminal_text("plain text"),
            Cow::Borrowed(_)
        ));
    }

    /// A standalone BEL and DEL are both dropped.
    #[test]
    fn bel_and_del_are_dropped() {
        assert_eq!(sanitize_terminal_text("a\x07b\x7fc"), "abc");
    }
}

#[cfg(test)]
mod tests {
    use super::{HeartbeatSink, heartbeat_sink};

    #[test]
    fn heartbeat_sink_routes_json_chrome_and_quiet() {
        assert_eq!(heartbeat_sink(true, true), HeartbeatSink::Json);
        assert_eq!(heartbeat_sink(true, false), HeartbeatSink::Json);
        assert_eq!(heartbeat_sink(false, true), HeartbeatSink::Silent);
        assert_eq!(heartbeat_sink(false, false), HeartbeatSink::Chrome);
    }
}
