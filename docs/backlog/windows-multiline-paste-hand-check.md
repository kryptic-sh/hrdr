# Windows multiline paste: the owner's hand check

Raised 2026-10-15.

**Open:** paste and type multiline text in a real Windows Terminal and a classic
console to confirm the fix (`58b2c631`). CI covers only ConPTY, so crossterm's
inbox-console reader is uncovered.

**What it takes:** owner manual check on Windows.

**Options:** run the hand check on a real Windows Terminal and a classic
console, or accept the ConPTY-only coverage.

**Recommendation (not an answer):** run the check — CI covers only ConPTY, so
crossterm's inbox-console reader is uncovered.

**Evidence:** `apps/hrdr/tests/tui_pty.rs`, `docs/testing.md#coverage-gaps`.
