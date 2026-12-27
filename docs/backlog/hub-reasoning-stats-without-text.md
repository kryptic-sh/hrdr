# No reasoning stats when a model emits no reasoning text

Raised 2026-12-20.

**Open:** show reasoning token count and/or duration for models that report
reasoning without text (for example Claude), alongside the reasoning text
rendering. The TUI already shows `N reasoning` in the turn stats line only with
`/verbose`, when the provider reports tokens; the PWA handles only
`reasoning_delta`, and no duration is shown anywhere. Duration semantics are
decided ([hub-tui-parity](../plan/hub-tui-parity.md) decision 4, owner
2026-12-26): provider reasoning tokens plus measured duration.

**What it takes:** [transcript-core](../plan/transcript-core.md)'s stamped
`Event` and display Slice B, then [hub-tui-parity](../plan/hub-tui-parity.md)
Slice 11 and PWA on the WASM core view
([transcript-core](../plan/transcript-core.md) Slice 6), with decision 4's
duration semantics.
