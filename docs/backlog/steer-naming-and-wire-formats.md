# Steer naming and the two wire formats

Raised 2026-12-20; decided 2026-12-23: clean pre-1.0 break — rename both formats
and no alias.

**Open:** internal names still call a queued user message a steer
(`hrdr_agent::Steer`, `into_steer`, `AgentEvent::Steered`,
`Agent::drain_steering`), and two formats carry it: `hrdr run --json`'s
`{"type":"steer"}` event (`event_json`) and the sub-agent transcript record
`{"t":"steered"}` (`Record::Steered`). Rename both wire formats as a clean break
(old sub-agent transcripts stop loading; pre-1.0 rule), then rename the symbols
and update tests/docs, including the `{"type":"steer","text":…}` line in
[Headless runs](../sessions.md#headless-runs) (`docs/sessions.md`) and the
`event_json` arm in `apps/hrdr/src/headless.rs` that emits it. The old text
suggested `input` for the new name; no new name is fixed.

**What it takes:** one rename/format slice, no alias kept.
