# Sub-agent report context after main compaction

Status: **planned** — raised 2027-01-01 by the owner.

## Problem

When the main agent dispatches a sub-agent, the main context holds the
instructions that were sent. If the main agent compacts while the sub-agent is
running, those instructions can be summarized away. When the sub-agent finishes
and hands back its report, the main agent may no longer know what it asked the
sub-agent to do, so the returned summary alone is hard to act on.

**Rule (owner):** if the main agent has compacted since that sub-agent first
started, the result delivered back to the main agent by the `task` / agent tool
must include the prompts given to that sub-agent (so the main context knows the
original instructions and any follow-ups) **as well as** the sub-agent's end
summary. This makes sub-agent behaviour smoother after a main-session
compaction.

## Current plumbing (2027-01-01)

- `TaskTool` spawns a background sub-agent with an opening prompt
  (`crates/hrdr-agent/src/delegation/task_tool.rs`), and `worker.rs` sends the
  opening `Steer` plus any steered follow-up prompts to that run.
- On each settled stretch `publish_background_report`
  (`delegation/background.rs`) stores the report in the
  `hrdr_tools::BackgroundTask.result` row, bounded by
  `BACKGROUND_REPORT_MAX_BYTES` via `settled_report_text` (plus the
  `WRITE_HANDBACK_NOTE` for write-capable runs), and `drain_background` delivers
  it to the main agent. Undelivered stretches merge oldest-first and apply the
  budget once.
- Compaction happens in `Agent::compact` / the auto-compaction trigger
  (`crates/hrdr-agent/src/compaction.rs` and `compaction/trigger.rs`).
- Compaction tracking is planned in [session-stats](session-stats.md):
  per-compaction `compactions_at_ms` timestamps for the main session and every
  sub-agent (persisted so retained/restored runs keep timestamps; count is the
  list length).

## Design

- **Condition:** compare the main agent's `compactions_at_ms` with the
  sub-agent's first-start time. If at least one main compaction happened after
  the sub-agent first started, include the prompt history in the delivered
  result; if none happened, keep today's summary-only delivery. A compaction
  before the spawn does not trigger it. "First started" is the run's original
  spawn time, including retained-follow-up stretches of that run.
- **Prompt history:** record every prompt given to the sub-agent run in order:
  the opening task prompt and every steered follow-up prompt (with timestamps),
  persisted with the run so a retained or restored run can still produce the
  history. Include only prompts actually sent to that run; not main's unrelated
  history.
- **Result shape:** when triggered, the delivered result clearly separates the
  prompt(s) and the end summary, e.g. a `Sub-agent prompt(s):` section (each
  prompt labelled/ordered) followed by `Summary:` (the settled report text),
  keeping `WRITE_HANDBACK_NOTE` unchanged for write-capable runs. Keep the
  single `BACKGROUND_REPORT_MAX_BYTES` budget for the final delivery: preserve
  the summary and instructions as far as the budget allows, truncating middle
  content with an explicit note rather than silently dropping a prompt.
- **Delivery bookkeeping:** apply the context expansion consistently across
  settlements and merged undelivered reports; don't duplicate prompt sections
  when a report is re-delivered or a steered stretch settles; record the
  compaction baseline/condition per delivery. Sub-agent's own compaction history
  is tracked for observability (session-stats) and tests, but the trigger here
  is main's compaction since dispatch.
- **Surfaces/docs:** the main agent receives the expanded result; TUI/headless/
  hub report delivery paths show the same text; document in `docs/agents.md` and
  `docs/compaction.md` and add a `CHANGELOG.md` entry.

## Slices

1. **Record sub-agent prompt history and start marker.** Capture opening and
   steered prompts (ordered, timestamped) on the run and persist them with the
   sub-agent run/record needed at report time; record the run's first-start
   time. Tests: single prompt, multiple steers, retained stretch, restored run.
2. **Compaction-aware report assembly.** Wire main `compactions_at_ms` (from
   [session-stats](session-stats.md)) into report publication; when main
   compacted since first start, prepend/fold all prompts + end summary within
   `BACKGROUND_REPORT_MAX_BYTES`; handle no-compaction unchanged, multiple
   compactions, compaction before spawn, merged/delivered reports, follow-up
   stretches and budget truncation; tests for each.
3. **Docs, changelog and closeout.** Update `docs/agents.md`,
   `docs/compaction.md` and `CHANGELOG.md`; verify TUI/headless/hub delivery
   output; retire this plan when the slices land.

## Depends

- [Session metadata and lifetime stats](session-stats.md) Slice 2's main and
  sub-agent `compactions_at_ms` timestamps (count derived as its length).
- Existing delegation worker/task/background-report paths; no new external
  dependency.

## Done when

Main and sub-agent compactions are tracked with counts and timestamps, and a
sub-agent result delivered to the main agent after any main compaction since
that sub-agent started carries every prompt given to that run plus its end
summary within the report budget (and stays summary-only when no main compaction
happened).
