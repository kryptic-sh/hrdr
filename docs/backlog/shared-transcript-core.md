# Shared transcript core across TUI, hub PWA and future renderers

Raised 2026-12-20.

**Open:** unify transcript behavior and structure in a pure Rust core consumed
natively by the TUI and compiled to WebAssembly for the hub PWA (and future
desktop/mobile renderers); only rendering/UI interaction stay bespoke. Nothing
beyond Slice 2a-1 landed: `hrdr-transcript` exists (entry model, reducer,
queries, wasm32 check) but `Record` and its fold are next, the core still reads
the clock, the PWA has its own JS stream core, and the hub writes no durable
TUI-format transcript. The core owns entry folding, stable ids, grouping
(thinking + tool activity), summary computation, timing/restoration, and view
data; add a WASM embed/CSP/service-worker path, a cross-UI parity fixture gate,
and hub durable transcripts in the same session format/JSONL records (hub
protocol stays transport, not a second durable format).

**What it takes:** finish [transcript-core](../plan/transcript-core.md) slices;
see [transcript-core](../plan/transcript-core.md) and `docs/transcript-core.md`
for the inventory, measurements, decisions and durable file contract.
