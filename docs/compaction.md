# Compaction

The constraints and decisions that govern context compaction.

## Compaction overrides no request parameter

**From Anthropic's prompt-caching docs, read 2026-08-04.** The summarization
call must be byte-identical to an ordinary turn in its parameters as well as its
prompt, or the prefix cache that compacting in place exists to hit is gone.

- `output_config.effort` and the `thinking` config sit in the same invalidation
  class as `tool_choice`: each _"always invalidates message blocks"_, and on
  models that render the config ahead of them, `tools` and `system` too. An
  effort or thinking override on the compaction path would undo the whole
  in-place-compaction win on **every** model.
- `max_tokens` is not on that table itself, but it is not neutral either.
  `thinking_budget` in `hrdr-llm/src/anthropic.rs` derives
  `thinking.budget_tokens` from it, so on the MANUAL thinking dialect — per
  `classify`, Claude 3.x and Claude 4 below 4.6, with an effort configured —
  capping the output rewrites the thinking block and costs the cache. (4.6 and
  later send an adaptive block with no budget, as does every model `classify`
  does not recognize; with no effort set the shape is `Off` and no thinking
  block is sent.)

The compaction-only output cap that used to exist was **removed** for that
reason: the summarizer now runs with the session's own `max_tokens`. Two things
replaced what it guarded — `first_viable_compact_stage` sizes its headroom off
the session's real allowance (falling back to `COMPACT_ASSUMED_OUTPUT_TOKENS`
only when the endpoint reports none), and a summary that runs to the limit is
still refused rather than accepted truncated. What is gone is the spend ceiling:
a pathological summarizer can now produce up to the session's full output
allowance. Revisit only if that is observed in practice, and not by
reintroducing a compaction-only cap.

Guarded by `the_compaction_request_keeps_the_live_prefix_byte_for_byte`, which
asserts the two requests' `max_tokens` match, and by the comment in
`Agent::plain_completion`.

## Binding decisions

These constrain any future compaction work; the plan file is deleted, so they
live here:

- Compact **in place**, request shape unchanged (no separate summarization
  endpoint, no `tool_choice` — rejected 2026-08-04).
- The reinjected summary is a **distinguished message** (a `MessageOrigin` of
  its own), never a user turn; prose framing is guaranteed by instruction plus a
  hard guard.
- Keep hrdr's **whole-turn tail** and the **local shrink ladder** (the staged
  fallback when the full history won't fit the window).
- The `MessageOrigin` serialized names changed — a **clean break** on session
  files, decided 2026-08-04.
- Compaction **overrides no request parameter** (see the standing constraint
  above).

## Default proactive-compaction threshold

**Decided 2027-01-01.** With no `auto_compact_size` configured, hrdr fires
proactive compaction at **70% of the model's context window**
(`DEFAULT_AUTO_COMPACT_PERCENT`) on a model whose window is at least **200,000
tokens** (`DEFAULT_AUTO_COMPACT_SIZE_MIN_WINDOW`). Below that window compaction
keeps the context-full trigger (`context_window − compaction_reserved`): a 70%
cut would give up too much of a small model's working room, and small local
models typically run windows well under that size.

The setting stays unset (`None`) in the config, so the share resolves against
whatever window the agent has — a model switch moves it — and the two are
distinguishable: any `auto_compact_size` actually set (`"70%"` included) is
honoured exactly as written, on any window, while the default falls back to the
context-full trigger on a small one. `auto_compact_size = "100%"` is the
documented way back to the context-full trigger, and `auto_compact = false`
turns compaction off.

Resolved in `CompactionPolicy::default_threshold`; the published
`auto_compact_at` gauge turns red, and the compaction notices read, at the same
figure. The default share falls back silently when the floor rejects it — there
is no configured value to report on.

## Whole-history summarization request

The summarization request sends the whole history, not just the head. So the
verbatim tail is summarized AND kept, and the model that resumes sees the same
events at two levels of detail — mitigated, not removed, by
`continuation_framing` telling it the verbatim tail is authoritative. The reason
recorded in `Agent::compact` is that truncating at `tail_start` would end the
request where no earlier request ended and so reach no cached prefix. Whether a
head-only request would still hit the cache is an open question in the
[backlog](backlog/live-provider-smoke-tests.md).

## Deliberate deviations from the plan

**The tool-call retry does not go through `RetryBudget`.** The plan's letter
says it should; `compact` counts its own `tool_call_attempts` instead.
Deliberate — `RetryBudget::retry` only retries transient network and server
failures and refuses everything else, so a model answering with a tool call
would fall straight through it and abort the compaction on the first offence.
The separate counter is bounded by `COMPACT_TOOL_CALL_ATTEMPTS` and is now
covered by `compaction_gives_up_on_a_model_that_only_ever_calls_tools`.

**"Logged AND persisted" has no log to write to.** `hrdr-agent` takes no
`tracing` or `log` dependency at all, and adding one for a single line is not
worth a dependency the project has otherwise done without. The transcript is the
log: every compaction emits `AgentEvent::Notice(report.notice())`, and the
trigger is persisted with the summary itself as
`MessageOrigin::Summary(reason)`, so a resumed session still knows why its
history was replaced.

## Declined

**Nightly live prompt-cache CI job — declined 2026-12-09.** The counters
`AgentUsage::cache_hit_rate` feeds are reported, tested and readable, but every
test drives them from mocked usage figures — nothing in CI proves a real
provider serves a real hit (`CompactionReport`'s own doc notes that proving it
needs a live key and two sequential requests). Adding a provider API key as a CI
secret and a nightly job running an `#[ignore]`d live integration test was
declined by the owner on 2026-12-09: the owner will verify cached token counts
locally against their own `hrdr` setup (with DeepSeek logged in). Until a live
automated check exists, local verification and the session rate in `/cost` are
what catch a prompt-cache regression.

## Wrap-up overflow

Giving the wrap-up its own once-only flag was tried and declined 2026-10-20: the
first compaction already summarized everything before the current turn, which
compaction keeps verbatim, so the second one has nothing to shrink and the turn
errors anyway ("too large to compact … nothing left to shrink"). Only a mid-turn
steer adds a turn a second compaction could fold. Re-confirmed 2026-12-23:
accept the error.

## Behaviour by design

- **From the 2026-08-06 correctness pass:** `context_after` (`compaction.rs`) is
  a ~4-bytes/token local estimate, not a provider reading; the post-compaction
  gauge drifts from the provider's real `prompt_tokens` (the estimator
  deliberately under-counts).

- **Auto-compaction delays the reply, not the message.** When a session opens a
  turn against a near-full context, the designed auto-compaction runs before the
  first request, so the submitted message appears immediately and the model's
  answer waits on the summarization call. Intended; noted because it reads as a
  hang.

- **A queued `/compact` runs in order with the messages around it.** Typed while
  the session is busy, it runs once what was queued before it has had its turn,
  alone; messages sent after it wait for it and then get their own turn. This
  includes the idle cache-warming pass: a `/compact` typed during it runs when
  it ends, and the pass itself never starts while a `/compact` is queued.
  Back-to-back `/compact`s run once, with the later instructions, and cancelling
  the turn drops a queued `/compact` (provisional:
  [backlog](backlog/input-queue.md)). How the queue holds it:
  [messaging.md](messaging.md), "Owner queue".

- **`compaction_tail_start` charges the newest turn against the preserve
  budget** (`compaction/cut.rs`): `tokens` accumulates newest-first, so once the
  newest turn alone exceeds `preserve_recent_tokens` it breaks at the first
  older turn and no older turns are kept even if tiny. Kept as the documented
  walk (decided 2026-12-23); revisit only if a large newest turn is seen to
  starve the tail.

## Memory nudges before compaction and on an interval

Two kinds of `MessageOrigin::Nudge` reminder, pushed through
`Agent::push_user_message` the way the goal reminder and TODO nudge are, ask the
model to save durable facts with `memory_write` — user preferences, corrections,
decisions and gotchas, never what the repo, git history or `AGENTS.md` already
records:

- **Before compaction — a hard deadline, gated on the answer.** When
  `should_auto_compact` turns true, the agent holds `memory_write`, the
  failed-summarizer suppression (`Agent::self_compact_suppressed`, checked
  earlier in `Agent::maybe_self_compact`) is not holding, and the compaction
  would actually run (`Agent::compaction_would_run`: the history holds a head a
  summary would replace, and that summary clears the retry-growth headroom
  `Agent::compact` also requires), `Agent::maybe_self_compact` pushes
  `MEMORY_PRE_COMPACTION_NUDGE` and returns, holding compaction off. The text
  reads as the harness (`[Harness: …]`) rather than the user and is a hard
  deadline: in this reply, call `memory_write` before any other tool call, or
  reply with no tool call when there is nothing to save.
  - **The gate** (`pre_compaction_memory_nudge_step`,
    `pre_compaction_nudge_answered` in `compaction/trigger.rs`): compaction
    waits for the model's answer — a `memory_write` or `memory_edit` tool call,
    or an assistant reply with no tool calls at all. A reply that only called
    other tools is not an answer: the reminder is pushed again and compaction
    stays held.
  - **The cap:** `PRE_COMPACTION_NUDGE_MAX_ROUNDS` bounds the wait — at most
    that many reminders in one cycle, after which compaction runs regardless, so
    a model that never answers cannot delay compaction forever.
  - The agent's own state (`Agent::compaction_memory_nudge`: how many reminders
    were pushed and where the last copy ends in the history) drives the gate,
    and is cleared when a compaction replaces the history (`Agent::compact`) or
    the conversation is cleared or replaced (`Agent::clear`,
    `Agent::set_messages`). Never reset per turn. `compaction_would_run` asks
    the two questions `Agent::compact` itself refuses on (`compaction_cut` in
    `compaction/cut.rs` and the headroom check in
    `Agent::compaction_buys_headroom`), so a compaction that would return
    `nothing_to_do` is not announced. It judges the history as it stands, before
    the dangling tool-call repair `Agent::compact` runs ahead of its own cut, so
    a dangling assistant `tool_calls` message can still put the two a stub
    message apart.
  - **Dropped from the summary and the history.** The pre-compaction reminder is
    filtered out of the compaction summary input and out of the kept-verbatim
    tail (`Agent::compact`, via `is_pre_compaction_nudge`), so the summarizer
    never writes a reminder about a history that is gone into the new summary
    and the resumed session never carries the reminder itself. It was pushed in
    the last round or two, so dropping it gives up only the cached prefix from
    there on.
- **On an interval** — a mid-turn wall-clock reminder in the turn loop beside
  the goal reminder, behind `memory_nudge_timeout_secs`
  (`HRDR_MEMORY_NUDGE_TIMEOUT_SECS`, default 1800 seconds, `0` disables the
  interval reminder only; see
  [configuration.md](configuration.md#memory-reminders)). The timer starts with
  the turn and resets whenever a memory nudge is sent, the pre-compaction one
  included. Its wording stays soft and has its own template (`memory_nudge` in
  `turn_loop.rs`), no longer shared with the pre-compaction reminder.

Both are gated on `memory_write` being registered — the same check
`memory_section` in `crates/hrdr-agent/src/prompt.rs` makes — so any agent whose
tool set has no `memory_write` (memory disabled, a read-only agent, jail mode)
is never told to call a tool it lacks. The compaction-input arithmetic
(`current_estimate`, `effective_prompt_tokens` and the `CompactionPolicy` build)
is computed once per round, so the nudge check and the compaction judge the same
reading.

**Known limit:** the held-off round can be defeated if that round's own request
overflows the window. Overflow recovery (`recover_context_overflow` in
`crates/hrdr-agent/src/turn_loop/request.rs`) compacts in that same round, so
the history can be replaced while the model only saw the nudge in a request the
provider rejected. Rare — the reserve plus the trigger's headroom usually leaves
room for the nudge round — but the model then compacts without having had its
chance to answer the nudge.
