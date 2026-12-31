# Group thinking and tool calls into transcript sections in the hub PWA

Raised 2026-12-20 (decisions 2026-12-21).

**Open:** the hub PWA's transcript folding and rendering still constructs its
own thinking/tool items instead of consuming the shared `hrdr-transcript`
activity view model (via WebAssembly), so the unified sections can diverge
between the TUI and the PWA. Consume the canonical transcript records from the
hub wire, history pages, backfill and the offline cache, folded by the core,
with Svelte components as rendering-only; see
[transcript-core](../plan/transcript-core.md) for the WASM/PWA consumption work.

**Owner requirement (2026-01-01):** the hub must show the same summary-style
lines as the TUI: the model's messages stay visible, while thinking, tool calls,
file reads and similar activity collapse into one compact summary line (e.g.
`Thought for 4s · ran 1 command · read 1 file`), which the user can tap or click
to expand into the full entries in original order. Match the TUI's
[`activity_summary_block`](../../crates/hrdr-tui/src/ui/tool_group.rs) and
`thinking_summary_lines` behaviour in
[`ui/mod.rs`](../../crates/hrdr-tui/src/ui/mod.rs), adapting touch/keyboard
interaction for web and mobile. See also
[hub mobile UX parity](hub-mobile-ux-parity.md).

**Decided (owner, 2026-12-21; recorded in
`docs/transcript-core.md#decisions`):** `edit`/`replace` keep breaking a section
and render in full; the summary counts distinct paths for the built-in file
tools (a path extractor per tool) and calls for everything else; thinking time
comes from the per-record time every record carries.
