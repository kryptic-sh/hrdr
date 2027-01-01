# The activity summary line shows a spinner and in-progress work

2027-01-01

Owner (2027-01-01): the collapsed activity summary line **does not need a
spinner** and **should only show what is already done** — the dedicated
running-turn line shows what the model is doing right now
(`tui-running-line-descriptive.md`).

Today `DynamicBody::Activity` (`crates/hrdr-tui/src/ui/assembly.rs`, ~420-452)
picks the line's mark: the animated spinner (`frame`, warn colour) while
`summary.running`, else `✓`/`✗`. The text comes from the shared
`ActivitySummary` (`crates/hrdr-transcript/src/activity.rs`): progressive verbs
while a member runs (`running 1 command · reading 1 file`) and a live ticking
thought time from `thinking_since_ms` (`live_thinking_ms` → `Thinking for Ns`).

## What it would take

- **No spinner on the summary line.** Its mark reflects what is done so far (`✓`
  when the settled members succeeded, `✗` when one failed; nothing — or a
  neutral mark — while nothing has completed yet), never the running frame.
- **Text from completed members only.** Counts and the thought duration cover
  the settled members, in the past tense (`ran 2 commands`, `thought for 1m 32s`
  from settled durations); no progressive verb and no live ticking time for the
  member still running.
- Do it in the shared core (`hrdr-transcript/src/activity.rs`) so the TUI and
  the hub keep rendering the same summary (`docs/hub.md#goal`); update the
  core's tests that assert the live/progressive text and both renderers' tests.
- The running-line item carries the live "what is happening now" description.
