# Transcript core owner decisions

Raised 2026-12-21 (plan 24). Design, measurements and decided calls, the hub's
backfill and its status for a lost node among them, are in
[transcript-core.md](../transcript-core.md).

**Open:** whether a TUI can open a session that the hub stored, by downloading
it or through a shared root on one machine.

**What it takes:** an owner answer, then align the plan 24 slices with plan 21's
durable store and wire work.

**Options:** a download works across machines but makes a second copy, which
needs a rule for which side is authoritative
([hub parity decision](hub-parity-open-decisions.md) 3); a shared root makes no
copy but works on one machine only.
