# Session metadata and lifetime stats

Status: **planned** — raised 2027-01-01 by the owner. Track the session's
rebirth count in its metadata file, and audit the other lifetime stats that
belong beside it and in the session stats surfaces.

## Current metadata and stat surfaces (audit 2027-01-01)

The durable session file is `<id>.json` (`Session` in
`crates/hrdr-agent/src/session/mod.rs`, with the flattened `SessionState` in
`session/state.rs`); its `.jsonl` transcript is separate and append-only. What
the file already keeps:

- **Timestamps/lifecycle:** `created`, `updated` (Unix seconds, wrapper fields),
  `turn_in_progress`, `failed_turn` (`error`, `failed_at_ms`, `attempts`,
  `next_try_at_ms` — only the current failure streak), `clean_shutdown`,
  one-shot `continuation`.
- **Identity/settings:** `name`, `named_by_user`, `read_only`, `jailed`,
  `profile`, `hub_id`, `model`, `base_url`, `cwd`.
- **Usage:** `usage` (`AgentUsage`): `tokens_in`, `tokens_out`, `cost_usd`,
  `cost_partial`, `own_cost_usd`, `own_cost_partial`, cache read/write/measured
  tokens, last prompt/completion tokens, `context_window`; live provider quota
  snapshots are deliberately not persisted.
- **Conversation/work:** `messages`, `todos`, `goal`, `attachments` refs,
  `subagent_runs`, `last_id`, `acp_session`.
- **Listing:** `SessionMeta` exposes only id, name, cwd, updated, model, path
  and error.

Live-only or elsewhere (do not duplicate as raw counters): per-turn `TurnStats`
timing/token line, `/usage` Session summary (cost, main tokens/context,
sub-agent rows), status-line JSON fields (cost/cache/subagents/ quota), the
provider usage ledger (account spend), and transcript entries.

What is missing from the metadata file as session lifetime stats:

| Candidate                                                                                       | Value                                                                                      | Keep in `SessionState`?                              |
| ----------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------ | ---------------------------------------------------- |
| `rebirth_count` (+ `last_rebirth_at`)                                                           | owner request; how many successful rebirths this session used                              | yes — requested                                      |
| `resume_count` (+ `last_resumed_at`)                                                            | how many times a saved session was reopened; distinguishes fresh from resumed use          | yes                                                  |
| `turn_count`, `completed_turns`, `failed_turns`, `cancelled_turns` (+ `total_turn_duration_ms`) | lifetime activity; current `failed_turn.attempts` resets on success and cannot answer this | yes                                                  |
| `prompt_count`, `steered_count`                                                                 | user messages sent into the session, including mid-turn steering                           | yes                                                  |
| `compactions_at_ms` (per agent: main + each sub-agent)                                          | timestamp of every compaction; total count is `len(compactions_at_ms)`                     | yes — required by the sub-agent report context logic |
| `tool_call_count`, `tool_error_count`                                                           | tool usage/error totals across turns                                                       | yes                                                  |
| `model_call_count`                                                                              | number of model API calls (tokens/cost are already in `usage`)                             | yes                                                  |
| `subagent_spawn_count`                                                                          | lifetime delegated runs, since `subagent_runs` can be pruned/changed                       | yes                                                  |
| `model_switch_count`                                                                            | how often `/model` changed identity in this session                                        | yes (low priority)                                   |
| `goal_set_count`                                                                                | how often a goal was created                                                               | optional/low value                                   |
| attachment count/bytes, message counts                                                          | derivable from existing refs/messages                                                      | no — avoid duplicate state                           |
| provider quota/rate limits, per-turn timing history                                             | stale or transcript-owned                                                                  | no                                                   |

## Design

- Add `#[serde(default)] pub stats: SessionStats` to `SessionState` with zero
  defaults so old files load unchanged and omitted when all zero
  (`skip_serializing_if`), keeping existing files byte-identical until a counter
  moves. Every field is a plain `u32`/`u64` counter or Unix timestamp in ms/secs
  with its unit in the name where needed.
- **Rebirth count:** increment `stats.rebirth_count` once when
  `App::perform_rebirth_exit` (`crates/hrdr-tui/src/app/rebirth.rs`) records an
  accepted rebirth and saves through the graceful-exit path; roll it back with
  `continuation`/`clean_shutdown` if the save fails. A refused precondition or
  failed save never increments. Record `last_rebirth_at` at the same point.
  Persisted through the existing save; resumed by the new process unchanged.
- **Resume count:** increment on an actual adoption of a saved session
  (`resume`, auto-resume, fork? fork starts a new session and gets zeroed
  lifetime stats), not on a fresh session; state whether rebirth's explicit
  resume counts (proposed: yes, the new process adopts the session).
- **Counter updates at single chokepoints:** turns at the host/turn lifecycle
  completion path (completed/failed/cancelled, duration), prompts/steering at
  the input-queue delivery/admission path, compactions at the compaction
  completion path, tool/model calls at the registry/event fold that already
  records usage, subagent spawns where the run record is created. Update tests
  at each chokepoint, not ad hoc in frontends.
- **Compaction tracking (owner, 2027-01-01):** track the main session AND every
  sub-agent by the timestamp of each compaction (`compactions_at_ms`, capped or
  bounded like other retention records) — **no separate stored counter**; total
  count is `len(compactions_at_ms)`, and never only the last timestamp. Main's
  timestamps live in `SessionState.stats`; each sub-agent's compaction
  timestamps are recorded in its own durable run record/snapshot (so a retained
  or restored run keeps them for
  [sub-agent report context](subagent-compaction-context.md)); compaction
  completion includes auto, manual `/compact`, cache-expiry compaction and
  summarizer retries as one logical compaction per completed compaction. The
  report-context logic compares main's `compactions_at_ms` against a sub-agent's
  start time, so the timestamps must be preserved across saves/rebirths and not
  reset by compaction itself.
- **Reset policy:** `/clear` keeps session-identity lifecycle counters
  (`rebirth_count`, `last_rebirth_at`, `resume_count`, `last_resumed_at`) and
  resets conversation-scoped counters alongside `usage`; `/new` and `fork` start
  a fresh session with zero stats. State this explicitly in `docs/sessions.md`
  and test it. Rebirth preserves all counters.
- **Session stats surfaces:** add a compact session-history line to the `/usage`
  Session summary (only fields that are meaningful/nonzero, e.g.
  `turns N · rebirths N · resumes N · compactions N · subagents N · tools N (errors N)`)
  and flat additive status-line JSON keys (`turn_count`, `completed_turn_count`,
  `failed_turn_count`, `cancelled_turn_count`, `prompt_count`, `steered_count`,
  `compaction_count` (derived from `compactions_at_ms.len()`),
  `tool_call_count`, `tool_error_count`, `model_call_count`,
  `subagent_spawn_count`, `rebirth_count`, `resume_count`; timestamps where
  useful as `*_at_ms`/Unix secs per existing convention). Add
  `agent_usage`/`/usage` docs and hub session metadata only where the figure is
  useful; do not duplicate `usage` counters.
- **Schema ownership:** `SessionState` remains owned by
  `crates/hrdr-agent/src/session/state.rs`; the hub/durable format follows via
  [transcript-core](transcript-core.md) Slice 2/5. Keep old-file reading
  compatible (defaults, no version bump needed; no migration before 1.0).

## Slices

1. **Rebirth count and the `SessionStats` shell.** Add `SessionStats` with
   `rebirth_count`/`last_rebirth_at` (the struct ready for later counters),
   serialization/defaults, `perform_rebirth_exit` increment + rollback on save
   failure, tests (old file reads zero, successful rebirth increments and
   persists, refused/failed rebirth does not, second rebirth increments again),
   and show `rebirths: N` in the `/usage` Session summary. Depends on
   [transcript-core](transcript-core.md) Slice 2's session-file work landing
   first to avoid conflicting edits in `session/state.rs`/`session/mod.rs`.
2. **Turn, input, compaction and tool/model counters.** Wire
   `turn_count`/`completed_turns`/`failed_turns`/`cancelled_turns`/
   `total_turn_duration_ms`, `prompt_count`/`steered_count`, main AND sub-agent
   `compactions_at_ms` (every compaction's timestamp, persisted for each agent;
   count derived as its length), `tool_call_count`/`tool_error_count`, and
   `model_call_count` at their single chokepoints, with the `/clear`/`/new`/fork
   reset rules and tests at each point (including multiple compactions,
   sub-agent compaction records, resume/rebirth persistence).
3. **Resume, subagent and model-switch counters + stats surfaces.** Add
   `resume_count`/`last_resumed_at`, `subagent_spawn_count`,
   `model_switch_count`, wire them, extend the `/usage` Session history line and
   additive status-line JSON keys, and document them in `docs/sessions.md`,
   `docs/tui.md` and the status-line/tool docs. Include hub session metadata if
   it reads the same fields; keep everything optional for old sessions.
4. **Closeout.** Audit tests for old files/round trips, count every surface,
   update `CHANGELOG.md`, and retire this plan once all slices land; record
   remaining candidates/decisions in `docs/sessions.md`.

## Done when

`rebirth_count` is persisted in the session metadata file, every accepted
rebirth increments it exactly once and failed/refused rebirths do not, the
audited lifetime counters are persisted with old-file compatibility and reset
rules tested, compaction timestamps (with count derived from their length) are
tracked for the main session and every sub-agent, and `/usage` plus the
status-line payload expose the session history stats without duplicating
existing usage or provider-quota fields.
