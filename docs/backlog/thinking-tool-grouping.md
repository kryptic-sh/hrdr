# Group thinking and tool calls into transcript sections in the hub PWA

Raised 2026-12-20 (decisions 2026-12-21).

**Open:** the hub PWA's transcript folding and rendering still constructs its
own thinking/tool items instead of consuming the shared `hrdr-transcript`
activity view model (via WebAssembly), so the unified sections can diverge
between the TUI and the PWA. Consume the canonical transcript records from the
hub wire, history pages, backfill and the offline cache, folded by the core,
with Svelte components as rendering-only; see
[transcript-core](../plan/transcript-core.md) for the WASM/PWA consumption work.

**Decided (owner, 2026-12-21; recorded in
`docs/transcript-core.md#decisions`):** `edit`/`replace` keep breaking a section
and render in full; the summary counts distinct paths for the built-in file
tools (a path extractor per tool) and calls for everything else; thinking time
comes from the per-record time every record carries.
