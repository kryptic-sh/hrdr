# File-size and duplication cleanups: files near 1,500 lines, headless tests past 3,000, `handle_connection` and TTL eviction

Raised 2026-12-23.

**Open:** two file-size/duplication items:

- Production files at or near the 1,500-line limit have not been checked for a
  second responsibility (`wc -l` on 2027-01-01): `hrdr-tui/src/app/session.rs`
  1716, `hrdr-agent/src/messaging/identity.rs` 1964 (its inline tests start at
  line 1502), `hrdr-agent/src/messaging/mod.rs` 1578 and
  `hrdr-agent/src/prompt.rs` 1576, all four past the limit, so each must be
  split; `hrdr-tools/src/memory.rs` 1474; `hrdr-agent/src/hub/client.rs` 1437;
  `hrdr-tui/src/ui/mod.rs` 1381. Read each for a second seam; split any that has
  one. `apps/hrdr/tests/headless.rs` is 4014 lines, past the 3,000-line
  test-file limit: split it by feature area, with the shared harness in its own
  module.
- `handle_connection` in `crates/hrdr-agent/src/messaging/network/listener.rs`
  is 367 lines (re-measured 2027-01-01); the eviction logic (`evict_expired`
  plus the capacity loop) is duplicated between `TokenStoreInner`
  (`network/loopback.rs`) and `ForwardedTransferMap` (`network/transfers.rs`).
  Split `handle_connection` at its payload/response steps and extract one shared
  bounded-TTL eviction helper both maps use.

**What it takes:** read and split each file along its seams; file moves land as
move-only commits, behaviour changes apart.
