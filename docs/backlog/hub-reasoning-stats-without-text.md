# No reasoning stats when a model emits no reasoning text

Raised 2026-12-20.

**Open:** show reasoning token count and/or duration for models that report
reasoning without text (for example Claude), alongside the reasoning text
rendering. The TUI already shows `N reasoning` in the turn stats line when the
provider reports tokens; the PWA handles only `reasoning_delta`, and no duration
is shown anywhere. Duration semantics are decided
([plan 21](../plan/21-hub-tui-parity.md) decision 4, owner 2026-12-26): provider
reasoning tokens plus measured duration.

**What it takes:** [plan 24](../plan/24-transcript-core.md)'s stamped `Event`
and display Slice B, then [plan 21](../plan/21-hub-tui-parity.md) Slice 11 and
PWA on the WASM core view ([plan 28](../plan/28-agent-seam.md) slice 5.3), with
Open decision 5's duration semantics.
