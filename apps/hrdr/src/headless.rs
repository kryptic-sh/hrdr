use std::io::Write;
use std::sync::Arc;
use std::time::{
    Duration,
    Instant,
};

use hrdr_agent::session_host::TurnOutcome as SessionTurnOutcome;
use hrdr_agent::{
    AgentConfig,
    AgentEvent,
    AgentRef,
    CommandAck,
    EventBody,
    EventCursor,
    FailureKind,
    Persistence,
    SessionCommand,
    SessionError,
    SessionEventBody,
    SessionService,
    SessionServiceConfig,
    SessionSpec,
    SessionStatus,
    TrustMode,
    TurnEndReason,
};

use crate::{
    chrome_line,
    colour_stderr,
    emit_run_json_error,
    headless_messaging,
    run_exit::{
        HeadlessFailure,
        RunExitClass,
    },
};

/// Emit the `--json` `done` event carrying why the turn ended.
fn emit_done_json(reason: TurnEndReason) {
    println!(
        "{}",
        serde_json::json!({"type": "done", "reason": reason.as_str()})
    );
    let _ = std::io::stdout().flush();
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

/// One notice's chrome text: `[text]` with control characters dropped
/// ([`sanitize_terminal_text`]), so a notice carrying a background command's
/// model-written label cannot drive the terminal.
fn notice_chrome_text(text: &str) -> String {
    format!("[{}]", sanitize_terminal_text(text))
}

/// A chrome fragment with no newline — streamed tool output, which arrives in
/// chunks that must not each become a line.
fn chrome_fragment(colour: crossterm::style::Color, text: &str) {
    use crossterm::style::{
        Print,
        ResetColor,
        SetForegroundColor,
    };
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
    let session_messaging = config.session_messaging;
    let session_id = headless_messaging::session_id();
    let cwd = config.cwd.clone();
    let mut config = config;
    // Point sub-agent transcripts at this run's session directory (matching the
    // TUI layout) regardless of whether IPC session messaging is enabled.
    let sessions = hrdr_agent::SessionStore::at_default();
    let subagent_dir = sessions.child_transcript_dir(&cwd.display().to_string(), &session_id);
    config.child_transcript_dir = Some(Arc::new(std::sync::Mutex::new(Some(subagent_dir))));
    let trust = if config.project_trusted {
        TrustMode::Trusted
    } else {
        TrustMode::Untrusted
    };
    let service = SessionService::with_store(
        SessionServiceConfig {
            config,
            trust,
            ask_policy: hrdr_agent::AskPolicy::FailClosed,
        },
        sessions,
    );
    let handle = match service
        .start(SessionSpec {
            cwd: cwd.clone(),
            model: None,
            name: None,
            profile: None,
            persistence: Persistence::Ephemeral,
            narrowing: hrdr_tools::Narrowing::default(),
            wait_for_subagents: false,
        })
        .await
    {
        Ok(handle) => handle,
        Err(error) => {
            let class = match error {
                SessionError::Provider(_) => RunExitClass::Provider,
                _ => RunExitClass::Config,
            };
            return Err(headless_failure(json, class, anyhow::anyhow!("{error}")));
        }
    };
    leave_the_end_to_the_signal().await;
    // This loop is the log's only reader, and what it prints is the run's
    // output: a slow pipe must delay it, never lose it.
    handle.keep_unread_events();

    let mut cursor = EventCursor::new(0);
    let mut first_input = true;
    let mut messaging_closed = false;
    let wait_timeout = Duration::from_secs(headless_messaging::HEADLESS_WAIT_HEARTBEAT_SECS);
    let inbox = handle.peer_inbox();

    // Startup notices (MCP connect, `SessionStart` hooks) are host records
    // recorded before the turn; render them before the prompt's own notices.
    match handle.wait(cursor, Duration::ZERO).await {
        Ok(page) => {
            leave_the_end_to_the_signal().await;
            cursor = page.next;
            note_missed_events(
                page.missed_events,
                json,
                first_input,
                &mut std::io::stdout(),
                &mut std::io::stderr(),
            );
            for event in page.events {
                match event.body {
                    SessionEventBody::Record {
                        agent: AgentRef::Main,
                        record,
                    } => render_record(&record, json, quiet, &mut first_input),
                    SessionEventBody::Live {
                        agent: AgentRef::Main,
                        event,
                    } => render_live(&event, json, quiet),
                    _ => {}
                }
            }
        }
        Err(error) => {
            let _ = handle.close().await;
            return Err(headless_failure(
                json,
                RunExitClass::Provider,
                anyhow::anyhow!("{error}"),
            ));
        }
    }

    // Prepare the outgoing prompt: expand `@file` mentions and route any
    // `@agent` mention to the matching sub-agent (parity with the TUI), and
    // expand `todo#N` / `task#N` references against this agent's own list.
    let context = handle.prompt_context().await;
    let outgoing = hrdr_app::prepare_outgoing_tracked(
        &context.sandbox_policy,
        &prompt,
        &hrdr_app::OutgoingAgent {
            names: &context.agent_names,
            todos: &context.todos,
            tools: &context.tool_names,
        },
        &context.cwd,
        context.project_instructions,
        context.unix_style_paths,
    );
    let display = outgoing.text().to_string();
    let notices = outgoing.notices().to_vec();
    for notice in &notices {
        emit_startup_notice(notice, json, quiet);
    }

    let messaging = headless_messaging::HeadlessMessaging::start(
        session_messaging,
        session_id,
        &cwd,
        &prompt,
        &inbox,
        quiet,
    )
    .await;
    if let Some(messaging) = &messaging {
        // Headless runs wire local IPC session messaging only; `[[peers]]`
        // remote discovery/outbox is set up by the interactive frontend.
        handle.set_messaging(messaging.view());
    }

    let steer = outgoing.into_steer(display);
    match handle
        .command(SessionCommand::Submit {
            to: AgentRef::Main,
            steer,
        })
        .await
    {
        Ok(CommandAck::Accepted { .. }) => {}
        Ok(CommandAck::Refused(SessionError::TooLarge { .. })) => {
            let _ = handle.close().await;
            let error = anyhow::anyhow!(
                "the prompt is too large for the agent's message queue ({} bytes of queued text)",
                hrdr_agent::seam::MAX_INBOX_BYTES
            );
            return Err(headless_failure(json, RunExitClass::Config, error));
        }
        Ok(CommandAck::Refused(error)) => {
            let _ = handle.close().await;
            let error = anyhow::anyhow!("could not submit the prompt: {error}");
            return Err(headless_failure(json, RunExitClass::Config, error));
        }
        Ok(CommandAck::Cancelled { .. }) | Ok(CommandAck::Answered) => {
            let _ = handle.close().await;
            let error = anyhow::anyhow!("could not submit the prompt");
            return Err(headless_failure(json, RunExitClass::Config, error));
        }
        Err(error) => {
            let _ = handle.close().await;
            let error = anyhow::anyhow!("could not submit the prompt: {error}");
            return Err(headless_failure(json, RunExitClass::Config, error));
        }
    }
    leave_the_end_to_the_signal().await;

    let mut hit_max_steps = false;
    let mut failure: Option<HeadlessFailure> = None;
    let mut waiting_since: Option<Instant> = None;
    let mut next_heartbeat: Option<Instant> = None;
    loop {
        let timeout = next_heartbeat.map_or(wait_timeout, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .min(wait_timeout)
        });
        let page = match handle.wait(cursor, timeout).await {
            Ok(page) => page,
            Err(error) => {
                failure = Some(headless_failure(
                    json,
                    RunExitClass::Provider,
                    anyhow::anyhow!("{error}"),
                ));
                break;
            }
        };
        leave_the_end_to_the_signal().await;
        cursor = page.next;
        note_missed_events(
            page.missed_events,
            json,
            first_input,
            &mut std::io::stdout(),
            &mut std::io::stderr(),
        );
        for event in page.events {
            match event.body {
                SessionEventBody::Record {
                    agent: AgentRef::Main,
                    record,
                } => render_record(&record, json, quiet, &mut first_input),
                SessionEventBody::Live {
                    agent: AgentRef::Main,
                    event,
                } => render_live(&event, json, quiet),
                SessionEventBody::TurnEnded {
                    agent: AgentRef::Main,
                    outcome,
                    ..
                } => {
                    // Local-IPC admission closes at the first `TurnEnded`; the
                    // snapshot this exits on is taken after that closes.
                    if !messaging_closed {
                        if let Some(messaging) = &messaging {
                            messaging.next_turn().await;
                            leave_the_end_to_the_signal().await;
                        }
                        messaging_closed = true;
                    }
                    match outcome {
                        SessionTurnOutcome::Ended(reason) => {
                            if reason == TurnEndReason::MaxSteps {
                                hit_max_steps = true;
                            }
                            if json {
                                emit_done_json(reason);
                            } else {
                                println!();
                            }
                        }
                        SessionTurnOutcome::Cancelled => {
                            failure = Some(headless_failure(
                                json,
                                RunExitClass::Other,
                                anyhow::anyhow!("the turn was cancelled"),
                            ));
                        }
                        SessionTurnOutcome::Failed { kind, message, .. } => {
                            let class = match kind {
                                FailureKind::MaxCost => RunExitClass::MaxCost,
                                FailureKind::Config => RunExitClass::Config,
                                FailureKind::Provider => RunExitClass::Provider,
                                FailureKind::Hook => RunExitClass::Other,
                            };
                            failure =
                                Some(headless_failure(json, class, anyhow::anyhow!("{message}")));
                        }
                    }
                }
                _ => {}
            }
        }
        if failure.is_some() {
            break;
        }
        let snapshot = handle.snapshot();
        // `Idle` is terminal only once every event up to the snapshot's head
        // has been read: a delivery turn that failed after delivering its
        // report leaves its error notice and `TurnEnded` behind the cursor.
        if messaging_closed
            && snapshot.status == SessionStatus::Idle
            && snapshot.event_head <= cursor
        {
            break;
        }
        match &snapshot.status {
            SessionStatus::Waiting { on } => {
                let since = *waiting_since.get_or_insert_with(Instant::now);
                let beat = *next_heartbeat.get_or_insert(since + wait_timeout);
                if Instant::now() >= beat {
                    if !hrdr_tools::process_groups_ended() {
                        emit_headless_heartbeat(
                            &headless_messaging::format_heartbeat_line(since.elapsed(), on),
                            json,
                            quiet,
                        );
                    }
                    next_heartbeat = Some(Instant::now() + wait_timeout);
                }
            }
            _ => {
                waiting_since = None;
                next_heartbeat = None;
            }
        }
    }
    // Also a signal that landed while the run waited for background work.
    leave_the_end_to_the_signal().await;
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
    match handle.close().await {
        Ok(notes) => {
            leave_the_end_to_the_signal().await;
            for note in notes {
                if !quiet {
                    chrome_line(crossterm::style::Color::DarkGrey, &format!("[{note}]"), "");
                }
            }
        }
        Err(error) => {
            leave_the_end_to_the_signal().await;
            if failure.is_none() {
                failure = Some(headless_failure(
                    json,
                    RunExitClass::Provider,
                    anyhow::anyhow!("{error}"),
                ));
            }
        }
    }
    leave_the_end_to_the_signal().await;
    if let Some(failure) = failure {
        return Err(failure);
    }
    Ok(if hit_max_steps {
        RunExitClass::MaxSteps
    } else {
        RunExitClass::Completed
    })
}

/// Say that output is missing, when the host log dropped events this run had
/// not read yet: on `err` whatever `--quiet` says, and as a record on `out` too
/// under `--json`.
fn note_missed_events(
    missed: u64,
    json: bool,
    first_input: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) {
    if missed == 0 {
        return;
    }
    if json && let Some(line) = record_json(&hrdr_agent::missed_events_record(missed), first_input)
    {
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
    let _ = writeln!(err, "warning: {}", hrdr_agent::missed_events_notice(missed));
}

/// Render one main-agent canonical record: `--json` event or default chrome.
fn render_record(record: &hrdr_agent::Event, json: bool, quiet: bool, first_input: &mut bool) {
    // The host records a turn failure as an `[error]` notice before its
    // `TurnEnded` outcome, and nothing else on the headless main stream emits
    // that marker: `SessionStart` hook notes are plain text and `SessionHost`
    // never goes through `registry::start_turn`. Headless already reports the
    // failure once (the `--json` `error` event or stderr `Error:`), so
    // suppressing the record avoids printing the same message twice.
    if matches!(
        &record.body,
        EventBody::Notice(text) if text.starts_with(hrdr_agent::ERROR_NOTICE_MARKER)
    ) {
        return;
    }
    if json {
        if let Some(line) = record_json(record, *first_input) {
            println!("{line}");
            let _ = std::io::stdout().flush();
        }
    } else {
        match &record.body {
            EventBody::Text(t) => {
                print!("{}", sanitize_terminal_text(t));
                let _ = std::io::stdout().flush();
            }
            EventBody::Reasoning(_) | EventBody::PeerDelivered { .. } | EventBody::Steered(_) => {}
            EventBody::ToolStart { name, args, .. } if !quiet => {
                chrome_line(
                    crossterm::style::Color::DarkYellow,
                    &format!("⚙ {name}"),
                    &format!(" {}", hrdr_tools::truncate_inline(args, 120)),
                );
            }
            EventBody::ToolOutput { chunk, .. } if !quiet => {
                chrome_fragment(
                    crossterm::style::Color::DarkGrey,
                    &sanitize_terminal_text(chunk),
                );
                let _ = std::io::stderr().flush();
            }
            EventBody::Notice(text) if !quiet => {
                chrome_line(
                    crossterm::style::Color::DarkGrey,
                    &notice_chrome_text(text),
                    "",
                );
            }
            EventBody::PeerRelayed { from, to, text } if !quiet => chrome_line(
                crossterm::style::Color::DarkGrey,
                &sanitize_terminal_text(&format!(
                    "→ peer message from {} to {}: {text}",
                    hrdr_agent::sanitize_display_label(from),
                    hrdr_agent::sanitize_display_label(to)
                )),
                "",
            ),
            EventBody::ToolEnd { name, ok, .. } if !quiet => {
                let (mark, colour) = if *ok {
                    ("✓", crossterm::style::Color::DarkGreen)
                } else {
                    ("✗", crossterm::style::Color::DarkRed)
                };
                chrome_line(colour, mark, &format!(" {name}"));
            }
            _ => {}
        }
    }
    if matches!(&record.body, EventBody::Steered(_)) {
        *first_input = false;
    }
}

/// Render one main-agent live (bookkeeping) event.
fn render_live(event: &AgentEvent, json: bool, quiet: bool) {
    if json {
        if let Some(line) = live_json(event) {
            println!("{line}");
            let _ = std::io::stdout().flush();
        }
        return;
    }
    if quiet {
        return;
    }
    if let AgentEvent::Retry(notice) = event {
        // One line for the whole wait: `hrdr run` prints lines, so it has no
        // row to count down — the same text a retry notice carried.
        chrome_line(
            crossterm::style::Color::DarkGrey,
            &notice_chrome_text(&notice.message()),
            "",
        );
        return;
    }
    if let AgentEvent::Usage {
        prompt_tokens,
        completion_tokens,
        cached_prompt_tokens,
        reasoning_tokens,
        session_cost_usd,
        cost_partial,
        ..
    } = event
    {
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
                    hrdr_app::fmt_cost_maybe_partial(c, *cost_partial)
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
}

/// A canonical record as one single-line JSON object, carrying its `seq` and
/// `at_ms` stamp.
fn record_json(record: &hrdr_agent::Event, first_input: bool) -> Option<String> {
    let mut v = event_body_json(&record.body, first_input);
    v["seq"] = serde_json::json!(record.seq);
    v["at_ms"] = serde_json::json!(record.at_ms);
    Some(v.to_string())
}

/// One canonical [`EventBody`] as a JSON object without its stamp.
fn event_body_json(body: &EventBody, first_input: bool) -> serde_json::Value {
    use serde_json::json;
    match body {
        EventBody::Text(t) => json!({"type": "text", "text": t}),
        EventBody::Reasoning(t) => json!({"type": "reasoning", "text": t}),
        EventBody::ToolStart { id, name, args } => {
            json!({"type": "tool_start", "id": id, "name": name, "args": args})
        }
        EventBody::ToolOutput { id, chunk } => {
            json!({"type": "tool_output", "id": id, "chunk": chunk})
        }
        EventBody::ToolEnd {
            id,
            name,
            result,
            ok,
        } => {
            json!({"type": "tool_end", "id": id, "name": name, "ok": ok, "result": result})
        }
        EventBody::Notice(text) => json!({"type": "notice", "text": text}),
        EventBody::Steered(text) => {
            let kind = if first_input { "prompt" } else { "steer" };
            json!({"type": kind, "text": text})
        }
        EventBody::PeerDelivered { sender, text } => {
            json!({"type": "peer", "sender": sender, "text": text})
        }
        EventBody::PeerRelayed { from, to, text } => {
            json!({"type": "peer_relayed", "from": from, "to": to, "text": text})
        }
    }
}

/// One bookkeeping live event as a JSON line, without stamps; `None` for one
/// the headless stream does not carry.
fn live_json(event: &AgentEvent) -> Option<String> {
    use serde_json::json;
    let v = match event {
        AgentEvent::History { messages } => json!({"type": "history", "messages": messages}),
        AgentEvent::TodoUpdated(todos) => json!({"type": "todo", "todos": todos}),
        // The live `notice` line for a retry: the same `type` and `text` it
        // carried as a record, and no `seq`/`at_ms` — a retry adds no
        // transcript row, so there is nothing to stamp, and a `--json` reader
        // has no row to count down either.
        AgentEvent::Retry(notice) => json!({"type": "notice", "text": notice.message()}),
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
            ..
        } => json!({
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
        }),
        _ => return None,
    };
    Some(v.to_string())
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
                &notice_chrome_text(line),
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
        (source.stamp(AgentEvent::History { messages: 0 }), "history"),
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

/// A retry is a live wait, not a transcript row: `hrdr run --json` prints it as
/// the live `notice` line — the same `type` and `text` a retry carried as a
/// record, and no `seq`/`at_ms`, since there is no row to stamp.
#[test]
fn a_retry_encodes_as_the_notice_line_with_the_whole_wait() {
    let retry = hrdr_agent::StampedEvent::from(AgentEvent::Retry(hrdr_agent::RetryNotice {
        cause: "rate limited (HTTP 429)".to_string(),
        delay: std::time::Duration::from_secs(31),
        attempt: 2,
        max_attempts: 10,
    }));
    assert!(retry.stamp().is_none(), "a retry adds no transcript row");
    let value: serde_json::Value =
        serde_json::from_str(&event_json(&retry, false).expect("the retry encodes")).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "type": "notice",
            "text": "rate limited (HTTP 429) — retrying in 31s (attempt 2/10)"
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
#[cfg(test)]
fn event_json(ev: &hrdr_agent::StampedEvent, first_input: bool) -> Option<String> {
    let mut v = match ev.event().as_transcript() {
        Some(body) => event_body_json(&body, first_input),
        None => return live_json(ev.event()),
    };
    if ev.is_canonical()
        && let Some(stamp) = ev.stamp()
    {
        v["seq"] = serde_json::json!(stamp.seq);
        v["at_ms"] = serde_json::json!(stamp.at_ms);
    }
    Some(v.to_string())
}

#[cfg(test)]
mod sanitize_tests {
    use super::{
        notice_chrome_text,
        sanitize_terminal_text,
    };
    use std::borrow::Cow;

    /// A notice's chrome line keeps its brackets and text and drops the escape,
    /// so a watch run's model-written label cannot clear the screen.
    #[test]
    fn a_notice_chrome_line_drops_control_characters() {
        assert_eq!(
            notice_chrome_text("background task #42 (watch #3 run 1: printf \"\x1b[2J\") finished"),
            "[background task #42 (watch #3 run 1: printf \"[2J\") finished]"
        );
    }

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
    use super::{
        HeartbeatSink,
        heartbeat_sink,
        note_missed_events,
    };

    #[test]
    fn a_gap_in_the_output_is_said_on_stderr_even_without_chrome() {
        for json in [false, true] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            note_missed_events(3, json, false, &mut out, &mut err);
            let err = String::from_utf8(err).unwrap();
            assert!(err.contains("3 events were dropped"), "{err}");
            assert_eq!(!out.is_empty(), json, "{json}");

            let (mut out, mut err) = (Vec::new(), Vec::new());
            note_missed_events(0, json, false, &mut out, &mut err);
            assert!(out.is_empty() && err.is_empty());
        }
    }

    #[test]
    fn heartbeat_sink_routes_json_chrome_and_quiet() {
        assert_eq!(heartbeat_sink(true, true), HeartbeatSink::Json);
        assert_eq!(heartbeat_sink(true, false), HeartbeatSink::Json);
        assert_eq!(heartbeat_sink(false, true), HeartbeatSink::Silent);
        assert_eq!(heartbeat_sink(false, false), HeartbeatSink::Chrome);
    }
}
