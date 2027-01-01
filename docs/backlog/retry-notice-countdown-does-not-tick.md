# The retry notice's countdown never moves

2027-01-01

Owner report (observed on a sub-agent that got rate limited):

`rate limited (HTTP 429) — retrying in 31s (attempt 2/10)`

The time never counts down — the notice is frozen text.

## Why

`RetryBudget::retry` (`crates/hrdr-llm/src/retry.rs`) calls its `report`
callback **once, before sleeping** ("so a frontend shows 'retrying in 60s' at
the start of the wait"), and the turn loop turns that into one
`AgentEvent::Notice` (`crates/hrdr-agent/src/turn_loop/request.rs`:
`"{} — retrying in {} (attempt {}/{})"`). The TUI renders a Notice as a static
transcript/status line, so the seconds printed are the wait as it was when the
retry began; nothing ticks and the line never updates or clears.

## What it would take

- Make the wait a live thing the frontend can count down: either a retry state
  the TUI draws on its ticking line (it already has the header clock / spinner
  for `TurnStats`), counting down to the retry and turning into the attempt when
  it fires, or a repeatable Notice event (`retrying in 31s`, then 30, …) the
  renderer replaces in place.
- Keep the static notice for non-TUI frontends (`hrdr run`, hub) working, or
  give them the live event too (same seam — one shared representation).
- The line should clear or become the succeeded attempt's normal state when the
  retry lands, and stay/announce the final failure when the budget is spent.
- Tests: the retry state carries the remaining wait and updates as it elapses
  (fake clock); the TUI renders the remaining seconds, not the initial delay.
