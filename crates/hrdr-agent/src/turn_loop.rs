//! Turn execution, tool dispatch, streaming, retries, and cleanup.

use super::*;
use std::sync::atomic::{AtomicU8, Ordering};

/// With this many tool rounds left in a turn, the model is told to wrap up
/// (appended to the last tool result of that round).
const WRAP_UP_WARNING_ROUNDS: usize = 3;

/// What the harness tells the model when the tool-round budget runs out, ahead
/// of the final round that is sent with no tools.
pub(crate) const WRAP_UP_PROMPT: &str = "[The tool-call budget for this turn is exhausted. Do      not request more tool calls. Summarize what you accomplished and what remains to be done.]";

/// Fraction of the tool-round budget after which the model gets one *soft*
/// warning — numerator over [`CHECKPOINT_WARNING_DEN`].
///
/// [`WRAP_UP_WARNING_ROUNDS`] is far too late to act on: three rounds is enough
/// to write a summary, not to commit half-finished work and re-plan the rest.
/// Transcripts show the hard stop landing mid-plan with no warning at all — an
/// autonomous run died roughly a quarter of the way through its list, leaving
/// uncommitted edits and nothing sequenced. At 80% there is still real budget
/// left to checkpoint with.
const CHECKPOINT_WARNING_NUM: usize = 4;
const CHECKPOINT_WARNING_DEN: usize = 5;

/// The round after which the soft checkpoint warning fires, or `None` when the
/// budget is too small for it to be worth anything (the 80% mark lands on the
/// last round, where [`WRAP_UP_WARNING_ROUNDS`] already speaks).
pub(crate) fn checkpoint_warning_round(max_steps: usize) -> Option<usize> {
    let at = (max_steps * CHECKPOINT_WARNING_NUM).div_ceil(CHECKPOINT_WARNING_DEN);
    (at >= 1 && at < max_steps).then_some(at)
}

/// Capacity of the per-tool and shared live-output channels used to forward
/// [`ToolContext::stream`](hrdr_tools::ToolContext::stream) chunks to the UI
/// (see `run_tool_batch`). This is advisory progress output, not the
/// authoritative tool result, so both channels are bounded rather than
/// unbounded: a tool that emits output faster than the UI drains it (e.g. a
/// shell command printing millions of lines) must never queue without limit.
/// The cap is generous for a normal burst — far more than a screen's worth
/// — while keeping the per-in-flight-tool buffer small and fixed; anything past
/// the cap is dropped (`try_send` returns `Full`), never queued or blocked on.
///
/// This bounds the two channels this pipeline owns (`ctx.stream` and the shared
/// forwarder), which fully defeats a synchronous emit tight-loop. The hop past
/// them is the frontend's: the TUI's `EventSender` feeds a bounded channel and
/// coalesces streaming deltas into its backlog tail, so a flood grows that
/// backlog by events, not by output.
const UI_STREAM_CAP: usize = 1024;

/// How long a finished tool batch waits for its live-output forwarders to close
/// before dropping what they still hold (see `run_tool_batch`). They close as
/// soon as every tool's context is dropped, so this is reached only if a tool
/// detaches a clone of its stream — a bug the batch's `debug_assert` reports.
const STREAM_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// Consecutive identical failures after which the exact same call is refused
/// without executing (small models loop on verbatim retries).
const REPEAT_REFUSE_AFTER: u32 = 2;

/// Consecutive identical calls — **whatever their outcome** — after which the
/// model is told it is repeating itself (see [`RepeatGuard`]).
///
/// Three, not two: the second identical call is often a real check rather than a
/// loop (re-`read` a file after editing it, re-run the test that just failed).
/// The third is where the pattern stops being a check — nothing between call two
/// and call three changed the world, so call three cannot learn anything call two
/// didn't. Opencode picked the same number independently (`session/processor.ts`
/// fires on the last 3 tool parts being identical).
const REPEAT_NUDGE_AFTER: u32 = 3;

/// Byte budget for per-turn **relevance recall** injected alongside the opening
/// user message (the full text of the most relevant memories). It stays small
/// next to the always-loaded pointer index (~25 KB) while giving the model room
/// for a few complete facts; recall truncates/drops entries to never exceed it.
const MEMORY_RECALL_BUDGET: usize = 4 * 1024;

/// Anti-loop breaker: tracks the last call (tool + raw args), how many times
/// that *exact same* call has been made in a row, and how many of those in a row
/// failed. Any intervening different call resets both counters, so a legitimate
/// `test → edit → test` cycle never trips anything.
///
/// Two failure modes, two answers:
///
/// - **Failing** verbatim retries are refused outright after
///   [`REPEAT_REFUSE_AFTER`] — the call has nothing to offer and small models
///   will retry it forever.
/// - **Succeeding** identical calls are the quieter wedge: `read` the same file,
///   `grep` the same pattern, re-run a `cargo test` that exits 0. Nothing errors,
///   so nothing notices, and the round budget and cost cap drain at full speed.
///   Those get a nudge on the result after [`REPEAT_NUDGE_AFTER`] and nothing
///   more — refusing a call that works would break real work, and hrdr is
///   autonomous, so there is nobody to ask.
#[derive(Default)]
pub(crate) struct RepeatGuard {
    key: Option<u64>,
    /// Consecutive calls with `key`, successes included.
    calls: u32,
    /// Consecutive *failures* with `key`; a success zeroes it but keeps `key`.
    failures: u32,
}

fn call_key(name: &str, raw_args: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    name.hash(&mut h);
    raw_args.hash(&mut h);
    h.finish()
}

impl RepeatGuard {
    /// The refusal message when this call must not run again (it already
    /// failed [`REPEAT_REFUSE_AFTER`]+ times in a row), else `None`.
    pub(crate) fn refusal(&self, name: &str, raw_args: &str) -> Option<String> {
        (self.key == Some(call_key(name, raw_args)) && self.failures >= REPEAT_REFUSE_AFTER).then(
            || {
                format!(
                    "refused without running: this exact {name} call already failed {} \
                     times in a row — change the arguments or the approach; if you're \
                     stuck, stop and tell the user what you tried",
                    self.failures
                )
            },
        )
    }

    /// Record a call's outcome; returns the nudge to append to the result the
    /// model sees, when this call is a repeat worth telling it about.
    ///
    /// `repeatable` is the tool's own opt-out (see
    /// [`Tool::repeatable`](hrdr_tools::Tool::repeatable)): a poll answering the
    /// same question until the answer changes is *supposed* to be identical, so
    /// it never earns the success nudge. It still earns the failure nudge —
    /// polling that keeps erroring is a loop whatever the tool.
    pub(crate) fn record(
        &mut self,
        name: &str,
        raw_args: &str,
        ok: bool,
        repeatable: bool,
    ) -> Option<String> {
        let k = call_key(name, raw_args);
        if self.key != Some(k) {
            self.key = Some(k);
            self.calls = 1;
            self.failures = u32::from(!ok);
            return None;
        }
        self.calls += 1;
        if !ok {
            self.failures += 1;
            // Gated on the streak length rather than "this is a repeat" so a
            // success in the middle of the streak still costs a full pair of
            // failures before the nudge returns — the same point the refusal
            // arms at.
            return (self.failures >= REPEAT_REFUSE_AFTER).then(|| {
                format!(
                    "\n[note: this exact call has failed {} times in a row — change the input \
                     or approach instead of retrying it verbatim]",
                    self.failures
                )
            });
        }
        self.failures = 0;
        (!repeatable && self.calls >= REPEAT_NUDGE_AFTER).then(|| {
            format!(
                "\n[note: you have now made this exact {name} call {} times in a row. It \
                 succeeded and nothing changed in between, so making it again cannot tell you \
                 anything new — change approach, or stop and report what you have]",
                self.calls
            )
        })
    }
}

/// Render a tool's error for the model: the full `anyhow` context chain, not
/// just the outermost frame.
///
/// `{e}` prints only the last `.context(...)`, which is the summary a *human*
/// wants and the opposite of what the model needs — "invalid edit args" without
/// "missing field `old_string`" gives it nothing to correct. `{e:#}` appends
/// each source, `outer: inner: root`.
pub(crate) fn tool_error_text(e: &anyhow::Error) -> String {
    format!("Error: {e:#}")
}

/// Error classification lives in hrdr-llm, next to the [`hrdr_llm::ChatError`]
/// it reads — the agent decides what to *do* about a failure ("compact and
/// retry", "give up on this round"), not what the failure *is*. `is_transient`
/// and `retry_after_hint` moved with it and are now read only by
/// [`hrdr_llm::RetryBudget`]; overflow is the one classification the agent still
/// acts on itself, so it is re-exported here where its call sites already
/// spell it `crate::is_context_overflow`.
pub(crate) use hrdr_llm::is_context_overflow;

/// Drain a chat stream into an [`Accumulator`], emitting `Reasoning` and `Text`
/// deltas as they arrive. Shared by the turn loop, the budget-exhausted wrap-up
/// round, and (with a no-op sink) the one-off compaction call.
///
/// Also times the round's generation window — see [`Drained::decode`].
pub(crate) async fn drain_stream<F: FnMut(AgentEvent)>(
    stream: &mut ChatStream,
    on_event: &mut F,
) -> Result<Drained> {
    let mut acc = Accumulator::new();
    // First chunk that carried a payload of *any* kind. Not `first_token_at`
    // from the events: a round whose whole output is one tool call streams only
    // `input_json_delta`s, which are accumulated silently and would leave this
    // round timed at zero.
    let mut first_payload: Option<std::time::Instant> = None;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if first_payload.is_none() && chunk_has_payload(&chunk) {
            first_payload = Some(std::time::Instant::now());
        }
        // Empty deltas are dropped rather than forwarded, in BOTH directions.
        // Servers do send them: a Qwen3-style backend keeps emitting
        // `reasoning_content: ""` on every content chunk once it stops thinking
        // (and `content: ""` while it is still thinking), where other providers
        // omit the field entirely. Either one, forwarded, silently shreds the
        // transcript — the frontend only merges a delta into the previous entry
        // when that entry is the matching kind, so an empty event of the *other*
        // kind lands in between and forces a new block per chunk. An empty
        // `Text` also closes the open reasoning block, fragmenting reasoning the
        // same way. Both render as nothing, so the only visible symptom is one
        // `#N assistant` header per token group.
        //
        // `acc.push` is still called for every chunk — it accumulates content
        // and tool-call fragments; only the *event* is suppressed. Its error
        // (the accumulated reply past the byte budget) ends the stream exactly
        // like the SSE-overflow error would.
        acc.absorb(&chunk)?;
        // The chunk is ours: its deltas move into the events rather than being
        // copied once more per token. Reasoning first, as it streams first.
        if let Some(choice) = chunk.choices.into_iter().next() {
            if let Some(reasoning) = choice.delta.reasoning_content
                && !reasoning.is_empty()
            {
                on_event(AgentEvent::Reasoning(reasoning));
            }
            if let Some(text) = choice.delta.content
                && !text.is_empty()
            {
                on_event(AgentEvent::Text(text));
            }
        }
    }
    Ok(Drained {
        decode: first_payload
            .map(|t| t.elapsed())
            .unwrap_or(std::time::Duration::ZERO),
        acc,
    })
}

/// One drained round: what the model produced, and how long it took to produce
/// it.
pub(crate) struct Drained {
    pub acc: Accumulator,
    /// From the round's first streamed payload byte to the end of its stream —
    /// generation time, with the prefill wait ahead of it excluded. Zero for a
    /// round that streamed nothing at all.
    pub decode: std::time::Duration,
}

/// Which view of `self.messages` a round sends. It is a *view*, rebuilt per
/// connection attempt, rather than a swap of the field: overflow recovery
/// compacts `self.messages`, and it has to compact the canonical history — the
/// one with the tool protocol intact — or the retry would flatten a history
/// that had already lost its tool_use/tool_result pairing.
#[derive(Clone, Copy)]
enum RequestHistory {
    /// Send `self.messages` as-is.
    Canonical,
    /// Send [`flatten_tool_protocol`]'s output: the forced wrap-up round carries
    /// no `tools` definition, and backends 400 on tool blocks without one.
    ProtocolFree,
}

/// Whether a chunk carried any of the model's output, as opposed to being the
/// trailing usage-only chunk (or a keep-alive, or one of the empty deltas a
/// Qwen3-style backend sprays). Tool-call fragments count: they are output the
/// model had to generate, and for many rounds they are all of it.
fn chunk_has_payload(chunk: &hrdr_llm::ChatChunk) -> bool {
    chunk.choices.first().is_some_and(|c| {
        c.delta
            .content
            .as_ref()
            .is_some_and(|text| !text.is_empty())
            || c.delta
                .reasoning_content
                .as_ref()
                .is_some_and(|r| !r.is_empty())
            || c.delta.tool_calls.as_ref().is_some_and(|c| !c.is_empty())
    })
}

/// Repair a history left dangling by an interrupted turn. An assistant message
/// with `tool_calls` must be followed by a `role:"tool"` result for every call
/// id, or strict servers (OpenAI, and infr) reject the next request. Any
/// tool-calling assistant message missing results (the turn was cancelled
/// mid tool-call) gets a stub result appended for each unanswered id, inserted
/// right after that turn's existing results so ordering stays correct.
///
/// Scans the **whole** history, not just the most recent tool-calling turn: a
/// resumed or hand-edited session can carry an older dangling turn buried
/// earlier in the messages (e.g. two interrupted turns before a save), and
/// leaving it unrepaired would keep the session permanently invalid even after
/// the newest turn is fixed.
/// What hrdr says when its endpoint hands back a tool call as prose.
///
/// The failure it describes is silent by construction. An OpenAI-compatible
/// server that has not been told how to *parse* its model's tool-call syntax
/// still answers 200 with a perfectly well-formed completion — the tool call is
/// just sitting in `content` as text, and `tool_calls` is empty. vLLM does
/// exactly this when started without `--enable-auto-tool-choice
/// --tool-call-parser <parser>`: it returns the raw text rather than erroring,
/// so nothing in the response says anything is wrong. hrdr sees a model that
/// narrates tool use and never calls a tool, forever, with no error to retry.
pub(crate) const UNPARSED_TOOL_CALL_NOTICE: &str = "⚠ this endpoint returned a tool call as plain text — it looks like the server isn't \
     parsing tool calls. vLLM needs `--enable-auto-tool-choice --tool-call-parser <parser>`; \
     llama.cpp needs `--jinja` (and a template that supports tools).";

/// Whether `text` looks like a tool call the server failed to parse.
///
/// Keyed on the wrappers the chat templates emit, not on JSON: a model
/// *discussing* a tool call writes its name and arguments, but it does not
/// reproduce the template's control markers. Deliberately narrow — this drives a
/// warning about the operator's setup, and crying wolf about it is worse than
/// staying quiet.
///
/// Host is not part of the test. The symptom only occurs on a self-hosted
/// server (a hosted API parses its own models' output), and "self-hosted" is not
/// something an endpoint's hostname tells you — a vLLM box behind private DNS on
/// another machine is the common case, not the exception.
pub(crate) fn looks_like_unparsed_tool_call(text: &str) -> bool {
    const MARKERS: &[&str] = &[
        "<tool_call>",           // Qwen, Hermes, many others
        "<|tool_call",           // Granite / assorted pipe-delimited templates
        "<|python_tag|>",        // Llama 3.x
        "<function=",            // Llama 3.1 built-in / functionary
        "<tool▁call▁begin｜>",   // DeepSeek (its own unicode delimiters)
        "<|tool▁calls▁begin|>",  // DeepSeek R1
        "[TOOL_CALLS]",          // Mistral
        "<|channel|>commentary", // gpt-oss / harmony
        "functools[",            // assorted fine-tunes
    ];
    MARKERS.iter().any(|m| text.contains(m))
}

/// The stub an interrupted turn's dangling tool calls get when nothing says
/// better: the call was killed, so there is no result to wait for.
pub(crate) const INTERRUPTED_TOOL_RESULT: &str = "[interrupted]";

pub(crate) fn repair_dangling_tool_calls(messages: &mut Vec<ChatMessage>) {
    repair_dangling_tool_calls_with_reason(messages, INTERRUPTED_TOOL_RESULT, None);
}

/// [`repair_dangling_tool_calls`] with the reason to record, and — when the
/// caller has it in scope — the background registry to consult.
///
/// A call the interrupted turn *parked* instead of killing
/// (`BackgroundKind::Tool`) is answered with a stub naming its task, so the
/// model knows a result will arrive rather than reading the call as lost; a
/// task that was cancelled in the meantime never delivers one, so its call keeps
/// the generic reason. The registry is optional because every other caller (a
/// resumed session, which reloads a snapshot that has no live registry) can only
/// say the generic reason.
pub(crate) fn repair_dangling_tool_calls_with_reason(
    messages: &mut Vec<ChatMessage>,
    reason: &str,
    background: Option<&Mutex<Vec<hrdr_tools::BackgroundTask>>>,
) -> usize {
    // One lock for the whole repair: the parked ids do not change during it,
    // and a per-call lookup would lock once per missing result.
    let parked: std::collections::HashMap<String, u64> = match background {
        Some(tasks) => {
            let tasks = tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Newest wins per `tool_id`: push order puts the latest entry last.
            // Cancellation is applied *after* that pick, so an older entry with
            // the same id cannot answer for a newer call that was cancelled.
            let newest: std::collections::HashMap<String, u64> = tasks
                .iter()
                .filter(|task| task.kind == hrdr_tools::BackgroundKind::Tool)
                .filter_map(|task| task.tool_id.clone().map(|id| (id, task.id)))
                .collect();
            let cancelled: std::collections::HashSet<u64> = tasks
                .iter()
                .filter(|task| task.kind == hrdr_tools::BackgroundKind::Tool && task.cancelled)
                .map(|task| task.id)
                .collect();
            newest
                .into_iter()
                .filter(|(_, id)| !cancelled.contains(id))
                .collect()
        }
        None => std::collections::HashMap::new(),
    };
    let mut repaired = 0;
    let mut idx = 0;
    while idx < messages.len() {
        if messages[idx].role != Role::Assistant || messages[idx].tool_calls.is_none() {
            idx += 1;
            continue;
        }
        let call_ids: Vec<String> = messages[idx]
            .tool_calls
            .as_ref()
            .map(|calls| calls.iter().map(|c| c.id.clone()).collect())
            .unwrap_or_default();
        // This turn's own results are the contiguous run of `role:"tool"`
        // messages immediately following it — the next non-tool message starts
        // a different turn, so it can't answer this one's calls.
        let mut end = idx + 1;
        while end < messages.len() && messages[end].role == Role::Tool {
            end += 1;
        }
        let answered: std::collections::HashSet<&str> = messages[idx + 1..end]
            .iter()
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        let missing: Vec<String> = call_ids
            .into_iter()
            .filter(|id| !answered.contains(id.as_str()))
            .collect();
        let inserted = missing.len();
        for (offset, id) in missing.into_iter().enumerate() {
            let stub = match parked.get(&id) {
                Some(task) => format!(
                    "[moved to background task #{task} — its result will arrive when it finishes]"
                ),
                None => reason.to_string(),
            };
            messages.insert(end + offset, ChatMessage::tool_result(id, stub));
        }
        repaired += inserted;
        idx = end + inserted;
    }
    repaired
}

/// Render the not-yet-`completed`/`cancelled` TODO items as `#id [ ] content` /
/// `#id [~] content` lines, one per item — the id the todo tools render
/// (`render_todos` in `hrdr-tools::tools::todo`) so `todo_update` can name each
/// one, minus the completed/cancelled items, since those are exactly what a
/// turn-end nudge needs to call out.
pub(crate) fn render_unfinished_todos(todos: &[TodoItem]) -> String {
    todos
        .iter()
        .filter(|t| !matches!(t.status.as_str(), "completed" | "cancelled"))
        .map(|t| {
            let mark = if t.status.as_str() == "in_progress" {
                "~"
            } else {
                " "
            };
            format!("#{} [{mark}] {}", t.id, t.content)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Render the goal for the goal reminders (turn-end and mid-turn) as an
/// `○ content` line: the goal counterpart of [`render_unfinished_todos`].
fn render_pending_goal(goal: &Goal) -> String {
    format!("○ {}", goal.content)
}

/// Whether a mid-turn goal reminder is due.
///
/// `None` and `Some(Duration::ZERO)` both mean never — a zero timeout disables
/// the reminder. Otherwise one is due once `timeout` has elapsed since `last`
/// (the turn's start, or the previous reminder).
pub(crate) fn goal_nudge_due(
    last: std::time::Instant,
    now: std::time::Instant,
    timeout: Option<std::time::Duration>,
) -> bool {
    timeout.is_some_and(|timeout| !timeout.is_zero() && now.duration_since(last) >= timeout)
}

/// Guard against an assistant turn carrying neither text nor a tool call.
///
/// `Accumulator::into_message` leaves both `content` and `tool_calls` unset
/// when the model's reply was genuinely empty (e.g. a `stop` with no delta
/// and no tool call), which serializes as a bare `{"role":"assistant"}` on
/// the wire. Some strict OpenAI-compatible servers 400 on *any* request whose
/// history contains one of those, wedging every later request in the
/// session. A short placeholder keeps the message round-trippable; nothing
/// else about it (in particular, no `tool_calls`) changes, so no
/// tool-call/result pairing invariant is affected.
pub(crate) fn ensure_assistant_has_content(msg: &mut ChatMessage) {
    let empty_text = msg
        .content
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty();
    if empty_text && msg.tool_calls.is_none() {
        msg.content = Some("(no response)".to_string());
    }
}

/// Human-readable elapsed time, magnitude-relative: the two largest adjacent
/// units — hours+minutes, minutes+seconds, or seconds+milliseconds — or just
/// milliseconds under one second. Examples: `53ms`, `5s 12ms`, `1m 31s`,
/// `1h 32m`. The coarse unit gives the magnitude; the finer one keeps
/// precision without a wall of units.
pub(crate) fn format_duration(d: std::time::Duration) -> String {
    let ms = d.as_millis();
    if ms >= 3_600_000 {
        format!("{}h {}m", ms / 3_600_000, (ms % 3_600_000) / 60_000)
    } else if ms >= 60_000 {
        format!("{}m {}s", ms / 60_000, (ms % 60_000) / 1_000)
    } else if ms >= 1_000 {
        format!("{}s {}ms", ms / 1_000, ms % 1_000)
    } else {
        format!("{ms}ms")
    }
}

/// The wait a retry notice names: whole seconds, as the backoff schedule is
/// written, or [`format_duration`]'s milliseconds below one second, so a
/// server's sub-second hint (`250ms`, `0.4s`) does not read as `0s`. Shared by
/// every retry notice so their wording cannot drift.
fn retry_delay_label(delay: std::time::Duration) -> String {
    if delay < std::time::Duration::from_secs(1) {
        format_duration(delay)
    } else {
        format!("{:.0}s", delay.as_secs_f64())
    }
}

/// One tool call's measured outcome: its wall-clock duration and result.
type TimedResult = (std::time::Duration, Result<String>);

/// One spawned tool call, plus what the batch guard needs to take it out of the
/// abort if the turn is interrupted while it is still running.
struct ToolCallTask {
    handle: tokio::task::JoinHandle<TimedResult>,
    /// `None` for a refused call that never ran.
    park: Option<ParkSpec>,
}

/// Everything a tool call needs to be taken out of an aborted turn: the
/// [`hrdr_tools::BackgroundKind::Tool`] registry entry it becomes, and whether
/// it can keep going without the turn.
///
/// Built in `run_tool_batch`, from the values the call is running with,
/// because the guard's `Drop` no longer has them: only the task handles are
/// left when the turn is aborted.
struct ParkSpec {
    /// The one-line label the registry entry carries — the tool's
    /// [`background_label`](hrdr_tools::Tool::background_label) for a
    /// detachable call, its bare name for one that is only waited out.
    label: String,
    /// The call's `tool_calls` id, recorded as the entry's `tool_id` so the
    /// dangling-call repair can answer the call by naming its task.
    tool_id: Option<String>,
    /// The tool's name, for the `ToolEnd` that settles the call's block.
    name: String,
    /// The agent's own registry entry ([`Agent::attach_live`]) the call's
    /// `ToolEnd` is recorded on when it finishes; `None` when nothing displays
    /// the agent, so there is no block to settle.
    live: Option<(AgentRegistry, u64)>,
    /// The registry the collector writes the finished entry into.
    background_tasks: Arc<std::sync::Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    /// The session's id counter the entry's id is minted from.
    ids: hrdr_tools::SessionIds,
    /// Whether the tool is [`detachable`](hrdr_tools::Tool::detachable): a
    /// detachable call is parked, one that is not is waited out.
    detachable: bool,
    /// Aborts a parked call when its entry is cancelled (`task_cancel`); a
    /// waited-out call has nothing to cancel it with.
    cancel: Arc<tokio::sync::Notify>,
    /// This call's shell-failure slot, read when a parked shell call finishes
    /// so its background delivery carries the reminder.
    shell_failure: Arc<std::sync::atomic::AtomicBool>,
    /// The agent's background shell-failure ids, keyed by background id.
    background_shell_failures: Arc<Mutex<std::collections::HashSet<u64>>>,
}

/// Takes every in-flight tool task out of an aborted turn — or kills it.
///
/// Each tool call in a batch runs as its own spawned task (see
/// `run_tool_batch`), and dropping a [`tokio::task::JoinHandle`] merely
/// detaches the task — the tool would keep running to its own timeout. This
/// guard is the explicit decision: on a cancelled turn (Esc-Esc aborts the turn
/// task, dropping `join_all`) or a panicking sibling (`resume_unwind` in
/// `run_tool_batch`), the guard's `Drop` deals with every handle still in
/// flight:
///
/// - a **detachable** call in [`ParkIntent::Park`] moves to the background
///   registry and finishes there (see [`park_tool_call`]);
/// - a call that **cannot detach** in the same mode keeps running and is
///   counted in [`hrdr_tools::ParkWaitOuts`], so the frontend that interrupted
///   the turn waits for it before launching the next one (see
///   [`wait_out_tool_call`]) — a `write` in flight must finish before the
///   model's next turn touches the same tree;
/// - everything else is aborted, which drops the tool future so a shell tool's
///   `kill_on_drop` kills the child.
///
/// On the normal completion path every handle has already finished, and
/// aborting a completed handle is a no-op.
struct ToolBatchGuard {
    tasks: Vec<ToolCallTask>,
    /// Kill or park the still-running calls. Read at `Drop`, so the frontend can
    /// set it immediately before aborting the turn.
    intent: Arc<AtomicU8>,
    /// The wait-out counter of the agent whose turn this is; see
    /// [`hrdr_tools::ParkWaitOuts`].
    waitouts: Arc<hrdr_tools::ParkWaitOuts>,
}

impl Drop for ToolBatchGuard {
    fn drop(&mut self) {
        let intent = hrdr_tools::ParkIntent::from_u8(self.intent.load(Ordering::Acquire));
        for ToolCallTask { handle, park } in std::mem::take(&mut self.tasks) {
            match park {
                // A finished handle has no work left to save; aborting it is the
                // no-op it always was.
                Some(spec) if intent == hrdr_tools::ParkIntent::Park && !handle.is_finished() => {
                    if spec.detachable {
                        park_tool_call(spec, handle);
                    } else {
                        wait_out_tool_call(spec, handle, Arc::clone(&self.waitouts));
                    }
                }
                _ => handle.abort(),
            }
        }
    }
}

/// Move `handle` — a detachable tool call an interrupted turn left running —
/// into the background registry, and spawn the collector that records its
/// result there.
///
/// The entry is pushed before the collector task exists, so a `task_cancel` (or
/// the background panel) sees it the moment the turn is cancelled, and a
/// cancelled entry is never overwritten by a result it no longer wants. The
/// collector is a task of its own on the runtime — not a child of the aborted
/// turn task — which is the whole point of parking: it outlives the turn, and
/// the finished entry is delivered into the conversation by the next
/// `drain_background`.
fn park_tool_call(spec: ParkSpec, handle: tokio::task::JoinHandle<TimedResult>) {
    // `Drop` can run while the runtime is shutting down, where `tokio::spawn`
    // panics ("no reactor running") and the entry would be pushed without a
    // collector. With no runtime there is nothing to park into: abort.
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        handle.abort();
        return;
    };
    let ParkSpec {
        label,
        tool_id,
        name,
        live,
        background_tasks,
        ids,
        cancel,
        shell_failure,
        background_shell_failures,
        ..
    } = spec;
    let id = ids.next();
    {
        let mut v = background_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        v.push(hrdr_tools::BackgroundTask {
            id,
            kind: hrdr_tools::BackgroundKind::Tool,
            tool_id: tool_id.clone(),
            label,
            cancel_notify: Some(Arc::clone(&cancel)),
            started_at: Some(std::time::Instant::now()),
            ..Default::default()
        });
    }
    detach_from_turn(&live, tool_id.as_deref());
    let settle = ParkedSettle {
        id,
        tool_id,
        name,
        live,
        background_tasks: Arc::clone(&background_tasks),
    };
    runtime.spawn(async move {
        // Register for cancellation BEFORE checking the entry's own state, so a
        // `task_cancel` that landed right after the push cannot be missed —
        // the same shape `run_background_command` uses.
        let notified = cancel.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let cancelled = background_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|t| t.id == id && t.cancelled);
        if cancelled {
            handle.abort();
            settle.finish(None);
            return;
        }
        let mut handle = handle;
        let outcome = tokio::select! {
            biased;
            () = &mut notified => None,
            joined = &mut handle => Some(joined),
        };
        match outcome {
            // Cancelled while running: `cancel_background_task` already marked
            // the entry, so stop the work too rather than let it finish unseen.
            None => {
                handle.abort();
                settle.finish(None);
            }
            Some(joined) => {
                crate::shell_failure_note::record_parked_shell_failure(
                    id,
                    &shell_failure,
                    &background_tasks,
                    &background_shell_failures,
                );
                settle.finish(Some(parked_outcome(joined)));
            }
        }
    });
}

/// Tell the agent's registry entry that call `tool_id` left its turn, so a later
/// call reusing the id is not mistaken for it when its end is recorded (see
/// `AgentRegistry::detach_open_tool`).
fn detach_from_turn(live: &Option<(AgentRegistry, u64)>, tool_id: Option<&str>) {
    if let (Some((live, key)), Some(id)) = (live, tool_id) {
        live.detach_open_tool(*key, id);
    }
}

/// A finished call's `(ok, result)`, split the way `finish_tool_call` splits
/// one that finished inside its turn.
fn parked_outcome(joined: Result<TimedResult, tokio::task::JoinError>) -> (bool, String) {
    match joined {
        Ok((_elapsed, Ok(text))) => (true, text),
        Ok((_elapsed, Err(e))) => (false, tool_error_text(&e)),
        Err(e) if e.is_panic() => (false, format!("Error: tool task panicked: {e}")),
        Err(e) => (false, format!("Error: tool task cancelled: {e}")),
    }
}

/// What a call moved out of its turn settles when it ends: its background
/// entry, and its transcript block through the `ToolEnd` the aborted turn could
/// not emit.
struct ParkedSettle {
    id: u64,
    tool_id: Option<String>,
    name: String,
    live: Option<(AgentRegistry, u64)>,
    background_tasks: Arc<std::sync::Mutex<Vec<hrdr_tools::BackgroundTask>>>,
}

impl ParkedSettle {
    /// Settle the call with `outcome`, or as cancelled when it is `None` — the
    /// call was stopped by a cancel (`task_cancel`). The block shows whatever
    /// the call returned even when its entry was cancelled after the work was
    /// done; only the delivery is withdrawn then, so the entry is left as the
    /// cancel marked it.
    ///
    /// The `ToolEnd` is recorded before the entry gets its result, so the
    /// delivery — which reads the result — can never reach the conversation
    /// ahead of the block's own result. It is recorded before the background
    /// lock is taken, so the jsonl write never runs under that lock.
    fn finish(self, outcome: Option<(bool, String)>) {
        let (ok, result) =
            outcome.unwrap_or_else(|| (false, format!("[background task #{} cancelled]", self.id)));
        if let (Some((live, key)), Some(tool_id)) = (&self.live, &self.tool_id) {
            live.record_parked_tool_end(
                *key,
                &AgentEvent::ToolEnd {
                    id: tool_id.clone(),
                    name: self.name,
                    result: result.clone(),
                    ok,
                },
            );
        }
        let mut v = self
            .background_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = v.iter_mut().find(|t| t.id == self.id)
            && !entry.cancelled
        {
            entry.done = true;
            entry.result = Some(result);
            entry.finished_at = Some(std::time::SystemTime::now());
        }
    }
}

/// Keep `handle` — a tool call an interrupted turn cannot detach — running, and
/// track it until it finishes.
///
/// The turn that owned the call is already gone, so nothing is left to join it.
/// Its registry entry (labelled with the bare tool name: a wait-out has no
/// richer summary to give) keeps the call visible, and the watcher spawned here
/// settles that entry and releases the agent's [`hrdr_tools::ParkWaitOuts`]
/// count. The frontend that interrupted the turn awaits the count before it
/// launches the next turn, so a `write` or `edit` that is still running never
/// overlaps the model's next request. Its result is delivered like a parked
/// call's — the abort's dangling-call repair says the result is still coming.
fn wait_out_tool_call(
    spec: ParkSpec,
    handle: tokio::task::JoinHandle<TimedResult>,
    waitouts: Arc<hrdr_tools::ParkWaitOuts>,
) {
    // Same runtime rule as `park_tool_call`: with no runtime there is nobody to
    // track or settle the call, so kill it rather than leak an entry that can
    // never finish.
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        handle.abort();
        return;
    };
    let ParkSpec {
        label,
        tool_id,
        name,
        live,
        background_tasks,
        ids,
        ..
    } = spec;
    let id = ids.next();
    {
        let mut v = background_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        v.push(hrdr_tools::BackgroundTask {
            id,
            kind: hrdr_tools::BackgroundKind::Tool,
            tool_id: tool_id.clone(),
            label,
            started_at: Some(std::time::Instant::now()),
            ..Default::default()
        });
    }
    detach_from_turn(&live, tool_id.as_deref());
    let settle = ParkedSettle {
        id,
        tool_id,
        name,
        live,
        background_tasks,
    };
    // Counted before the watcher exists, so a `wait` that follows the abort
    // cannot read zero while this call is still live.
    waitouts.begin();
    runtime.spawn(async move {
        settle.finish(Some(parked_outcome(handle.await)));
        // Last, so a frontend woken by this sees the entry already settled.
        waitouts.end();
    });
}

impl Agent {
    /// Reset the abort intent to [`hrdr_tools::ParkIntent::Kill`].
    ///
    /// Parking is a one-shot instruction for the abort that follows the
    /// frontend's store, so every turn starts kill-only: a `Park` left behind
    /// would otherwise turn a later Esc-Esc into a detach.
    fn reset_park_intent(&self) {
        self.ctx
            .park_intent
            .store(hrdr_tools::ParkIntent::Kill.as_u8(), Ordering::Release);
    }

    /// Why this agent's last completed turn ended. Reset to
    /// [`TurnEndReason::Completed`] when a turn starts, so read it after
    /// [`Agent::run`] returns `Ok`.
    pub fn last_turn_end(&self) -> TurnEndReason {
        self.last_turn_end
    }

    /// Run one user turn to completion, emitting events as it goes. `mailbox` is
    /// the agent's incoming queue; a sender can push to it mid-turn (see
    /// [`Mailbox`]). Pass a fresh [`Mailbox::new`] when there's no interactive
    /// steering.
    pub async fn run<F>(&mut self, mailbox: Arc<Mailbox>, mut on_event: F) -> Result<()>
    where
        F: FnMut(AgentEvent),
    {
        self.last_turn_end = TurnEndReason::Completed;
        // Every turn restarts the shell-failure reminder count, so each turn's
        // first failing `shell` results get the note.
        self.shell_failure_note
            .begin_turn(&self.tools, self.delegated);
        // Every turn starts kill-only: the intent is a one-shot instruction for
        // the abort that follows a frontend's store, never a standing mode.
        self.reset_park_intent();
        // Anything raised when there was no turn to carry it — the model pre-flight,
        // at construction or on a switch — is said before the turn it might explain.
        for notice in self.take_pending_notices() {
            on_event(AgentEvent::Notice(notice));
        }
        // Crons restored from a resumed session must keep firing even if the
        // resume's re-arm raced a locked agent — arming is idempotent, so a
        // cron whose scheduler is already live is simply skipped.
        hrdr_tools::arm_crons(&self.ctx);
        // A previous turn interrupted mid tool-call can leave the history ending
        // with an assistant `tool_calls` message whose results are missing —
        // strict servers reject that. Backfill stubs before the new user turn.
        repair_dangling_tool_calls_with_reason(
            Arc::make_mut(&mut self.messages),
            INTERRUPTED_TOOL_RESULT,
            Some(&self.ctx.background_tasks),
        );
        // Drain the turn opener from the mailbox — the same queue a mid-turn
        // steer lands on. A normal turn has one waiting (the caller enqueued
        // it); an opener-less turn — nothing queued — exists only to hand the
        // agent something already in its history (a `!command`'s output, a
        // landed background result), so it skips delivery and proceeds straight
        // to the loop.
        let prompt_start = self.messages.len();
        let opening = mailbox.take_oldest(|envelope| !envelope.is_peer_control());
        if let Some(opening) = opening {
            self.deliver_user_message(opening, /*opening*/ true, &mut on_event)
                .await?;
        }
        if let Some(spec) = self.resolved.acp().cloned() {
            return self.run_acp_turn(&spec, prompt_start, &mut on_event).await;
        }
        let defs = self.tools.defs();
        // The tool surface is part of the prompt on every round, so the no-usage
        // token fallback has to count it. Estimated once here, alongside the defs
        // it measures: the registry is fixed for the turn (a `/reload` builds the
        // next turn's defs afresh), and re-serializing every schema each round
        // would be pure waste.
        let tool_tokens = estimate_tokens_in_tools(&defs);
        // Allow one automatic compaction per turn when the context overflows.
        let mut overflow_compacted = false;
        // Anti-loop breaker for verbatim retries — failing (refused) or
        // succeeding-but-going-nowhere (nudged).
        let mut repeat = RepeatGuard::default();
        // At most one turn-end nudge (see below) per turn — a genuinely blocked
        // or deferring model must still be able to stop.
        let mut nudged_this_turn = false;
        // The wall-clock timer behind the mid-turn goal reminder. Starting it
        // here means a turn shorter than the timeout never nudges, and it is
        // reset only when a reminder is actually sent.
        let mut last_goal_nudge = std::time::Instant::now();
        // One soft checkpoint warning per turn at 80% of the round budget.
        let mut checkpoint_warned = false;

        let mut step = 0usize;
        while step < self.max_steps {
            // Deliver any steering messages submitted since the last request — a
            // mid-turn correction reaches the model after the current tool round.
            // A steer is the user piling on more work: reset the round budget so
            // the model gets a fresh `max_steps` of tool rounds to take it on,
            // instead of running out mid-way. `step` counts 1-based from here,
            // so the round that follows a reset reads as round 1 of the fresh
            // budget.
            if self.drain_steering(&mailbox, &mut on_event).await {
                step = 0;
            }
            step += 1;
            // Fold in any detached background sub-agent results that have landed.
            self.drain_background(&mut on_event).await;
            // A long tool-calling turn never reaches the turn-end goal nudge, so
            // remind the model on a wall-clock cadence instead: same delivery
            // channel, but the round budget is left alone. Skipped in the
            // wrap-up tail, where the wrap-up warning already speaks.
            if self.max_steps.saturating_sub(step) > WRAP_UP_WARNING_ROUNDS {
                let timeout = self
                    .goal_nudge_timeout_secs
                    .map(std::time::Duration::from_secs);
                if let Some(pending) = self.active_goal()
                    && goal_nudge_due(last_goal_nudge, std::time::Instant::now(), timeout)
                {
                    last_goal_nudge = std::time::Instant::now();
                    on_event(AgentEvent::Notice(
                        "mid-turn goal reminder sent — the goal is still active".to_string(),
                    ));
                    self.push_user_message(
                        format!(
                            "[Goal reminder while this turn is still running. This goal is not \
                             yet achieved:\n{}\nGive a two-sentence terse progress update — \
                             where you are and what is left — then keep working toward it, \
                             pause it with `goal_pause` if you are setting it aside, or clear \
                             it with `goal_clear` (with a `reason`) if you consider it already \
                             achieved or abandoned.]",
                            render_pending_goal(&pending)
                        ),
                        MessageOrigin::Nudge,
                    );
                }
            }
            // Compact before the next request if this agent manages its own
            // context and is close to filling it (a small local model reading a
            // lot of files gets there fast). The only answer to a filling context:
            // tool-output pruning used to get first shot at it and was removed,
            // because it invalidated the prompt cache each time it fired, could
            // fire repeatedly, and still ended here.
            self.maybe_self_compact(tool_tokens, &mut on_event).await;
            // Cost budget: stop before issuing another model call once the
            // session's estimated spend (incl. sub-agents) reaches the cap.
            self.budget_preflight().await?;
            // Stream one assistant turn, accumulating text + tool calls. The
            // connect is retried on transient errors and auto-compacted once on
            // a context-length overflow. Mid-stream failures are retried too
            // (history is unchanged at that point, so re-requesting is safe).
            let Drained { acc, decode } = self
                .connect_and_drain(
                    &defs,
                    RequestHistory::Canonical,
                    &mut overflow_compacted,
                    &mut on_event,
                )
                .await?;
            if let Some(warning) = hrdr_llm::take_client_warning() {
                on_event(AgentEvent::Notice(warning.render(|path| {
                    hrdr_tools::display_path(path, self.ctx.unix_style_paths)
                })));
            }
            // The sandbox's own degradation channel: a shell command that ran
            // with less OS confinement than its mode promised says so here,
            // once per agent, through the same event the frontends already
            // render. The channel is this agent's own — a sibling's degradation
            // is a sibling's news, and draining a shared queue told whichever
            // session got here first.
            if let Some(warning) = self.ctx.sandbox_notices.take() {
                on_event(AgentEvent::Notice(warning));
            }

            // Emit usage for the status bar + auto-compaction. Prefer the
            // server's reported counts; when it doesn't send any (e.g. a server
            // that ignores `stream_options.include_usage`), fall back to a rough
            // estimate so the context bar and compaction still work — an estimate
            // beats a stale/zero reading, and the overflow-retry path covers any
            // under-estimate.
            let spend = self.account_usage(&acc, tool_tokens).await;
            let reasoning_tokens = acc.usage.as_ref().and_then(|u| u.reasoning_tokens());
            self.last_prompt_tokens = Some(spend.prompt_tokens);
            self.record_usage_ledger(
                spend.prompt_tokens,
                spend.completion_tokens,
                spend.cached_prompt_tokens,
                spend.cache_creation_tokens,
                reasoning_tokens,
                spend.cost_usd,
            );
            on_event(AgentEvent::Usage {
                prompt_tokens: spend.prompt_tokens,
                completion_tokens: spend.completion_tokens,
                decode_ms: decode.as_millis().min(u32::MAX as u128) as u32,
                cached_prompt_tokens: spend.cached_prompt_tokens,
                cache_creation_tokens: spend.cache_creation_tokens,
                reasoning_tokens,
                cost_usd: spend.cost_usd,
                session_cost_usd: spend.session_cost_usd,
                cost_partial: self.session_cost_partial(),
                rate_limits: spend.rate_limits,
                quota: spend.quota,
            });

            // The reply hit the output cap — warn so a silently-truncated answer
            // or edit isn't mistaken for a complete one (raise `max_tokens` on the
            // Anthropic backend, or the model's cap otherwise). The *model* is
            // told too, on this round's last tool result (see below): it otherwise
            // resumes believing it emitted everything it meant to.
            let truncated = acc.truncated();
            if truncated {
                on_event(AgentEvent::Notice(
                    "⚠ response truncated at the output limit — it may be incomplete \
                     (raise max_tokens if this recurs)"
                        .to_string(),
                ));
            }

            let mut assistant = acc.into_message();
            ensure_assistant_has_content(&mut assistant);
            let tool_calls = assistant.tool_calls.clone().unwrap_or_default();
            // A server that isn't parsing tool calls hands the template's raw
            // markup back as ordinary text instead, with a 200 and no error to
            // catch. Say so once, with the flags that fix it — see
            // [`UNPARSED_TOOL_CALL_NOTICE`].
            if !self.tool_syntax_warned
                && tool_calls.is_empty()
                && !defs.is_empty()
                && let Some(text) = assistant.content.as_deref()
                && looks_like_unparsed_tool_call(text)
            {
                self.tool_syntax_warned = true;
                on_event(AgentEvent::Notice(UNPARSED_TOOL_CALL_NOTICE.to_string()));
            }
            Arc::make_mut(&mut self.messages).push(assistant);

            if tool_calls.is_empty() {
                // A degraded high-context model sometimes ends its turn on a
                // promise instead of doing the work — "I'll implement now",
                // zero tool calls, TODO items left dangling, and no background
                // sub-agent still doing that work. Give it exactly one chance
                // per turn to either finish the list or explicitly defer it,
                // instead of silently accepting the promise as done.
                if !nudged_this_turn && !self.has_running_subagent() {
                    // An item linked to a still-running watch is waiting, not
                    // neglected: its watch's delivery wakes the agent to it.
                    let watches = self
                        .ctx
                        .background_tasks
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let todos = self
                        .ctx
                        .todos
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let unfinished: Vec<TodoItem> = todos
                        .iter()
                        .filter(|t| {
                            t.status.as_str() != "completed"
                                && t.status.as_str() != "cancelled"
                                && !hrdr_tools::todo_is_blocked(t, &watches, &todos)
                        })
                        .cloned()
                        .collect();
                    // Waiting items are not in the list above, but they should
                    // not disappear from the model's view of the turn: name them
                    // separately, with what they wait on.
                    let waiting: Vec<&TodoItem> = todos
                        .iter()
                        .filter(|t| {
                            t.status.as_str() != "completed"
                                && t.status.as_str() != "cancelled"
                                && hrdr_tools::todo_is_blocked(t, &watches, &todos)
                        })
                        .collect();
                    if !unfinished.is_empty() {
                        nudged_this_turn = true;
                        on_event(AgentEvent::Notice(format!(
                            "turn ended with {} unfinished TODOs — nudging the model to \
                             finish or defer explicitly",
                            unfinished.len()
                        )));
                        let waiting_block = if waiting.is_empty() {
                            String::new()
                        } else {
                            let lines = waiting
                                .iter()
                                .map(|t| {
                                    // The filter above admits only blocked
                                    // items, and a blocked item has a link.
                                    let link = t.waits_on.unwrap_or_default();
                                    format!("#{} {} (waits on #{link})", t.id, t.content)
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            format!(
                                "\n\nWaiting, not unfinished — leave these blocked until what they \
                                 wait on is done:\n{lines}"
                            )
                        };
                        self.push_user_message(
                            format!(
                                "[Your turn was about to end, but these TODO items are not \
                                 finished:\n{}\nEither continue now and complete them, or \
                                 reconcile them item by item with `todo_update`, naming each \
                                 by its id: mark it `completed` (with the `evidence` you \
                                 checked) or `cancelled` — and say plainly, to the user, why \
                                 you cancelled what you cancelled.{}]",
                                render_unfinished_todos(&unfinished),
                                waiting_block
                            ),
                            MessageOrigin::Nudge,
                        );
                        continue;
                    }
                }
                // The same backstop for the standing goal: a model that ends
                // its turn with the goal still pending either keeps working
                // toward it, pauses it if it is setting it aside
                // (`goal_pause`), or clears it explicitly (achieved or
                // abandoned).
                // Not while background work is running (a long gate in a
                // background `shell`, a sub-agent): ending the turn to wait
                // for it is the right move. An interactive session wakes on
                // its delivery and reconsiders the goal then; a headless run
                // does not wait for background commands.
                if !nudged_this_turn
                    && !self.has_running_background_work()
                    && let Some(pending) = self.active_goal()
                {
                    nudged_this_turn = true;
                    on_event(AgentEvent::Notice(
                        "turn ended with the goal pending — nudging the model to \
                         continue, pause, or clear it explicitly"
                            .to_string(),
                    ));
                    self.push_user_message(
                        format!(
                            "[Your turn was about to end, but this goal is not yet \
                             achieved:\n{}\nEither continue working toward it, pause it \
                             with `goal_pause` if you are setting it aside, or clear it with \
                             `goal_clear` (with a `reason` saying plainly why) if you \
                             consider it already achieved or abandoned. A cleared goal is a \
                             resolved goal — do not just leave it standing.]",
                            render_pending_goal(&pending)
                        ),
                        MessageOrigin::Nudge,
                    );
                    continue;
                }
                // The model answered without calling a tool: the turn is over,
                // even if a steering message is pending. It has no tool result to
                // ride in on, so the frontend sends it as a turn of its own —
                // steering redirects work in progress, it doesn't extend a turn
                // the model already finished.
                self.fire_turn_end_hooks(&mut on_event).await;
                self.release_finished_subagents();
                self.age_todos();
                self.reset_park_intent();
                on_event(AgentEvent::TurnDone);
                return Ok(());
            }

            // Execute the requested tools, feeding results back. Runs of
            // consecutive concurrency-safe calls (reads/searches/fetches, and
            // `task` sub-agents) execute concurrently; a file-mutating call is a
            // barrier, run alone — so a read after a write still observes the
            // write, and results always land in call order.
            let mut idx = 0;
            while idx < tool_calls.len() {
                let concurrent = self.tools.is_concurrent(&tool_calls[idx].function.name);
                let mut end = idx + 1;
                while concurrent
                    && end < tool_calls.len()
                    && self.tools.is_concurrent(&tool_calls[end].function.name)
                {
                    end += 1;
                }
                let batch = &tool_calls[idx..end];
                idx = end;

                // One path for both: a read-only run executes concurrently, a
                // lone mutating call is a one-element batch. The refusal check,
                // arg parse, streamed output, and in-order results all live in
                // `run_tool_batch`.
                self.run_tool_batch(batch, &mut repeat, &mut on_event).await;
            }

            // A truncated reply is the one thing the model cannot notice itself:
            // it was cut off, so whatever it meant to emit after this point never
            // reached us, and next round it reads its own message as complete.
            // Ride this round's last tool result — the same channel as the budget
            // notes below — so it re-issues what is missing instead of assuming it
            // ran. Before the History snapshot, so a resume sees the note too.
            //
            // A truncated reply with *no* tool calls has no result to ride on and
            // ends the turn where it stands; that case is left to the user-facing
            // Notice above, since there is no next round to correct.
            if truncated
                && let Some(last) = Arc::make_mut(&mut self.messages).last_mut()
                && let Some(content) = &mut last.content
            {
                content.push_str(
                    "\n\n[note: your reply was cut off at the output limit — anything you \
                     intended after this point, including further tool calls, was lost and \
                     never ran. Re-issue what is missing rather than assuming it happened, and \
                     keep the next reply shorter.]",
                );
            }

            // Mid-turn durability: every result of this round is committed, so
            // hand the frontend a history snapshot to persist. A crash from
            // here on loses at most the next round.
            on_event(AgentEvent::History(Arc::clone(&self.messages)));

            // 80% of the budget: one soft warning, early enough that the model
            // can still commit what's done and sequence what's left. Rides the
            // last tool result of the round, exactly like the wrap-up note below
            // — the model reads it with that round's results.
            let used = step;
            if !checkpoint_warned
                && checkpoint_warning_round(self.max_steps) == Some(used)
                && let Some(last) = Arc::make_mut(&mut self.messages).last_mut()
                && let Some(content) = &mut last.content
            {
                checkpoint_warned = true;
                content.push_str(&format!(
                    "\n\n[note: you've used {used} of {max} tool rounds this turn — checkpoint \
                     your work (commit what's done) and sequence what remains; the turn ends \
                     at {max} unless a new user message resets the count]",
                    max = self.max_steps
                ));
            }

            // Near the budget: tell the model so it wraps up instead of
            // getting cut off mid-plan.
            let remaining = self.max_steps - step;
            if remaining == WRAP_UP_WARNING_ROUNDS
                && let Some(last) = Arc::make_mut(&mut self.messages).last_mut()
                && let Some(content) = &mut last.content
            {
                content.push_str(&format!(
                    "\n\n[note: only {remaining} tool rounds remain this turn — finish up \
                     and summarize]"
                ));
            }
        }

        // Budget exhausted: instead of failing the turn, run one final round
        // with no tools so the model must answer in text.
        self.last_turn_end = TurnEndReason::MaxSteps;
        on_event(AgentEvent::Notice(format!(
            "tool-round limit reached ({}) — asking the model to wrap up",
            self.max_steps
        )));
        self.push_user_message(
            WRAP_UP_PROMPT,
            // The harness speaking, not the user: compaction must not count it
            // as a turn when it picks the verbatim tail.
            MessageOrigin::Nudge,
        );
        // The push is a user turn the round's snapshot (emitted at the top of
        // the loop) does not cover — snapshot it now so a failure in the
        // wrap-up round below cannot leave agent history and the persisted
        // transcript diverging. Idempotent when the round succeeds.
        on_event(AgentEvent::History(Arc::clone(&self.messages)));
        // No `tools` are sent for this round (the model must answer in text),
        // but the turn's history is full of tool_use/tool_result blocks from
        // the rounds that already ran — the native Anthropic backend 400s any
        // request carrying those without a `tools` definition. Each connection
        // attempt builds a fresh protocol-free request view while canonical
        // history stays in `self.messages`, so overflow recovery compacts the
        // canonical history and the retry flattens that smaller result.
        self.budget_preflight().await?;
        let Drained { acc, decode } = self
            .connect_and_drain(
                &[],
                RequestHistory::ProtocolFree,
                &mut overflow_compacted,
                &mut on_event,
            )
            .await?;
        // No `tools` went out on this round (see above), so none are in the
        // prompt to account for.
        let spend = self.account_usage(&acc, 0).await;
        let reasoning_tokens = acc
            .usage
            .as_ref()
            .and_then(|usage| usage.reasoning_tokens());
        self.record_usage_ledger(
            spend.prompt_tokens,
            spend.completion_tokens,
            spend.cached_prompt_tokens,
            spend.cache_creation_tokens,
            reasoning_tokens,
            spend.cost_usd,
        );
        on_event(AgentEvent::Usage {
            prompt_tokens: spend.prompt_tokens,
            completion_tokens: spend.completion_tokens,
            decode_ms: decode.as_millis().min(u32::MAX as u128) as u32,
            cached_prompt_tokens: spend.cached_prompt_tokens,
            cache_creation_tokens: spend.cache_creation_tokens,
            reasoning_tokens,
            cost_usd: spend.cost_usd,
            session_cost_usd: spend.session_cost_usd,
            cost_partial: self.session_cost_partial(),
            rate_limits: spend.rate_limits,
            quota: spend.quota,
        });
        let mut wrap_up_reply = acc.into_message();
        ensure_assistant_has_content(&mut wrap_up_reply);
        Arc::make_mut(&mut self.messages).push(wrap_up_reply);
        self.fire_turn_end_hooks(&mut on_event).await;
        self.release_finished_subagents();
        self.age_todos();
        self.reset_park_intent();
        on_event(AgentEvent::TurnDone);
        Ok(())
    }

    /// Lazily spawn (or reuse) the live ACP session for `spec` and `self.ctx.cwd`.
    /// When only the requested model ID changed on the same ACP provider, calls
    /// `session/set_model` on the existing session instead of recreating it.
    /// When a persisted ACP session binding is pending for `spec.name`, tries
    /// `session/resume` (preferred) or `session/load` before falling back to
    /// `session/new`.
    async fn ensure_acp_session<F>(
        &mut self,
        spec: &acp::AcpServerSpec,
        on_event: &mut F,
    ) -> Result<(Arc<acp::AcpClient>, String)>
    where
        F: FnMut(AgentEvent),
    {
        let requested_model = self.resolved.reference().model().to_string();
        if let Some(session) = self.acp_session.as_mut()
            && session.spec == *spec
            && session.cwd == self.ctx.cwd
        {
            if requested_model != DEFAULT_MODEL
                && session.model_id.as_deref() != Some(requested_model.as_str())
            {
                if let Err(err) = session
                    .client
                    .session_set_model(&session.session_id, &requested_model)
                    .await
                {
                    self.acp_session = None;
                    return Err(err.into());
                }
                session.model_id = Some(requested_model);
            }
            return Ok((Arc::clone(&session.client), session.session_id.clone()));
        }

        // Different provider spec or cwd: tear down any prior session before
        // starting a new one.
        self.acp_session = None;
        let client = match self.acp_client_override.take() {
            Some(injected) => injected,
            None => Arc::new(acp::AcpClient::spawn(
                spec,
                &self.ctx.cwd,
                self.sandbox_mode,
            )?),
        };
        let init = client.initialize().await?;
        // The reply lands in the connection's quota snapshot; the session does
        // not wait for it. Sent only when the agent advertised `quota`.
        client.request_quota_status().await?;

        let mut mcp_servers = Vec::new();
        let mcp_bridge = if init.supports_http_mcp() {
            match acp::mcp_bridge::AcpMcpBridge::start(&self.tools, self.ctx.clone()).await {
                Ok(Some(bridge)) => {
                    mcp_servers.push(bridge.acp_server_entry());
                    Some(bridge)
                }
                Ok(None) => None,
                Err(err) => {
                    on_event(AgentEvent::Notice(format!(
                        "ACP hrdr MCP bridge failed to start ({err}); continuing without bridged hrdr tools"
                    )));
                    None
                }
            }
        } else {
            None
        };
        for entry in acp::mcp_bridge::forward_user_mcp_servers(
            &self.mcp_configs,
            init.supports_http_mcp(),
            init.supports_sse_mcp(),
        ) {
            if mcp_bridge.is_some()
                && entry.get("name").and_then(serde_json::Value::as_str) == Some("hrdr")
            {
                continue;
            }
            mcp_servers.push(entry);
        }
        let session_new_meta = if init.supports_antigravity_system_prompt_append() {
            mcp_bridge.as_ref().map(|bridge| {
                serde_json::json!({
                    "antigravity": {
                        "systemPrompt": {
                            "append": bridge.system_prompt_append_hint(),
                        }
                    }
                })
            })
        } else {
            None
        };

        let resumed = match self.pending_acp_resume.take() {
            Some(saved) if saved.provider == spec.name => {
                if init.supports_resume_session() {
                    match client
                        .session_resume_with_mcp(
                            &saved.session_id,
                            &self.ctx.cwd,
                            mcp_servers.clone(),
                        )
                        .await
                    {
                        Ok(loaded) => {
                            let tier = loaded.acp_tier();
                            Some((
                                saved.session_id,
                                loaded.models,
                                loaded.modes,
                                tier,
                                saved.reported_cost,
                            ))
                        }
                        Err(acp::AcpError::Rpc(err)) => {
                            on_event(AgentEvent::Notice(format!(
                                "ACP session/resume failed for `{}` ({err}); starting a fresh session",
                                saved.session_id
                            )));
                            None
                        }
                        Err(err) => {
                            self.pending_acp_resume = Some(saved);
                            return Err(err.into());
                        }
                    }
                } else if init.supports_load_session() {
                    match client
                        .session_load_with_mcp(
                            &saved.session_id,
                            &self.ctx.cwd,
                            mcp_servers.clone(),
                        )
                        .await
                    {
                        Ok(loaded) => {
                            let tier = loaded.acp_tier();
                            Some((
                                saved.session_id,
                                loaded.models,
                                loaded.modes,
                                tier,
                                saved.reported_cost,
                            ))
                        }
                        Err(acp::AcpError::Rpc(err)) => {
                            on_event(AgentEvent::Notice(format!(
                                "ACP session/load failed for `{}` ({err}); starting a fresh session",
                                saved.session_id
                            )));
                            None
                        }
                        Err(err) => {
                            self.pending_acp_resume = Some(saved);
                            return Err(err.into());
                        }
                    }
                } else {
                    None
                }
            }
            Some(_) | None => None,
        };

        // A reattached session counts on from the cost saved with its binding.
        let (session_id, models, modes, tier, reported_cost) = match resumed {
            Some(resumed) => resumed,
            None => {
                let created = client
                    .session_new_with_options(&self.ctx.cwd, mcp_servers, session_new_meta)
                    .await?;
                let tier = created.acp_tier();
                (
                    created.session_id,
                    created.models,
                    created.modes,
                    tier,
                    std::collections::BTreeMap::new(),
                )
            }
        };

        let mut model_id = models
            .as_ref()
            .and_then(|models| models.current_model_id.clone());
        if requested_model != DEFAULT_MODEL && model_id.as_deref() != Some(requested_model.as_str())
        {
            client
                .session_set_model(&session_id, &requested_model)
                .await?;
            model_id = Some(requested_model);
        }
        self.acp_session = Some(acp::session::AcpSession {
            spec: spec.clone(),
            cwd: self.ctx.cwd.clone(),
            client: Arc::clone(&client),
            session_id: session_id.clone(),
            model_id,
            modes,
            tier,
            available_commands: Vec::new(),
            cost: Arc::new(std::sync::Mutex::new(acp::cost::AcpCostTracker::seeded(
                reported_cost,
            ))),
            _mcp_bridge: mcp_bridge,
        });
        Ok((client, session_id))
    }

    /// Execute one turn against an ACP-backed provider, mapping streaming
    /// `session/update` notifications and `session/request_permission` callbacks
    /// onto `hrdr`'s standard [`AgentEvent`] and [`hrdr_tools::AskQueue`] seams.
    async fn run_acp_turn<F>(
        &mut self,
        spec: &acp::AcpServerSpec,
        prompt_start: usize,
        on_event: &mut F,
    ) -> Result<()>
    where
        F: FnMut(AgentEvent),
    {
        struct AcpToolState {
            id: String,
            name: String,
            started: bool,
            ended: bool,
        }

        let prompt_blocks = if prompt_start < self.messages.len() {
            acp::session::messages_to_acp_blocks(&self.messages[prompt_start..])
        } else if let Some(last) = self.messages.last().filter(|m| m.role == Role::User) {
            acp::session::messages_to_acp_blocks(std::slice::from_ref(last))
        } else {
            Vec::new()
        };
        if prompt_blocks.is_empty() {
            self.fire_turn_end_hooks(on_event).await;
            self.release_finished_subagents();
            self.age_todos();
            self.reset_park_intent();
            on_event(AgentEvent::TurnDone);
            return Ok(());
        }

        // A metered agent's cost is real spend on the shared counter, so the
        // session's cap stops it like any priced call. A subscription's cost
        // is never counted, so the cap does not apply to it.
        if spec.billing == acp::AcpBilling::Metered {
            self.budget_cap_check()?;
        }

        let (client, session_id) = self.ensure_acp_session(spec, on_event).await?;
        let auto_approve = self.sandbox_mode == hrdr_tools::SandboxMode::None;
        let ask_queue = self.ctx.ask.clone();
        let todos_arc = Arc::clone(&self.ctx.todos);

        let mut cancel_guard = acp::session::AcpCancelGuard {
            client: Arc::clone(&client),
            session_id: session_id.clone(),
            completed: false,
        };

        let mut assistant_text = String::new();
        let mut assistant_reasoning = String::new();
        let mut tool_states: Vec<AcpToolState> = Vec::new();
        let mut first_payload: Option<std::time::Instant> = None;
        let mut latest_context_window: Option<u32> = None;
        let mut latest_used_tokens: Option<u32> = None;
        let mut latest_turn_usage: Option<acp::AcpUsage> = None;
        let mut turn_cost = acp::cost::AcpTurnCost::new(
            self.acp_session
                .as_ref()
                .map(|session| Arc::clone(&session.cost))
                .unwrap_or_default(),
            Arc::clone(&self.cost_total),
            spec.billing,
            self.provider_name().to_string(),
            self.model_ref().model().to_string(),
        );
        let mut latest_mode_id: Option<String> = None;
        let mut latest_available_commands: Option<Vec<acp::AcpCommandInfo>> = None;

        let prompt_result = client
            .session_prompt(
                &session_id,
                prompt_blocks,
                |notification| match notification.update {
                    acp::SessionUpdate::AgentMessageChunk {
                        content: acp::ContentBlock::Text { text },
                    } => {
                        if !text.is_empty() {
                            first_payload.get_or_insert_with(std::time::Instant::now);
                            assistant_text.push_str(&text);
                            on_event(AgentEvent::Text(text));
                        }
                    }
                    acp::SessionUpdate::AgentThoughtChunk {
                        content: acp::ContentBlock::Text { text },
                    } => {
                        if !text.is_empty() {
                            first_payload.get_or_insert_with(std::time::Instant::now);
                            assistant_reasoning.push_str(&text);
                            on_event(AgentEvent::Reasoning(text));
                        }
                    }
                    acp::SessionUpdate::ToolCall {
                        tool_call_id,
                        title,
                        kind,
                        status,
                        raw_input,
                        locations,
                    } => {
                        first_payload.get_or_insert_with(std::time::Instant::now);
                        let name = title
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| kind.filter(|s| !s.trim().is_empty()))
                            .unwrap_or_else(|| "tool".to_string());
                        let mut args = raw_input
                            .filter(|v| !v.is_null())
                            .map(|v| match v {
                                serde_json::Value::String(s) => s,
                                other => other.to_string(),
                            })
                            .unwrap_or_default();
                        if args.trim().is_empty() {
                            args = acp::session::format_acp_locations(&locations);
                        }

                        let state = if let Some(existing) =
                            tool_states.iter_mut().find(|t| t.id == tool_call_id)
                        {
                            existing.name = name.clone();
                            existing
                        } else {
                            tool_states.push(AcpToolState {
                                id: tool_call_id.clone(),
                                name: name.clone(),
                                started: false,
                                ended: false,
                            });
                            tool_states.last_mut().expect("just pushed")
                        };

                        if !state.started {
                            state.started = true;
                            on_event(AgentEvent::ToolStart {
                                id: tool_call_id.clone(),
                                name: state.name.clone(),
                                args,
                            });
                        }
                        if matches!(
                            status.as_deref(),
                            Some("completed" | "failed" | "error" | "cancelled")
                        ) && !state.ended
                        {
                            state.ended = true;
                            on_event(AgentEvent::ToolEnd {
                                id: tool_call_id,
                                name: state.name.clone(),
                                result: String::new(),
                                ok: matches!(status.as_deref(), Some("completed")),
                            });
                        }
                    }
                    acp::SessionUpdate::ToolCallUpdate {
                        tool_call_id,
                        title,
                        status,
                        raw_output,
                        content,
                        locations,
                    } => {
                        first_payload.get_or_insert_with(std::time::Instant::now);
                        let state = if let Some(existing) =
                            tool_states.iter_mut().find(|t| t.id == tool_call_id)
                        {
                            if let Some(t) = title.filter(|s| !s.trim().is_empty()) {
                                existing.name = t;
                            }
                            existing
                        } else {
                            let name = title
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or_else(|| "tool".to_string());
                            tool_states.push(AcpToolState {
                                id: tool_call_id.clone(),
                                name,
                                started: false,
                                ended: false,
                            });
                            tool_states.last_mut().expect("just pushed")
                        };

                        if !state.started {
                            state.started = true;
                            on_event(AgentEvent::ToolStart {
                                id: tool_call_id.clone(),
                                name: state.name.clone(),
                                args: acp::session::format_acp_locations(&locations),
                            });
                        }

                        let output = acp::session::format_acp_tool_output(
                            raw_output.as_ref(),
                            content.as_ref(),
                        );
                        if matches!(
                            status.as_deref(),
                            Some("completed" | "failed" | "error" | "cancelled")
                        ) {
                            if !state.ended {
                                state.ended = true;
                                on_event(AgentEvent::ToolEnd {
                                    id: tool_call_id,
                                    name: state.name.clone(),
                                    result: output,
                                    ok: matches!(status.as_deref(), Some("completed")),
                                });
                            }
                        } else if !output.is_empty() && !state.ended {
                            on_event(AgentEvent::ToolOutput {
                                id: tool_call_id,
                                chunk: output,
                            });
                        }
                    }
                    update @ acp::SessionUpdate::UsageUpdate { used, size, .. } => {
                        if let Some(sz) = size
                            && sz > 0
                        {
                            latest_context_window = Some(sz.min(u32::MAX as u64) as u32);
                        }
                        if let Some(u) = used {
                            latest_used_tokens = Some(u.min(u32::MAX as u64) as u32);
                        }
                        if let Some(turn_usage) = update.usage_update_turn_usage() {
                            latest_turn_usage = Some(turn_usage);
                        }
                        if let acp::SessionUpdate::UsageUpdate {
                            cost: Some(cost), ..
                        } = update
                        {
                            turn_cost.report(&cost);
                        }
                    }
                    acp::SessionUpdate::Plan { entries } => {
                        let todos = acp::session::acp_plan_entries_to_todos(&entries);
                        {
                            let mut guard = todos_arc
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            *guard = todos.clone();
                        }
                        on_event(AgentEvent::TodoUpdated(todos));
                    }
                    acp::SessionUpdate::CurrentModeUpdate { current_mode_id } => {
                        if !current_mode_id.trim().is_empty() {
                            latest_mode_id = Some(current_mode_id);
                        }
                    }
                    acp::SessionUpdate::AvailableCommandsUpdate { available_commands } => {
                        latest_available_commands = Some(available_commands);
                    }
                    acp::SessionUpdate::AgentMessageChunk { .. }
                    | acp::SessionUpdate::AgentThoughtChunk { .. }
                    | acp::SessionUpdate::Unknown => {}
                },
                |params| {
                    let ask = ask_queue.clone();
                    acp::session::resolve_acp_permission(params, auto_approve, ask)
                },
            )
            .await;

        cancel_guard.completed = true;
        // The turn's cost was charged as it was reported; whatever the outcome,
        // it is recorded below. A metered turn that succeeded, or streamed any
        // text, thought or tool call, without reporting a USD cost ran
        // uncounted, so the session total is only a floor from here on. One
        // that failed before streaming anything spent nothing.
        let cost_usd = turn_cost.settle();
        let did_work = prompt_result.is_ok() || first_payload.is_some();
        if spec.billing == acp::AcpBilling::Metered && cost_usd.is_none() && did_work {
            self.cost_partial
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        // A spent quota (`-32003`) is the agent's answer, not a broken
        // transport: the session and its quota snapshot stay for the next turn,
        // so the turn's session state is applied and its tools settled before
        // the error is returned.
        let quota_exceeded = match &prompt_result {
            Err(acp::AcpError::Rpc(rpc)) => acp::quota::quota_exceeded(rpc).map(|data| {
                let pools = client.quota_snapshot().map(|s| s.pools).unwrap_or_default();
                acp::quota::describe_quota_exceeded(&rpc.message, &data, &pools)
            }),
            _ => None,
        };
        let result = match (prompt_result, quota_exceeded) {
            (Ok(res), _) => Ok(res),
            (Err(_), Some(message)) => Err(message),
            (Err(err), None) => {
                // Drop a broken ACP transport/subprocess so the next turn
                // starts fresh instead of reusing a dead handle.
                self.acp_session = None;
                self.record_failed_acp_turn_cost(cost_usd, on_event);
                return Err(err.into());
            }
        };

        if let Some(session) = self.acp_session.as_mut() {
            if let Some(mode_id) = latest_mode_id {
                match &mut session.modes {
                    Some(modes) => modes.current_mode_id = Some(mode_id),
                    None => {
                        session.modes = Some(acp::SessionModeState {
                            current_mode_id: Some(mode_id),
                            available_modes: Vec::new(),
                        });
                    }
                }
            }
            if let Some(commands) = latest_available_commands {
                session.available_commands = commands;
            }
        }

        // Ensure every started tool call is settled so UIs never leave a
        // spinner running after the turn completes (or fails on its quota).
        for state in tool_states {
            if state.started && !state.ended {
                on_event(AgentEvent::ToolEnd {
                    id: state.id,
                    name: state.name,
                    result: String::new(),
                    ok: result.is_ok(),
                });
            }
        }

        if let Some(window) = latest_context_window {
            self.set_context_window(Some(window));
        }

        let result = match result {
            Ok(result) => result,
            Err(quota_exceeded) => {
                self.record_failed_acp_turn_cost(cost_usd, on_event);
                bail!(quota_exceeded)
            }
        };

        let usage = result.usage.or(latest_turn_usage);
        let prompt_tokens = usage
            .as_ref()
            .filter(|u| u.input_tokens > 0)
            .map(|u| u.input_tokens.min(u32::MAX as u64) as u32)
            .or(latest_used_tokens)
            .unwrap_or(0);
        let completion_tokens = usage
            .as_ref()
            .map(|u| u.output_tokens.min(u32::MAX as u64) as u32)
            .unwrap_or(0);
        let cached_prompt_tokens = usage
            .as_ref()
            .filter(|u| u.cached_read_tokens > 0)
            .map(|u| u.cached_read_tokens.min(u32::MAX as u64) as u32);
        let cache_creation_tokens = usage
            .as_ref()
            .filter(|u| u.cached_write_tokens > 0)
            .map(|u| u.cached_write_tokens.min(u32::MAX as u64) as u32);
        let reasoning_tokens = usage
            .as_ref()
            .filter(|u| u.thought_tokens > 0)
            .map(|u| u.thought_tokens.min(u32::MAX as u64) as u32);
        let decode_ms = first_payload
            .map(|t| t.elapsed().as_millis().min(u32::MAX as u128) as u32)
            .unwrap_or(0);
        let session_cost = self.session_cost();

        self.last_prompt_tokens = Some(prompt_tokens);
        self.record_usage_ledger(
            prompt_tokens,
            completion_tokens,
            cached_prompt_tokens,
            cache_creation_tokens,
            reasoning_tokens,
            cost_usd,
        );
        on_event(AgentEvent::Usage {
            prompt_tokens,
            completion_tokens,
            decode_ms,
            cached_prompt_tokens,
            cache_creation_tokens,
            reasoning_tokens,
            cost_usd,
            session_cost_usd: (session_cost > 0.0).then_some(session_cost),
            cost_partial: self.session_cost_partial(),
            rate_limits: None,
            quota: None,
        });

        let mut assistant = ChatMessage::assistant(assistant_text);
        if !assistant_reasoning.is_empty() {
            assistant.reasoning_content = Some(assistant_reasoning);
        }
        ensure_assistant_has_content(&mut assistant);
        Arc::make_mut(&mut self.messages).push(assistant);
        on_event(AgentEvent::History(Arc::clone(&self.messages)));

        self.fire_turn_end_hooks(on_event).await;
        self.release_finished_subagents();
        self.age_todos();
        self.reset_park_intent();
        on_event(AgentEvent::TurnDone);
        Ok(())
    }

    /// Record the cost a failed ACP turn's agent reported before it failed
    /// (`cost_usd`, already charged to the session counter): a ledger entry and
    /// a `Usage` event with no tokens, so the agent's own cost counts it too.
    fn record_failed_acp_turn_cost<F>(&self, cost_usd: Option<f64>, on_event: &mut F)
    where
        F: FnMut(AgentEvent),
    {
        let Some(cost_usd) = cost_usd else {
            return;
        };
        self.record_usage_ledger(0, 0, None, None, None, Some(cost_usd));
        let session_cost = self.session_cost();
        on_event(AgentEvent::Usage {
            prompt_tokens: 0,
            completion_tokens: 0,
            decode_ms: 0,
            cached_prompt_tokens: None,
            cache_creation_tokens: None,
            reasoning_tokens: None,
            cost_usd: Some(cost_usd),
            session_cost_usd: (session_cost > 0.0).then_some(session_cost),
            cost_partial: self.session_cost_partial(),
            rate_limits: None,
            quota: None,
        });
    }

    /// Record one completed model call's token and cost delta into the local
    /// per-provider usage ledger. Calls with no tokens and no cost are
    /// skipped.
    pub(crate) fn record_usage_ledger(
        &self,
        prompt_tokens: u32,
        completion_tokens: u32,
        cached_prompt_tokens: Option<u32>,
        cache_creation_tokens: Option<u32>,
        reasoning_tokens: Option<u32>,
        cost_usd: Option<f64>,
    ) {
        let input_tokens = u64::from(prompt_tokens);
        let output_tokens = u64::from(completion_tokens);
        let cache_read_tokens = u64::from(cached_prompt_tokens.unwrap_or(0));
        let cache_write_tokens = u64::from(cache_creation_tokens.unwrap_or(0));
        let reasoning_tokens = u64::from(reasoning_tokens.unwrap_or(0));
        let cost_usd = cost_usd.filter(|c| c.is_finite() && *c > 0.0);
        if input_tokens == 0
            && output_tokens == 0
            && cache_read_tokens == 0
            && cache_write_tokens == 0
            && reasoning_tokens == 0
            && cost_usd.is_none()
        {
            return;
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let entry = crate::UsageLedgerEntry {
            ts,
            provider: self.provider_name().to_string(),
            model: self.model_ref().model().to_string(),
            cost_usd: cost_usd.unwrap_or(0.0),
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            reasoning_tokens,
        };
        crate::record_usage_ledger_entry(&entry);
    }

    /// Deliver one queued envelope into the turn: a verified peer send is framed
    /// for its trust scenario (never the external untrusted wrapper) and recorded
    /// as peer provenance, with no human prompt processing; a background report
    /// is context recorded as tool provenance,
    /// with no hook, recall or [`AgentEvent::Steered`]; a user message is
    /// (opening only) run through the `user_prompt` hook, then emitted as
    /// [`AgentEvent::Steered`] carrying the display form and pushed — with its
    /// history provenance — into history.
    ///
    /// The single path a queued message takes to reach the model, whether it
    /// opens a turn or steers one already in flight — so a normal message and a
    /// steering message are the same thing (a queued message), differing only in
    /// *when* they are drained. Both announce themselves with `Steered`, so every
    /// user turn is in the event stream.
    ///
    /// Returns `Err` (typed [`UserPromptHookBlocked`]) only when a `user_prompt`
    /// hook blocks the turn (opening only); a mid-turn steer never runs the hook,
    /// so it never blocks.
    pub(crate) async fn deliver_user_message<F: FnMut(AgentEvent)>(
        &mut self,
        envelope: Envelope,
        opening: bool,
        on_event: &mut F,
    ) -> Result<()> {
        if envelope.is_peer_control() {
            return Ok(());
        }
        let Envelope {
            from,
            body: msg,
            content_type,
            peer_attachments,
        } = envelope;
        // Routing is explicit for every origin rather than "peer vs everything
        // else": a background report or a harness nudge is not the user speaking.
        // Taking the user path below would give either `user_prompt` hooks,
        // memory recall and a human-looking `Steered` row it must not have.
        match &from {
            Origin::Peer(sender, kind) => {
                let text = PeerMessage {
                    sender: sender.clone(),
                    body: msg.sent,
                    content_type: content_type
                        .unwrap_or_else(|| crate::messaging::DEFAULT_CONTENT_TYPE.to_string()),
                    attachments: peer_attachments,
                }
                .framed_for(*kind);
                on_event(AgentEvent::PeerDelivered {
                    sender: sender.clone(),
                    text: text.clone(),
                });
                self.push_user_message(text, MessageOrigin::Peer);
                return Ok(());
            }
            // A report is context, not a turn, and a harness note (`/goal
            // <text>`'s) is the harness speaking: no hook, no recall, no
            // `Steered` row — exactly what a direct push with that provenance
            // does.
            Origin::Tool(_) | Origin::System => {
                self.push_user_message(msg.sent, from.message_origin());
                return Ok(());
            }
            Origin::User | Origin::Orchestrator => {}
        }
        let mut sent = msg.sent;
        // The user's original text, before any hook/recall augmentation — recall
        // keys on what the user actually typed, not the expanded form.
        let query = sent.clone();
        // `user_prompt` hooks see the message before the turn starts: a block
        // (exit 2, or fail-closed on timeout / spawn failure / crash) fails
        // the turn before anything enters history; hook stdout rides along as
        // extra context for the model (the frontend still displays only what
        // the user typed). This fires for the turn opener, not for a mid-turn
        // steer — preserving today's behavior.
        if opening
            && !sent.trim().is_empty()
            && self.has_event_hooks(hrdr_tools::HookEvent::UserPrompt)
        {
            let payload = serde_json::json!({
                "event": "user_prompt",
                "prompt": sent,
                "cwd": self.ctx.cwd.display().to_string(),
                "model": self.client.model,
            });
            let out = hrdr_tools::run_event_hooks(
                &self.event_hooks,
                hrdr_tools::HookEvent::UserPrompt,
                None,
                &payload,
                &self.ctx.cwd,
            )
            .await;
            for note in out.notes {
                on_event(AgentEvent::Notice(note));
            }
            if let Some(reason) = out.block {
                return Err(UserPromptHookBlocked { reason }.into());
            }
            if !out.context.is_empty() {
                sent.push_str("\n\n[hook context]\n");
                sent.push_str(&out.context.join("\n"));
            }
        }
        // Relevance recall (opening only, same shape as the hook context above):
        // surface the full text of the memories most relevant to the user's
        // original message into the model-facing `sent`, so it has the facts, not
        // just the always-loaded pointer index. Keyed on `query` (what the user
        // typed), never the hook-augmented text. `recall` is sync `std::fs` over
        // small files and best-effort — safe to call here without `spawn_blocking`.
        // The transcript/`Steered` display stays `msg.display`; a mid-turn steer
        // never recalls (guarded on `opening`, exactly like the hook).
        if opening
            && !query.trim().is_empty()
            && let Some(block) = hrdr_tools::memory::recall(
                self.ctx.memory_project.as_deref(),
                self.ctx.memory_global.as_deref(),
                &query,
                MEMORY_RECALL_BUDGET,
            )
        {
            sent.push_str("\n\n");
            sent.push_str(&block);
        }
        // The model reads the expanded (`sent`) form; the transcript shows what was
        // typed (`display`). The origin marker records WHO sent a message, not when
        // it arrived.
        on_event(AgentEvent::Steered(msg.display));
        self.push_user_message_with(sent, from.message_origin(), msg.attachments);
        Ok(())
    }

    /// Emit the `ToolEnd` event and push the tool-result message for a
    /// completed call (shared by the sequential and concurrent paths). Feeds
    /// the repeat breaker, appending its nudge to a repeated call — failing or
    /// succeeding.
    fn finish_tool_call<F: FnMut(AgentEvent)>(
        &mut self,
        call: &hrdr_llm::ToolCall,
        elapsed: std::time::Duration,
        result: Result<String>,
        shell_failure: bool,
        repeat: &mut RepeatGuard,
        on_event: &mut F,
    ) {
        let (ok, mut body) = match result {
            Ok(s) => (true, s),
            Err(e) => (false, tool_error_text(&e)),
        };
        let repeatable = self.tools.is_repeatable(&call.function.name);
        if let Some(nudge) = repeat.record(
            &call.function.name,
            &call.function.arguments,
            ok,
            repeatable,
        ) {
            body.push_str(&nudge);
        }
        // Record the call's wall-clock cost for the MODEL, appended after
        // (outside) any untrusted-content wrapper the tool added — trusted
        // harness metadata, present on failures too. Kept out of the ToolEnd
        // display event below: `(took 0ms)` on every instant tool is just noise
        // in the transcript, and the model is what asked for the timing.
        //
        // The mutation result is handed to the model in full: the diff is how
        // it verifies its own edit landed as intended and repairs what it did
        // wrong.
        let shell_note = self
            .shell_failure_note
            .on_tool_result(&call.function.name, shell_failure)
            .unwrap_or_default();
        let recorded = format!("{body}{shell_note}\n\n(took {})", format_duration(elapsed));
        on_event(AgentEvent::ToolEnd {
            id: call.id.clone(),
            name: call.function.name.clone(),
            result: body, // moved, not cloned
            ok,
        });
        // A todo tool changed the shared list; emit the whole new list so every
        // listener — including this agent's own event log — records the update.
        if matches!(call.function.name.as_str(), "todo_create" | "todo_update") {
            let todos = self
                .ctx
                .todos
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            on_event(AgentEvent::TodoUpdated(todos));
        }
        Arc::make_mut(&mut self.messages).push(ChatMessage::tool_result(call.id.clone(), recorded));
    }

    /// Run a batch of tool calls, forwarding each call's streamed output as
    /// `ToolOutput` events (attributed by call id) while they run. A read-only
    /// run executes concurrently; a lone mutating call is a one-element batch.
    /// Results are emitted and recorded in call order.
    ///
    /// Each call runs as its own spawned task — so CPU-bound tools run in
    /// parallel across workers instead of serializing inside this turn task —
    /// and is joined through a [`ToolBatchGuard`], which owns two behaviors:
    ///
    /// - **Panic containment**: a panicking tool no longer unwinds this task,
    ///   because `spawn` captures the panic into the handle. It is resumed
    ///   after the join (see the body) so the turn task's `catch_unwind` still
    ///   records the `panicked` outcome and closes the open tool calls.
    /// - **Cancellation**: on a cancelled turn the guard's `Drop` aborts every
    ///   in-flight handle, dropping the tool futures (and killing shell
    ///   children via `kill_on_drop`) instead of silently detaching them.
    async fn run_tool_batch<F: FnMut(AgentEvent)>(
        &mut self,
        batch: &[hrdr_llm::ToolCall],
        repeat: &mut RepeatGuard,
        on_event: &mut F,
    ) {
        // One shared (id, chunk) channel; each call gets a private sink whose
        // chunks a forwarder task tags with the call id.
        //
        // Both channels are bounded — this is advisory live-progress output,
        // not the tool result, so a producer that outruns the UI consumer
        // (e.g. a shell command emitting millions of lines) must never queue
        // unboundedly. UI_STREAM_CAP buffers a normal burst; past that,
        // `ctx.emit`'s `try_send` (see `ToolContext::emit`) drops lines
        // rather than blocking the tool, and the forwarder below does the
        // same into `shared_tx` — dropping at either stage just means the UI
        // sees gaps in the live stream, never the model or the tool result.
        let (shared_tx, mut shared_rx) =
            tokio::sync::mpsc::channel::<(String, String)>(UI_STREAM_CAP);
        let mut tasks = Vec::with_capacity(batch.len());
        let mut call_failures = Vec::with_capacity(batch.len());
        for call in batch {
            // Record the arguments the call will RUN with, not the ones it was
            // typed with: every optional value the tool falls back to is frozen in
            // here, so a session read back after a default changes still describes
            // what actually happened. Unparseable arguments are passed through —
            // the tool is about to reject them, and the record should show what it
            // was given.
            // Parse once; the recorded form borrows the result and the spawned task
            // consumes it — no second parse, no clone of the raw string for the future.
            // Empty arguments still record as the raw string (a parse of `""` fails,
            // exactly as before) and execute as `{}` via `args_are_empty` below.
            let raw_args = &call.function.arguments;
            let parsed: Result<serde_json::Value, serde_json::Error> =
                serde_json::from_str(raw_args);
            let args_are_empty = raw_args.trim().is_empty();
            let recorded = parsed
                .as_ref()
                .ok()
                .and_then(|p| {
                    let tool = self.tools.get(&call.function.name)?;
                    serde_json::to_string(&tool.recorded_args(p, &self.ctx)).ok()
                })
                .unwrap_or_else(|| raw_args.clone());
            on_event(AgentEvent::ToolStart {
                id: call.id.clone(),
                name: call.function.name.clone(),
                args: recorded,
            });
            let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(UI_STREAM_CAP);
            let fwd_tx = shared_tx.clone();
            let fwd_id = call.id.clone();
            tokio::spawn(async move {
                while let Some(chunk) = rx.recv().await {
                    let _ = fwd_tx.try_send((fwd_id.clone(), chunk));
                }
            });
            let mut ctx = self.ctx.clone();
            ctx.stream = Some(tx);
            // Each concurrent call gets its own shell-failure slot, so the
            // agent reads the failure of THIS call and never another's.
            ctx.shell_failure = Default::default();
            let call_shell_failure = Arc::clone(&ctx.shell_failure);
            // So a `task` call can tag the background entry it spawns with the
            // transcript entry it came from.
            ctx.call_id = Some(call.id.clone());
            let name = call.function.name.clone();
            // Cheap clone (Arc-backed registry) so the futures don't borrow
            // `self` — results are recorded with `&mut self` right after.
            let tools = self.tools.clone();
            let hooks = Arc::clone(&self.event_hooks);
            // What the guard needs to take this call out of the abort if the
            // turn is interrupted while it runs. A refused call never runs, so
            // it has nothing to take back; every other call carries a spec —
            // a detachable tool's is parked (with the tool's own label), and a
            // tool that cannot detach is waited out under its bare name.
            let refused = repeat.refusal(&name, raw_args);
            let park = if refused.is_some() {
                None
            } else {
                let tool = self.tools.get(&name);
                let detachable = tool.is_some_and(|tool| tool.detachable());
                let label = match tool {
                    Some(tool) if detachable => tool.background_label(
                        parsed.as_ref().unwrap_or(&serde_json::Value::Null),
                        self.ctx.unix_style_paths,
                    ),
                    _ => name.clone(),
                };
                Some(ParkSpec {
                    label,
                    tool_id: ctx.call_id.clone(),
                    name: name.clone(),
                    live: self.live_home.clone(),
                    background_tasks: Arc::clone(&ctx.background_tasks),
                    ids: ctx.ids.clone(),
                    detachable,
                    cancel: Arc::new(tokio::sync::Notify::new()),
                    shell_failure: Arc::clone(&call_shell_failure),
                    background_shell_failures: Arc::clone(&ctx.background_shell_failures),
                })
            };
            // A refused call (repeat breaker) resolves immediately instead of
            // executing; boxing keeps the join order == call order.
            let fut: std::pin::Pin<Box<dyn std::future::Future<Output = TimedResult> + Send>> =
                match refused {
                    // A refused call never ran, so its cost is zero.
                    Some(msg) => {
                        Box::pin(
                            async move { (std::time::Duration::ZERO, Err(anyhow::anyhow!(msg))) },
                        )
                    }
                    None => Box::pin(async move {
                        let start = std::time::Instant::now();
                        let res: Result<String> = async move {
                            let args = if args_are_empty {
                                serde_json::json!({})
                            } else {
                                match parsed {
                                    Ok(v) => v,
                                    Err(e) => {
                                        return Err(anyhow::anyhow!(
                                            "invalid tool arguments JSON: {e}"
                                        ));
                                    }
                                }
                            };
                            // `pre_tool` hooks can veto the call (exit 2) and
                            // fail closed on timeout, spawn failure, or crash:
                            // the model sees the hook's reason as the tool error.
                            if hooks
                                .iter()
                                .any(|h| h.event == hrdr_tools::HookEvent::PreTool)
                            {
                                let payload = serde_json::json!({
                                    "event": "pre_tool",
                                    "tool": name,
                                    "args": args,
                                    "cwd": ctx.cwd.display().to_string(),
                                });
                                let out = hrdr_tools::run_event_hooks(
                                    &hooks,
                                    hrdr_tools::HookEvent::PreTool,
                                    Some(&name),
                                    &payload,
                                    &ctx.cwd,
                                )
                                .await;
                                if let Some(reason) = out.block {
                                    return Err(anyhow::anyhow!(
                                        "blocked by pre_tool hook: {reason}"
                                    ));
                                }
                                for note in out.notes {
                                    ctx.emit(format!("{note}\n"));
                                }
                            }
                            let mut res = tools.execute(&name, args.clone(), &ctx).await;
                            // `post_tool` hooks see the (bounded) result; their
                            // complaints ride back to the model with it.
                            if hooks
                                .iter()
                                .any(|h| h.event == hrdr_tools::HookEvent::PostTool)
                            {
                                let (ok, result_text) = match &res {
                                    Ok(r) => (true, hrdr_tools::truncate_inline(r, 30_000)),
                                    Err(e) => (false, e.to_string()),
                                };
                                let payload = serde_json::json!({
                                    "event": "post_tool",
                                    "tool": name,
                                    "args": args,
                                    "ok": ok,
                                    "result": result_text,
                                    "cwd": ctx.cwd.display().to_string(),
                                });
                                let out = hrdr_tools::run_event_hooks(
                                    &hooks,
                                    hrdr_tools::HookEvent::PostTool,
                                    Some(&name),
                                    &payload,
                                    &ctx.cwd,
                                )
                                .await;
                                let notes: Vec<String> =
                                    out.notes.into_iter().chain(out.block).collect();
                                if !notes.is_empty() {
                                    let joined = notes.join("\n");
                                    res = match res {
                                        Ok(r) => Ok(format!("{r}\n{joined}")),
                                        Err(e) => Err(anyhow::anyhow!("{e}\n{joined}")),
                                    };
                                }
                            }
                            res
                        }
                        .await;
                        (start.elapsed(), res)
                    }),
                };
            // Each call runs as its own task, so a CPU-bound tool executes on a
            // worker thread of its own instead of blocking this turn task's
            // turn. The handle keeps join order == call order.
            let handle = tokio::spawn(fut);
            tasks.push(ToolCallTask { handle, park });
            call_failures.push(call_shell_failure);
        }
        drop(shared_tx); // forwarders hold the remaining senders

        // The spawned tasks are awaited through `&mut` handles, so `joined`
        // borrows the guard's tasks: on unwind — the `resume_unwind` below or the
        // whole turn task being aborted (Esc-Esc) — `joined` drops first,
        // releasing the borrow, and the guard's `Drop` then deals with every
        // in-flight handle: abort it (dropping the tool future, so a shell tool's
        // `kill_on_drop` kills the child) or park it (see `ToolBatchGuard`).
        let mut guard = ToolBatchGuard {
            tasks,
            intent: Arc::clone(&self.ctx.park_intent),
            waitouts: Arc::clone(&self.ctx.park_waitouts),
        };
        let joined =
            futures_util::future::join_all(guard.tasks.iter_mut().map(|task| &mut task.handle));
        tokio::pin!(joined);
        let joined_results = loop {
            tokio::select! {
                r = &mut joined => break r,
                Some((id, chunk)) = shared_rx.recv() => {
                    on_event(AgentEvent::ToolOutput { id, chunk });
                }
            }
        };
        // Drain until the forwarders close, not just what is already queued: a
        // forwarder still holds whatever its tool emitted right before
        // returning, and it moves only a scheduler budget's worth of chunks
        // before yielding — a fast command's tail would otherwise be lost. The
        // channel closes once every tool's context is dropped; the grace bounds
        // the wait should a tool ever detach a clone of its stream (background
        // `shell` commands and `cron_create` clear theirs for exactly this
        // reason).
        let closed = tokio::time::timeout(STREAM_DRAIN_GRACE, async {
            while let Some((id, chunk)) = shared_rx.recv().await {
                on_event(AgentEvent::ToolOutput { id, chunk });
            }
        })
        .await
        .is_ok();
        debug_assert!(
            closed,
            "a tool kept a clone of its live-output stream past its own run"
        );
        // A panicking tool no longer unwinds the turn task directly: `spawn`
        // captures the panic into the handle, and `join_all` hands it back as a
        // `JoinError`. Resume it here so it propagates exactly as before —
        // through `Agent::run` to the turn task's `catch_unwind`, which records
        // `TurnOutcome { panicked: true }` and closes the open tool calls. A
        // cancelled handle is defensive only (nothing in this scope aborts an
        // individual task): surface it as a normal tool error.
        let results: Vec<TimedResult> = joined_results
            .into_iter()
            .map(|r| match r {
                Ok(r) => r,
                Err(e) if e.is_panic() => {
                    // A panicking sibling kills the whole batch, and the guard's
                    // `Drop` runs during the unwind below: parking anything on
                    // this path would leak work out of a turn that just died, so
                    // it is kill-only however the frontend left the intent.
                    self.ctx
                        .park_intent
                        .store(hrdr_tools::ParkIntent::Kill.as_u8(), Ordering::Release);
                    std::panic::resume_unwind(e.into_panic())
                }
                Err(e) => (
                    std::time::Duration::ZERO,
                    Err(anyhow::anyhow!("tool task cancelled: {e}")),
                ),
            })
            .collect();
        for ((call, (elapsed, result)), shell_failure) in
            batch.iter().zip(results).zip(call_failures)
        {
            let shell_failure = shell_failure.load(Ordering::Acquire);
            self.finish_tool_call(call, elapsed, result, shell_failure, repeat, on_event);
        }
    }

    /// Recover one context overflow per turn, regardless of whether the provider
    /// rejected the request while connecting or reported failure in the stream.
    /// Returns `true` only when compaction shrank history and the caller should
    /// retry without spending its transient [`RetryBudget`].
    async fn recover_context_overflow<F: FnMut(AgentEvent)>(
        &mut self,
        error: &anyhow::Error,
        overflow_compacted: &mut bool,
        on_event: &mut F,
    ) -> Result<bool> {
        if !is_context_overflow(error) || *overflow_compacted || self.messages.len() <= 2 {
            return Ok(false);
        }
        on_event(AgentEvent::Notice(
            "context window exceeded — compacting and retrying".to_string(),
        ));
        let report = self
            .compact(hrdr_llm::CompactionReason::ContextOverflow, None, on_event)
            .await?;
        *overflow_compacted = true;
        if !report.shrank() {
            bail!(
                "context window exceeded and the current turn is too large to compact \
                 ({} messages, nothing left to shrink) — {error}",
                report.after
            );
        }
        // What the rescue itself cost, and how much of it the prefix cache
        // absorbed — the notice above fired before the call and could not know.
        on_event(AgentEvent::Notice(report.notice()));
        Ok(true)
    }

    /// Recover from this endpoint rejecting an optional request parameter, by
    /// dropping it and reporting `true` so the caller retries the same request
    /// without it. `false` for every other error — including a second rejection
    /// of a parameter already dropped, which is what bounds the caller's loop.
    ///
    /// **Session-wide and one-way.** Re-probing a parameter the server has
    /// already refused cannot discover anything new and buys another guaranteed
    /// 400, so the drop outlives the request that provoked it — and outlives the
    /// *compaction* that provoked it, which is why this lives on the agent
    /// rather than in a `&mut bool` threaded through one summarization.
    ///
    /// The user is told, because the parameter may be one they configured and
    /// this silently changes what their setting does. The notice goes on
    /// `pending_notices` rather than to a sink parameter: `compact` is
    /// deliberately silent and has none to offer, and queueing means the one
    /// caller that *does* have a sink still delivers it immediately — the drain
    /// at the top of [`Self::connect_stream`] runs on the retry this returns
    /// `true` for.
    pub(crate) fn drop_unsupported_param(&mut self, error: &anyhow::Error) -> bool {
        let Some(param) = hrdr_llm::unsupported_param(error) else {
            return false;
        };
        if self.unsupported_params.contains(&param) {
            return false;
        }
        self.unsupported_params.push(param);
        self.client.clear_unsupported_param(param);
        self.pending_notices.push(format!(
            "this endpoint rejected `{}` — dropping it for the rest of the session",
            param.as_str()
        ));
        true
    }

    /// Stream one assistant turn, retrying both the connect and any transient
    /// mid-stream failure with the same backoff the connect path uses. A failed
    /// `drain_stream` appends nothing to history, so a clean re-request is safe
    /// — the one exception is [`Self::recover_context_overflow`], which shrinks
    /// history on purpose and is why the retry re-reads `self.messages` rather
    /// than resending a request view captured before the failure.
    ///
    /// **The round is the unit the retry budget is measured in.** Connecting and
    /// draining are two ways for one request to fail, so they share the single
    /// [`RetryBudget`] created here, threaded into [`Self::connect_stream`].
    /// They used to hold a budget each — 3 drain retries wrapped around 4
    /// connect retries — and because the connect loop restarted on every pass of
    /// the drain loop, its allowance was handed back out four times: one round
    /// could issue 20 requests, a number neither constant named. Anything added
    /// to this loop later must take `budget` too, not open its own.
    async fn connect_and_drain<F: FnMut(AgentEvent)>(
        &mut self,
        defs: &[ToolDef],
        history: RequestHistory,
        overflow_compacted: &mut bool,
        on_event: &mut F,
    ) -> Result<Drained> {
        let mut budget = RetryBudget::new(self.retry_policy);
        loop {
            let mut stream = self
                .connect_stream(defs, history, overflow_compacted, &mut budget, on_event)
                .await?;
            match drain_stream(&mut stream, on_event).await {
                // Only the round that actually streamed is timed: the retried
                // attempts and the backoff between them are not generation.
                Ok(drained) => return Ok(drained),
                Err(e) => {
                    if self
                        .recover_context_overflow(&e, overflow_compacted, on_event)
                        .await?
                    {
                        continue;
                    }
                    if self.drop_unsupported_param(&e) {
                        continue;
                    }
                    let retried = budget
                        .retry(&e, &mut |a: RetryAttempt| {
                            on_event(AgentEvent::Notice(format!(
                                "stream interrupted — retrying in {} \
                                 (attempt {}/{})",
                                retry_delay_label(a.delay),
                                a.attempt,
                                a.max_attempts
                            )));
                        })
                        .await;
                    if !retried {
                        return Err(e);
                    }
                }
            }
        }
    }

    /// Before a request, inject fresh OAuth credentials for trusted ChatGPT, or
    /// strip any stale OAuth state when this is not ChatGPT.
    ///
    /// The gate is [`ResolvedModel::is_codex_oauth`] — the trusted kind AND the
    /// canonical endpoint, one definition — so a custom shadow, or a ChatGPT
    /// identity anywhere else, never receives the bearer/account header. On the
    /// non-ChatGPT path
    /// the resolved provider's own headers are restored (dropping any
    /// `ChatGPT-Account-Id` left over from a prior ChatGPT turn); the API key is
    /// left untouched (it is the key provider's real credential).
    pub(crate) async fn refresh_oauth_if_needed(&mut self) {
        if !self.resolved.is_codex_oauth() {
            // Defensive: ensure no stale bearer/account header survives a switch
            // away from ChatGPT. Idempotent for a steady-state key provider.
            if self.client.extra_headers_contains("ChatGPT-Account-Id") {
                self.client.set_headers(self.resolved.headers().to_vec());
            }
            return;
        }
        // A failed refresh leaves the previous state untouched; the authenticated
        // catalog/health path surfaces a genuine auth warning.
        if let Ok(access) =
            oauth::coordinated_oauth_access(self.resolved.kind(), self.resolved.base_url()).await
        {
            self.client.set_api_key(Some(access.access));
            let mut headers = self.resolved.headers().to_vec();
            if let Some(id) = access.account_id {
                headers.push(("ChatGPT-Account-Id".to_string(), id));
            }
            self.client.set_headers(headers);
        }
    }

    /// Open a chat stream, retrying transient network/server errors with
    /// exponential backoff and auto-compacting once on a context-length
    /// overflow. Emits `Notice` events for each recovery attempt.
    ///
    /// `budget` belongs to the caller's round, not to this function — see
    /// [`Self::connect_and_drain`] for why it must not create its own.
    async fn connect_stream<F: FnMut(AgentEvent)>(
        &mut self,
        defs: &[ToolDef],
        history: RequestHistory,
        overflow_compacted: &mut bool,
        budget: &mut RetryBudget,
        on_event: &mut F,
    ) -> Result<ChatStream> {
        self.refresh_oauth_if_needed().await;
        loop {
            // Deliver anything queued since the last turn started — in practice
            // a parameter this endpoint refused, dropped either by the retry
            // that lands here or by a summarizer call, which has no sink of its
            // own (see `drop_unsupported_param`).
            for notice in self.take_pending_notices() {
                on_event(AgentEvent::Notice(notice));
            }
            let flattened = match history {
                RequestHistory::Canonical => None,
                RequestHistory::ProtocolFree => Some(flatten_tool_protocol(&self.messages)),
            };
            let messages = flattened.as_deref().unwrap_or(&self.messages);
            self.last_request_at = Some(std::time::Instant::now());
            match self.client.chat_stream(messages, defs).await {
                Ok(stream) => return Ok(stream),
                Err(e) => {
                    if self
                        .recover_context_overflow(&e, overflow_compacted, on_event)
                        .await?
                    {
                        continue;
                    }
                    if self.drop_unsupported_param(&e) {
                        continue;
                    }
                    // Transient network/server error → backoff and retry (the
                    // driver honours a server `Retry-After` over its own
                    // schedule). The overflow recovery above `continue`s
                    // *without* touching `budget`: a compaction is not a retry
                    // of the same request, it is a different, smaller one, and
                    // charging it here would cost the round a network retry it
                    // may still need.
                    if budget
                        .retry(&e, &mut |a: RetryAttempt| {
                            on_event(AgentEvent::Notice(format!(
                                "network error — retrying in {} (attempt {}/{})",
                                retry_delay_label(a.delay),
                                a.attempt,
                                a.max_attempts
                            )));
                        })
                        .await
                    {
                        continue;
                    }
                    // No `Usage` follows a call that failed, so the quota the
                    // refusal itself reported (an OpenCode Go 429 naming the
                    // limit it spent) travels on its own event.
                    on_event(AgentEvent::Quota(
                        self.client.quota_report().map(std::sync::Arc::new),
                    ));
                    return Err(e);
                }
            }
        }
    }
    /// Release sub-agents whose work is done, whose answers the main agent has,
    /// and that nobody is looking at.
    ///
    /// At **turn end**, not per tool round. A blocking sub-agent is marked done and
    /// delivered inside the very round that spawned it (its answer *is* the tool
    /// result), so pruning mid-loop dropped it before the user could so much as see
    /// its row — the retained agent was unreachable in practice unless they were
    /// already looking at it. Holding until the turn ends gives the frontend the
    /// whole turn to pin the one being read.
    ///
    /// Running inside the agent, rather than leaving it to the frontend, is what
    /// keeps a headless run (which pins nothing) from leaking agents.
    fn release_finished_subagents(&mut self) {
        self.registry.prune();
    }

    /// Age out TODOs that have been finished for `todo_ttl` turns.
    ///
    /// The TODO list is the agent's own state — the model re-reads it every turn —
    /// so ageing belongs here, not in a frontend. It used to run only in the TUI,
    /// which meant a headless run and every delegated sub-agent carried their
    /// finished items forever and paid for them in context on every request.
    fn age_todos(&mut self) {
        self.todo_turn += 1;
        if let Ok(mut todos) = self.ctx.todos.lock() {
            age_completed_todos(
                &mut todos,
                &mut self.todo_completed_at,
                self.todo_turn,
                self.todo_ttl,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_server::assistant_with_calls;
    use hrdr_llm::{ChatChunk, ChunkChoice, Delta};

    /// A retry notice names a sub-second wait in milliseconds rather than
    /// rounding it to `0s`, and keeps whole seconds from one second up.
    #[test]
    fn a_retry_notice_names_a_sub_second_wait_in_milliseconds() {
        let ms = std::time::Duration::from_millis;
        assert_eq!(retry_delay_label(ms(250)), "250ms");
        assert_eq!(retry_delay_label(ms(400)), "400ms");
        assert_eq!(retry_delay_label(ms(999)), "999ms");
        assert_eq!(retry_delay_label(ms(1_000)), "1s");
        assert_eq!(retry_delay_label(ms(5_312)), "5s");
        assert_eq!(retry_delay_label(ms(60_000)), "60s");
    }

    /// The mid-turn reminder is time-based: no timeout and a zero timeout both
    /// mean never, and a non-zero one fires exactly when its interval has
    /// elapsed — not a millisecond before.
    #[test]
    fn goal_nudge_due_is_time_based_and_zero_disables() {
        let last = std::time::Instant::now();
        let secs = std::time::Duration::from_secs;

        assert!(!goal_nudge_due(last, last + secs(3600), None));
        assert!(!goal_nudge_due(last, last + secs(3600), Some(secs(0))));
        assert!(!goal_nudge_due(
            last,
            last + secs(1799) + std::time::Duration::from_millis(999),
            Some(secs(1800))
        ));
        assert!(goal_nudge_due(last, last + secs(1800), Some(secs(1800))));
        assert!(goal_nudge_due(last, last + secs(1801), Some(secs(1800))));
    }

    /// The unparsed-tool-call detector fires on the template markers a server
    /// leaks when it isn't parsing tool calls, and stays quiet for a model that
    /// is merely *talking* about tools — the false positive that would matter,
    /// since this drives a warning about the operator's setup.
    #[test]
    fn unparsed_tool_call_detection_keys_on_template_markers() {
        for leaked in [
            "<tool_call>\n{\"name\": \"read\", \"arguments\": {}}\n</tool_call>",
            "let me look: <|python_tag|>read(path=\"a.rs\")",
            "<function=read>{\"path\": \"a.rs\"}</function>",
            "[TOOL_CALLS] [{\"name\": \"read\"}]",
            "<|channel|>commentary to=functions.read",
            "functools[{\"name\": \"read\"}]",
        ] {
            assert!(
                looks_like_unparsed_tool_call(leaked),
                "must detect leaked markup: {leaked}"
            );
        }
        for innocent in [
            "I'll call the `read` tool with {\"path\": \"a.rs\"} next.",
            "The tool_call field was empty, so nothing ran.",
            "Use tools like read and grep to explore.",
            "",
        ] {
            assert!(
                !looks_like_unparsed_tool_call(innocent),
                "must not fire on ordinary prose: {innocent}"
            );
        }
    }

    fn chunk(content: Option<&str>, reasoning: Option<&str>) -> ChatChunk {
        ChatChunk {
            choices: vec![ChunkChoice {
                delta: Delta {
                    content: content.map(str::to_string),
                    reasoning_content: reasoning.map(str::to_string),
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
            anthropic_thinking_blocks: vec![],
            responses_reasoning_items: vec![],
        }
    }

    async fn events_for(chunks: Vec<ChatChunk>) -> (Vec<AgentEvent>, Accumulator) {
        let (events, drained) = drain(chunks).await;
        (events, drained.acc)
    }

    async fn drain(chunks: Vec<ChatChunk>) -> (Vec<AgentEvent>, Drained) {
        let mut stream: ChatStream =
            Box::pin(futures_util::stream::iter(chunks.into_iter().map(Ok)));
        let mut seen = Vec::new();
        let drained = drain_stream(&mut stream, &mut |ev| seen.push(ev))
            .await
            .unwrap();
        (seen, drained)
    }

    fn tool_chunk(args: &str) -> ChatChunk {
        ChatChunk {
            choices: vec![ChunkChoice {
                delta: Delta {
                    content: None,
                    reasoning_content: None,
                    tool_calls: Some(vec![hrdr_llm::ToolCallDelta {
                        index: 0,
                        id: Some("c1".into()),
                        function: Some(hrdr_llm::FunctionDelta {
                            name: Some("write".into()),
                            arguments: Some(args.to_string()),
                        }),
                    }]),
                },
                finish_reason: None,
            }],
            usage: None,
            anthropic_thinking_blocks: vec![],
            responses_reasoning_items: vec![],
        }
    }

    /// A round that streams only tool-call arguments emits no `Text` and no
    /// `Reasoning` — the events a clock could hang off — yet the model spent
    /// that whole round generating. The stream is where those fragments are
    /// visible, so the stream is where the round gets timed.
    #[tokio::test]
    async fn a_tool_call_only_round_is_still_timed() {
        let (events, drained) = drain(vec![tool_chunk("{\"path\":"), tool_chunk("\"x\"}")]).await;
        assert!(
            events.is_empty(),
            "nothing to render, which is exactly the trap: {events:?}"
        );
        assert!(
            drained.decode > std::time::Duration::ZERO,
            "but the round is timed all the same"
        );
    }

    /// The usage-only trailing chunk is not output, so it must not open the
    /// generation window — a round that streamed nothing has no window at all.
    #[tokio::test]
    async fn a_round_that_streams_nothing_is_timed_at_zero() {
        let (_, drained) = drain(vec![chunk(Some(""), Some(""))]).await;
        assert_eq!(drained.decode, std::time::Duration::ZERO);
    }

    #[tokio::test]
    async fn alternate_reasoning_spelling_reaches_reasoning_events() {
        let chunk: ChatChunk = serde_json::from_str(
            r#"{"choices":[{"delta":{"reasoning":"thought","content":"answer"}}]}"#,
        )
        .unwrap();

        let (events, acc) = events_for(vec![chunk]).await;
        let reasoning: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Reasoning(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let text: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning, ["thought"]);
        assert_eq!(text, ["answer"]);
        assert_eq!(
            acc.into_message().reasoning_content.as_deref(),
            Some("thought")
        );
    }

    /// An empty delta is dropped rather than forwarded — in both directions.
    ///
    /// Regression: a Qwen3-style backend keeps emitting `reasoning_content: ""`
    /// on every content chunk once it stops thinking, and `content: ""` while it
    /// is still thinking. Providers that omit the field deserialize to `None` and
    /// never reach here. Forwarded, each empty event lands between two deltas of
    /// the *other* kind, and the frontend only merges into the previous entry
    /// when it is the matching kind — so the reply came out as one
    /// `#N assistant` header per token group, with reasoning shredded the same
    /// way. Both empties render as nothing, so the split was the only symptom.
    #[tokio::test]
    async fn empty_deltas_are_not_forwarded_as_events() {
        let (events, _) = events_for(vec![
            chunk(None, Some("thinking")),
            chunk(Some(""), None), // must not close the reasoning block
            chunk(None, Some(" harder")),
            chunk(Some("answer"), Some("")), // empty reasoning must not split text
            chunk(Some(" more"), Some("")),
        ])
        .await;

        let reasoning: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Reasoning(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        let text: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(
            reasoning,
            vec!["thinking", " harder"],
            "no empty reasoning event may be forwarded"
        );
        assert_eq!(
            text,
            vec!["answer", " more"],
            "no empty text event may be forwarded"
        );
    }

    /// Suppressing the *event* must not suppress accumulation: `acc.push` still
    /// runs for every chunk, so the assembled reply is unaffected.
    #[tokio::test]
    async fn empty_deltas_still_accumulate_into_the_final_message() {
        let (_, acc) = events_for(vec![
            chunk(Some("hello"), Some("")),
            chunk(Some(""), None),
            chunk(Some(" world"), Some("")),
        ])
        .await;
        assert_eq!(acc.into_message().content.as_deref(), Some("hello world"));
    }

    /// In Park mode the batch guard moves a still-running detachable call into
    /// the background registry instead of aborting it: the entry is pushed while
    /// it runs (visible, cancellable) and the collector settles it with its
    /// result once the call finishes.
    #[tokio::test]
    async fn the_batch_guard_parks_a_live_detachable_call() {
        let registry = Arc::new(Mutex::new(Vec::new()));
        let handle = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            (
                std::time::Duration::from_millis(50),
                Ok("the parked output".to_string()),
            )
        });
        let guard = ToolBatchGuard {
            tasks: vec![ToolCallTask {
                handle,
                park: Some(ParkSpec {
                    label: "shell: sleep 1".to_string(),
                    tool_id: Some("call_parked".to_string()),
                    name: "shell".to_string(),
                    live: None,
                    background_tasks: Arc::clone(&registry),
                    ids: hrdr_tools::SessionIds::new(),
                    detachable: true,
                    cancel: Arc::new(tokio::sync::Notify::new()),
                    shell_failure: Default::default(),
                    background_shell_failures: Default::default(),
                }),
            }],
            intent: Arc::new(AtomicU8::new(hrdr_tools::ParkIntent::Park.as_u8())),
            waitouts: Arc::new(hrdr_tools::ParkWaitOuts::default()),
        };
        drop(guard);

        // The entry is registered while the call is still running, so a
        // `task_cancel` (and the panel) can reach it before it finishes.
        let id = {
            let v = registry.lock().unwrap();
            assert_eq!(v.len(), 1, "the parked call was registered: {v:?}");
            let entry = &v[0];
            assert_eq!(entry.kind, hrdr_tools::BackgroundKind::Tool);
            assert_eq!(entry.tool_id.as_deref(), Some("call_parked"));
            assert_eq!(entry.label, "shell: sleep 1");
            assert!(!entry.done, "the entry starts out running: {entry:?}");
            assert!(entry.cancel_notify.is_some(), "a cancel reaches the call");
            entry.id
        };
        // The collector writes the result the model will be handed.
        let settled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let done = {
                    let v = registry.lock().unwrap();
                    let entry = v.iter().find(|t| t.id == id).expect("still registered");
                    entry
                        .done
                        .then(|| (entry.result.clone(), entry.finished_at.is_some()))
                };
                if let Some(done) = done {
                    break done;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the parked call's result lands in the registry");
        assert_eq!(
            settled.0.as_deref(),
            Some("the parked output"),
            "the call's own output is the entry's result"
        );
        assert!(settled.1, "a finished entry carries its finish time");
    }

    /// A dangling call that was parked is answered with a stub naming its task —
    /// not `[interrupted]` — so the model knows the result is still coming. A
    /// call with no matching entry, or one whose parked task was cancelled (its
    /// result is then never delivered), keeps the generic reason.
    #[test]
    fn dangling_call_repair_names_a_parked_calls_task() {
        let registry = Mutex::new(vec![
            hdrr_task(7, "parked", false),
            hdrr_task(8, "cancelled", true),
        ]);
        let mut msgs = vec![
            ChatMessage::user("go"),
            crate::mock_server::assistant_with_calls(&["parked", "cancelled", "killed"]),
        ];
        let repaired = repair_dangling_tool_calls_with_reason(
            &mut msgs,
            INTERRUPTED_TOOL_RESULT,
            Some(&registry),
        );
        assert_eq!(repaired, 3, "all three calls were dangling");
        assert_eq!(msgs.len(), 5);
        let parked = &msgs[2];
        assert_eq!(parked.tool_call_id.as_deref(), Some("parked"));
        assert_eq!(
            parked.content.as_deref(),
            Some("[moved to background task #7 — its result will arrive when it finishes]"),
            "the parked call names its task"
        );
        let cancelled = &msgs[3];
        assert_eq!(cancelled.tool_call_id.as_deref(), Some("cancelled"));
        assert_eq!(
            cancelled.content.as_deref(),
            Some(INTERRUPTED_TOOL_RESULT),
            "a cancelled task never delivers, so its call is just interrupted"
        );
        let killed = &msgs[4];
        assert_eq!(killed.tool_call_id.as_deref(), Some("killed"));
        assert_eq!(
            killed.content.as_deref(),
            Some(INTERRUPTED_TOOL_RESULT),
            "an un-parked call keeps the generic reason"
        );
    }

    /// A [`hrdr_tools::BackgroundKind::Tool`] registry entry for the repair test.
    fn hdrr_task(id: u64, tool_id: &str, cancelled: bool) -> hrdr_tools::BackgroundTask {
        hrdr_tools::BackgroundTask {
            id,
            kind: hrdr_tools::BackgroundKind::Tool,
            tool_id: Some(tool_id.to_string()),
            label: "shell: cargo test".to_string(),
            cancelled,
            ..Default::default()
        }
    }

    /// Kill aborting, and a call that never ran, are still aborts: the guard
    /// kills the task — its work never finishes — and the registry stays empty.
    #[tokio::test]
    async fn the_batch_guard_kills_when_parking_is_not_allowed() {
        let ran = || {
            let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = Arc::clone(&ran);
            let handle = tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                flag.store(true, Ordering::Release);
                (std::time::Duration::from_millis(80), Ok(String::new()))
            });
            (handle, ran)
        };
        let registry = Arc::new(Mutex::new(Vec::new()));
        let ids = hrdr_tools::SessionIds::new();
        let park_spec = |label: &str| ParkSpec {
            label: label.to_string(),
            tool_id: Some(label.to_string()),
            name: "shell".to_string(),
            live: None,
            background_tasks: Arc::clone(&registry),
            ids: ids.clone(),
            detachable: true,
            cancel: Arc::new(tokio::sync::Notify::new()),
            shell_failure: Default::default(),
            background_shell_failures: Default::default(),
        };
        let (kill_mode, kill_ran) = ran();
        let (refused, refused_ran) = ran();

        // Kill mode: a detachable call is aborted like it always was.
        drop(ToolBatchGuard {
            tasks: vec![ToolCallTask {
                handle: kill_mode,
                park: Some(park_spec("kill mode")),
            }],
            intent: Arc::new(AtomicU8::new(hrdr_tools::ParkIntent::Kill.as_u8())),
            waitouts: Arc::new(hrdr_tools::ParkWaitOuts::default()),
        });
        // A refused call never ran, so it has no spec to take it out of the
        // abort with — still an abort.
        drop(ToolBatchGuard {
            tasks: vec![ToolCallTask {
                handle: refused,
                park: None,
            }],
            intent: Arc::new(AtomicU8::new(hrdr_tools::ParkIntent::Park.as_u8())),
            waitouts: Arc::new(hrdr_tools::ParkWaitOuts::default()),
        });

        // Well past both sleeps: a detached task would have set its flag by now.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !kill_ran.load(Ordering::Acquire),
            "Kill mode aborts the task, it does not detach it"
        );
        assert!(
            !refused_ran.load(Ordering::Acquire),
            "a call with no spec is aborted even in Park mode"
        );
        assert!(
            registry.lock().unwrap().is_empty(),
            "nothing was parked, so the registry stays empty"
        );
    }

    /// Park mode with a tool that cannot detach: the call is **not** killed. It
    /// keeps running under its bare name, its entry settles with its result, and
    /// the agent's wait-out count is held until it does — that count is what the
    /// flush awaits before launching the next turn.
    #[tokio::test]
    async fn the_batch_guard_waits_out_a_non_detachable_call() {
        let registry = Arc::new(Mutex::new(Vec::new()));
        let waitouts = Arc::new(hrdr_tools::ParkWaitOuts::default());
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&ran);
        let handle = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            flag.store(true, Ordering::Release);
            (
                std::time::Duration::from_millis(80),
                Ok("wrote it".to_string()),
            )
        });

        drop(ToolBatchGuard {
            tasks: vec![ToolCallTask {
                handle,
                park: Some(ParkSpec {
                    label: "write".to_string(),
                    tool_id: Some("call_write".to_string()),
                    name: "write".to_string(),
                    live: None,
                    background_tasks: Arc::clone(&registry),
                    ids: hrdr_tools::SessionIds::new(),
                    detachable: false,
                    cancel: Arc::new(tokio::sync::Notify::new()),
                    shell_failure: Default::default(),
                    background_shell_failures: Default::default(),
                }),
            }],
            intent: Arc::new(AtomicU8::new(hrdr_tools::ParkIntent::Park.as_u8())),
            waitouts: Arc::clone(&waitouts),
        });

        // The entry exists while the call runs, under the bare tool name, and
        // the wait-out count is held.
        let id = {
            let v = registry.lock().unwrap();
            assert_eq!(v.len(), 1, "the waited-out call is registered: {v:?}");
            assert_eq!(v[0].kind, hrdr_tools::BackgroundKind::Tool);
            assert_eq!(v[0].label, "write", "a wait-out has the minimal label");
            assert!(!v[0].done);
            v[0].id
        };
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), waitouts.wait())
                .await
                .is_err(),
            "the flush waits for this call"
        );

        tokio::time::timeout(std::time::Duration::from_secs(5), waitouts.wait())
            .await
            .expect("the call's completion releases the wait");
        assert!(
            ran.load(Ordering::Acquire),
            "the call ran to completion instead of being killed"
        );
        let v = registry.lock().unwrap();
        let entry = v.iter().find(|t| t.id == id).expect("still registered");
        assert!(entry.done);
        assert_eq!(
            entry.result.as_deref(),
            Some("wrote it"),
            "its result is kept, like a parked call's"
        );
        assert!(
            entry.cancel_notify.is_none(),
            "nothing can cancel a wait-out"
        );
    }

    #[test]
    fn repair_backfills_missing_tool_results_after_interrupt() {
        // Interrupted after the first of two calls got its result.
        let mut msgs = vec![
            ChatMessage::user("go"),
            assistant_with_calls(&["a", "b"]),
            ChatMessage::tool_result("a", "done a"),
        ];
        repair_dangling_tool_calls(&mut msgs);
        // A stub was appended for the unanswered "b" — history is now valid.
        assert_eq!(msgs.len(), 4);
        let last = msgs.last().unwrap();
        assert_eq!(last.role, Role::Tool);
        assert_eq!(last.tool_call_id.as_deref(), Some("b"));
        assert_eq!(last.content.as_deref(), Some("[interrupted]"));
    }

    #[test]
    fn repair_is_a_noop_when_all_calls_are_answered() {
        let mut msgs = vec![
            assistant_with_calls(&["a"]),
            ChatMessage::tool_result("a", "done"),
        ];
        let before = msgs.len();
        repair_dangling_tool_calls(&mut msgs);
        assert_eq!(msgs.len(), before);
    }

    #[test]
    fn repair_ignores_history_with_no_tool_calls() {
        let mut msgs = vec![ChatMessage::user("hi"), ChatMessage::assistant("hello")];
        repair_dangling_tool_calls(&mut msgs);
        assert_eq!(msgs.len(), 2);
    }

    /// A tool's error reaches the model with its **whole** context chain, not
    /// just the outermost frame. `anyhow`'s default `Display` prints only the
    /// last `.context(...)`, so `serde_json::from_value(..).context("invalid
    /// write args")` would tell the model "invalid write args" and hide the one
    /// fact it needs — *which field* was missing.
    #[test]
    fn a_tool_error_carries_its_whole_context_chain() {
        let root = anyhow::anyhow!("missing field `path` at line 1 column 12");
        let err = root.context("invalid write args");

        // What the model used to be told.
        assert_eq!(format!("{err}"), "invalid write args");
        // What it is told now: the cause is spelled out.
        let shown = format!("{err:#}");
        assert!(shown.contains("invalid write args"), "{shown}");
        assert!(shown.contains("missing field `path`"), "{shown}");

        // And that is exactly what `record_tool_result` formats.
        assert_eq!(super::tool_error_text(&err), format!("Error: {shown}"));
    }

    #[test]
    fn repeat_guard_blocks_verbatim_loops_only() {
        // The failure path, asserted end to end: the success-repeat nudge added
        // later shares `RepeatGuard`'s state, and none of this may shift.
        let mut g = super::RepeatGuard::default();
        // First failure: no nudge, no refusal.
        assert!(g.record("edit", "{a}", false, false).is_none());
        assert!(g.refusal("edit", "{a}").is_none());
        // Second identical failure: nudge; third attempt: refused.
        assert!(g.record("edit", "{a}", false, false).is_some());
        assert!(g.refusal("edit", "{a}").is_some());
        // A different call resets the streak — the same call may run again…
        assert!(g.record("bash", "{fix}", true, false).is_none());
        assert!(g.refusal("edit", "{a}").is_none());
        // …so test → edit → test cycles are never blocked.
        assert!(g.record("bash", "{test}", false, false).is_none());
        assert!(g.record("edit", "{fix2}", true, false).is_none());
        assert!(g.refusal("bash", "{test}").is_none());
        // Success of the previously failing call clears it too.
        assert!(g.record("edit", "{a}", false, false).is_none());
        assert!(g.record("edit", "{a}", true, false).is_none());
        assert!(g.refusal("edit", "{a}").is_none());
        // …and the failure *after* that success starts a fresh streak: one
        // failure is not a loop, so no nudge and no refusal yet.
        assert!(g.record("edit", "{a}", false, false).is_none());
        assert!(g.refusal("edit", "{a}").is_none());
        // Different args = different call.
        assert!(g.record("edit", "{x}", false, false).is_none());
        assert!(g.record("edit", "{y}", false, false).is_none());
        assert!(g.refusal("edit", "{y}").is_none());
        // Escalation still counts up, and the nudge still names the count.
        assert!(g.record("edit", "{y}", false, false).unwrap().contains('2'));
        assert!(g.record("edit", "{y}", false, false).unwrap().contains('3'));
    }

    /// The call that *works* every time and gets nowhere: three identical
    /// `read`s of the same file, or a `cargo test` re-run that keeps exiting 0.
    /// `RepeatGuard` used to reset on success, so only the round *count* cap
    /// noticed — by which point the whole cost cap could be spent too.
    #[test]
    fn repeat_guard_nudges_a_succeeding_call_that_goes_nowhere() {
        let mut g = super::RepeatGuard::default();
        // Two identical succeeding calls stay quiet: a re-read after an edit is
        // a real check, not a loop.
        assert!(g.record("read", "{p}", true, false).is_none());
        assert!(g.record("read", "{p}", true, false).is_none());
        // The third earns the nudge, and every one after it escalates.
        let nudge = g.record("read", "{p}", true, false).unwrap();
        assert!(nudge.contains("3 times in a row"), "{nudge}");
        assert!(nudge.contains("read"), "{nudge}");
        assert!(g.record("read", "{p}", true, false).unwrap().contains('4'));
        // A succeeding repeat is never refused — only failures are.
        assert!(g.refusal("read", "{p}").is_none());
        // Any intervening different call resets the streak.
        assert!(g.record("grep", "{q}", true, false).is_none());
        assert!(g.record("read", "{p}", true, false).is_none());
        assert!(g.record("read", "{p}", true, false).is_none());
    }

    // ---- repair_dangling_tool_calls (additional cases) ----

    #[test]
    fn repair_no_op_when_all_answered_then_user_turn() {
        // A complete turn followed by a subsequent user message should not get
        // stubs appended — the tool results are all present.
        let mut msgs = vec![
            ChatMessage::user("first"),
            assistant_with_calls(&["a", "b"]),
            ChatMessage::tool_result("a", "done_a"),
            ChatMessage::tool_result("b", "done_b"),
            ChatMessage::user("second"),
        ];
        let before = msgs.len();
        repair_dangling_tool_calls(&mut msgs);
        assert_eq!(
            msgs.len(),
            before,
            "no stubs expected when all calls answered"
        );
    }

    #[test]
    fn repair_partially_answered_three_calls() {
        // Three tool calls; only first two answered → stub for third only.
        let mut msgs = vec![
            ChatMessage::user("go"),
            assistant_with_calls(&["x", "y", "z"]),
            ChatMessage::tool_result("x", "rx"),
            ChatMessage::tool_result("y", "ry"),
        ];
        repair_dangling_tool_calls(&mut msgs);
        assert_eq!(msgs.len(), 5, "exactly one stub expected");
        let stub = msgs.last().unwrap();
        assert_eq!(stub.role, Role::Tool);
        assert_eq!(stub.tool_call_id.as_deref(), Some("z"));
        assert_eq!(stub.content.as_deref(), Some("[interrupted]"));
    }

    #[test]
    fn repair_leaves_already_answered_turn_untouched_when_a_later_turn_dangles() {
        // An already-complete earlier turn must not get a spurious extra stub
        // just because a later turn also needs repairing.
        let mut msgs = vec![
            ChatMessage::user("first request"),
            // First tool-calling turn: fully answered.
            assistant_with_calls(&["a"]),
            ChatMessage::tool_result("a", "result for a"),
            // User continues; second tool-calling turn is left dangling.
            ChatMessage::user("second request"),
            assistant_with_calls(&["b"]),
        ];
        repair_dangling_tool_calls(&mut msgs);
        // Exactly one stub for "b" appended; the already-answered "a" must be
        // left strictly untouched (no second stub for it).
        assert_eq!(msgs.len(), 6, "exactly one stub expected");
        let stub = msgs.last().unwrap();
        assert_eq!(stub.role, Role::Tool);
        assert_eq!(stub.tool_call_id.as_deref(), Some("b"));
        assert_eq!(stub.content.as_deref(), Some("[interrupted]"));
        // Ensure "a" still has exactly its original result and no extra stub.
        let a_results: Vec<_> = msgs
            .iter()
            .filter(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("a"))
            .collect();
        assert_eq!(
            a_results.len(),
            1,
            "no duplicate stub for already-answered 'a'"
        );
    }

    #[test]
    fn repair_fixes_every_dangling_turn_not_just_the_latest() {
        // A resumed/hand-edited session can carry more than one dangling
        // tool-calling turn (e.g. two separate interruptions before a save).
        // Before this fix, only the single most-recent dangling turn was
        // repaired (via `rposition`), so an older dangling turn stayed
        // permanently invalid even after the newest one was fixed.
        let mut msgs = vec![
            ChatMessage::user("first request"),
            // First tool-calling turn: left dangling (no results at all).
            assistant_with_calls(&["a", "b"]),
            ChatMessage::user("second request"),
            // Second tool-calling turn: partially answered.
            assistant_with_calls(&["c", "d"]),
            ChatMessage::tool_result("c", "done c"),
        ];
        repair_dangling_tool_calls(&mut msgs);

        // Stub results for "a" and "b" must be inserted immediately after the
        // first assistant turn — not appended at the very end of the history,
        // which would put them after the unrelated second turn.
        assert_eq!(msgs[2].role, Role::Tool);
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some("a"));
        assert_eq!(msgs[2].content.as_deref(), Some("[interrupted]"));
        assert_eq!(msgs[3].role, Role::Tool);
        assert_eq!(msgs[3].tool_call_id.as_deref(), Some("b"));
        assert_eq!(msgs[3].content.as_deref(), Some("[interrupted]"));

        // The second turn's missing "d" gets its own stub, after "c"'s result.
        let d_stub = msgs
            .iter()
            .find(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("d"))
            .expect("second dangling turn must also be repaired");
        assert_eq!(d_stub.content.as_deref(), Some("[interrupted]"));

        // Every call id across both turns now has exactly one answer.
        for id in ["a", "b", "c", "d"] {
            let count = msgs
                .iter()
                .filter(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some(id))
                .count();
            assert_eq!(count, 1, "call '{id}' must have exactly one result");
        }
    }

    /// `format_duration` shows the two largest adjacent units (or just ms under
    /// a second), matching the requested magnitude-relative shape.
    #[test]
    fn format_duration_is_magnitude_relative() {
        use std::time::Duration;
        assert_eq!(format_duration(Duration::from_millis(53)), "53ms");
        assert_eq!(format_duration(Duration::from_millis(0)), "0ms");
        assert_eq!(format_duration(Duration::from_millis(999)), "999ms");
        assert_eq!(format_duration(Duration::from_millis(5_012)), "5s 12ms");
        assert_eq!(format_duration(Duration::from_millis(91_000)), "1m 31s");
        assert_eq!(format_duration(Duration::from_millis(5_460_000)), "1h 31m");
        // Exactly on a boundary keeps both units (the finer one is zero).
        assert_eq!(format_duration(Duration::from_secs(2)), "2s 0ms");
        assert_eq!(format_duration(Duration::from_secs(7_200)), "2h 0m");
    }

    // ---- ensure_assistant_has_content ----

    /// An assistant reply with neither text nor a tool call serializes as a bare
    /// `{"role":"assistant"}` on the wire, which some strict OpenAI-compatible
    /// servers reject on every later request. The guard must give it placeholder
    /// text so the message round-trips.
    #[test]
    fn ensure_assistant_has_content_fills_a_genuinely_empty_reply() {
        let mut empty = ChatMessage {
            role: Role::Assistant,
            content: None,
            reasoning_content: None,
            anthropic_thinking_blocks: vec![],
            responses_reasoning_items: vec![],
            attachments: vec![],
            origin: MessageOrigin::User,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        };
        ensure_assistant_has_content(&mut empty);
        assert_eq!(empty.content.as_deref(), Some("(no response)"));
        assert!(empty.tool_calls.is_none());
    }

    /// A reply with actual text, or one that only called tools, is left
    /// untouched — the guard only fires when there is truly nothing at all.
    #[test]
    fn ensure_assistant_has_content_leaves_text_or_tool_calls_alone() {
        let mut with_text = ChatMessage::assistant("hi");
        ensure_assistant_has_content(&mut with_text);
        assert_eq!(with_text.content.as_deref(), Some("hi"));

        let mut with_calls = assistant_with_calls(&["a"]);
        ensure_assistant_has_content(&mut with_calls);
        assert_eq!(
            with_calls.content, None,
            "a tool-calls-only reply is not the empty case this guards against"
        );
        assert!(with_calls.tool_calls.is_some());
    }
}
