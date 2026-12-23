# No reasoning stats when a model emits no reasoning text

Raised 2026-12-20.

**Open:** show reasoning token count and/or duration for models that report
reasoning without text (for example Claude), alongside the reasoning text
rendering. The TUI already shows `N reasoning` in the turn stats line when the
provider reports tokens; the PWA handles only `reasoning_delta`, and no duration
is shown anywhere. Open decision 5 in plan 21 (duration semantics: `took_ms`
from deltas vs `decode_ms` as round time vs omit) may still need the owner's
call.

**What it takes:** plan 21 Slice 11 plus the duration semantics decision.
