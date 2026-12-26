# Steer naming and the two wire formats

Raised 2026-12-20; decided 2026-12-23: clean pre-1.0 break — rename both formats
and no alias.

**Open:** internal names still call a queued user message a steer
(`hrdr_agent::Steer`, `into_steer`, `AgentEvent::Steered`,
`Agent::drain_steering`), and two formats carry it: `hrdr run --json`'s
`{"type":"steer"}` event (`event_json`) and the sub-agent transcript record
`{"t":"steered"}` (`Record::Steered`). Rename both wire formats as a clean break
(old sub-agent transcripts stop loading; pre-1.0 rule), then rename the symbols
and update tests/docs, including the `steer` event line in
`docs/sessions.md#headless-runs`. The old text suggested `input` for the new
name; no new name is fixed.

**What it takes:** one rename/format slice, no alias kept.
