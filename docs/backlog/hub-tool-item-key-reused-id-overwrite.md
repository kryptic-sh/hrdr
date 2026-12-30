# Hub PWA reuses finished tool cards when a provider repeats tool-call ids

Raised 2026-12-30.

**Open:** `toolItemByKey` in `crates/hrdr-agent/web/hub/src/App.svelte` maps raw
provider tool-call `id` to the rendered card id and never retires finished calls
on `tool_end` or `turn_start`. Providers that number tool calls per request
(e.g. `call_0`, `call_1`) overwrite earlier finished tool cards in place on
later turns. (`hrdr-transcript`'s `open_tool` avoids this by matching only open
calls.)

**What it takes:** retire finished tool-call keys on `tool_end` (or move PWA
folding onto the shared `hrdr-transcript` core in `docs/plan/transcript-core.md`
Slice 6) and add a Vitest regression test with repeated `call_0` ids across
turns.

**Evidence:** `getOrCreateToolCard`
(`crates/hrdr-agent/web/hub/src/App.svelte`), `open_tool`
(`crates/hrdr-transcript/src/transcript.rs`).
