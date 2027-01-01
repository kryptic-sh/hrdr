# Shared transcript core across TUI, hub PWA and future renderers

Raised 2026-12-20.

**Open:** unify transcript behavior and structure in a pure Rust core consumed
natively by the TUI and compiled to WebAssembly for the hub PWA (and future
desktop/mobile renderers); only rendering/UI interaction stay bespoke. Landed
(2027-01-01): `hrdr-transcript`'s entry model, reducer and queries; the stamped
`Event` and clock-free reducer; per-agent `StampSource` and producers; `Record`
and its fold; the durable stamped records; `hrdr run --json`'s canonical
`seq`/`at_ms`; display Slices A and B; Slice 3 (the TUI consumes the unified
activity view model); and Slice 4 S4-A (the `hrdr-transcript-wasm` bridge crate
and the checked-in WASM artifact pipeline). Left: the storage seam, S4-B
(CSP/MIME serving, service-worker versioning, the PWA loader and browser tests),
display Slice C (`/export`'s `conversation_to_markdown`/`conversation_to_json`
and person-facing `hrdr run` strings clean through `strip_for_display`; today
only `acp/server/translate.rs` calls it outside `hrdr-transcript`), a cross-UI
parity fixture gate, and hub durable transcripts in the same session
format/JSONL records (hub protocol stays transport, not a second durable
format). The PWA still folds its own stream in JavaScript.

**What it takes:** finish [transcript-core](../plan/transcript-core.md) slices;
see [transcript-core](../plan/transcript-core.md) and `docs/transcript-core.md`
for the inventory, measurements, decisions and durable file contract. Owner goal
(2027-01-01): the hub UI is a front-end shell over the core transcript shared
with the TUI — [hub.md](../hub.md#goal).
