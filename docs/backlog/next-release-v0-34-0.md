# Release gate for v0.34.0

Raised 2026-12-23 (owner decision; supersedes the earlier “next cut waits until
tiers 1 and 2 have all landed”).

**Open:** the next cut (`v0.34.0`) goes out once the owner's release conditions
are met and CI is green. After the cut, update the local install with `paru`
(`hrdr-bin`, already the only install) without restarting the running session or
hub (the owner restarts it).

**What it takes:** meet the conditions, run the full gate/CI, then cut the
release per the release rules. The priority queue in the backlog README remains
the work queue.
