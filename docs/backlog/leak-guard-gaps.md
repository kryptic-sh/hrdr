# Leak guard gaps: Windows `disallowed-methods` tripwire and empty `hrdr-scratch-<pid>-*` dirs

Raised 2026-09-15.

**Open:** two gaps in the leak guards:

- The Windows leak guard covers less than the others; a `clippy.toml`
  `disallowed-methods` entry for `dirs::home_dir` was earlier declined as naming
  a crate nothing here links. Decided 2026-12-23: add the entry now as a
  tripwire so a future `dirs` dependency is caught; no `clippy.toml` exists yet.
  What it takes: add `clippy.toml` with the `disallowed-methods` entry and a
  check that clippy honours it.
- Empty `hrdr-scratch-<pid>-*` dirs are left in the temp dir: one appeared in
  `TMPDIR` after runs of the hrdr-app lib tests (seen 2026-12-21 in private
  `TMPDIR`s of the `with_test_env` subset, empty), and the leak guard counts
  only non-empty `.tmp*` dirs, so it misses them. What it takes: find which test
  creates `hrdr-scratch-*` and whether its owner removes it, then decide whether
  the guard should also count `hrdr-scratch-*`.

**Evidence:** `docs/testing.md` (Windows leak guard, leak guard), `clippy.toml`
(absent).
