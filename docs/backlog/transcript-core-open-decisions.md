# Open a session stored by the hub in the TUI

Raised 2026-12-21 ([transcript-core](../plan/transcript-core.md)). Design,
measurements and decided calls, the hub's backfill and its status for a lost
node among them, are in [transcript-core.md](../transcript-core.md).

**Open:** nothing downloads a stored session yet.

**Decided (owner, 2026-12-26):** a TUI opens a session that the hub stored by
downloading it, which works across machines.

**What it takes:** the hub's durable store first. A download is a second copy,
so it needs the rule for which side is authoritative (history moves with a
renamed session, [hub-tui-parity](../plan/hub-tui-parity.md)).
