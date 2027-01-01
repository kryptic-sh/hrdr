# The hub replay rings have no aggregate memory budget

2027-01-01

**Open:** each hub session's replay ring is bounded by
`DEFAULT_HUB_REPLAY_CAPACITY` and `DEFAULT_HUB_REPLAY_MAX_BYTES`
(`HubSessionRecord`'s `replay`/`replay_max_bytes`, `hub/server/store.rs`), but
nothing bounds the total across sessions. Measured on 2027-01-01 (method and
numbers in [Hub cost under load](../performance.md#hub-cost-under-load)): one
session filled to its entry cap held 500 entries / 8,268,000 bytes, under
`DEFAULT_HUB_REPLAY_MAX_BYTES`, with a 21.6 MB RSS delta; 200 connected sessions
at ~100 kB of replay each held 19,955,350 bytes with a 79.5 MB RSS delta. After
all 200 went offline, `evict_excess_offline_sessions` kept
`HUB_MAX_OFFLINE_SESSIONS` records, still holding 12,773,690 bytes of replay;
`mark_connection_offline` (`hub/server/state.rs`) retains the ring and RSS does
not fall, likely because the allocator keeps the freed memory. The ceiling is
the product of the caps: connected `DEFAULT_HUB_MAX_CONNECTED_SESSIONS` and
offline `HUB_MAX_OFFLINE_SESSIONS` parent records, each with its own ring up to
`DEFAULT_HUB_REPLAY_MAX_BYTES` (8 MiB), plus
`HUB_MAX_CHILDREN_PER_SESSION × HUB_CHILD_REPLAY_MAX_BYTES` per parent for
sub-agent views — no global budget.

**What it would take:** decide the policy, then add a memory regression test
that holds many sessions offline and asserts the retained replay bytes and
session count stay under the chosen budget. Options:

- keep the rings as they are and document the ceiling in
  [docs/hub.md](../hub.md) (no code change);
- cap an offline session's replay ring (drop or shrink it when the session goes
  offline; a PWA that reconnects to an offline session then gets a `gap` or
  reset notice and less replay);
- add a global replay-byte budget across sessions that evicts or shrinks the
  oldest session rings when exceeded;
- lower the default per-session cap and expose it as a hub CLI option (the
  fields already exist on `HubServerConfig` in `hub/server/config.rs`).
