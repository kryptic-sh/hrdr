# `cargo audit` / `cargo deny` cannot lock `~/.cargo/advisory-db` under `--sandbox write`

Raised 2026-12-22.

**Open:** the sandbox makes the package caches writable (`CARGO_HOME/registry`
and `CARGO_HOME/git`), but the advisory database directory is not among them, so
both tools fail on its lock; a coder worked around it with `--no-fetch` and a
temp copy.

**What it takes:** add `~/.cargo/advisory-db` and `$CARGO_HOME/advisory-db*` to
the writable package-cache roots in `sandbox/package_caches.rs`, with a test
like `write_mode_grants_the_package_caches`.
