# CI does not check the minimum Rust version

Raised 2026-12-26.

**Open:** the workspace declares `rust-version = "1.99"`, but CI builds only on
the current stable toolchain (and nightly for fuzzing). Clippy's
`incompatible_msrv` reports a standard library item newer than the declared
version, but not in test code, and it is no proof that the workspace builds on
1.99. The first to find a gap would be somebody who installs from source on
1.99.

**What it takes:** a job, or a step in the `linux` job, that runs both checks on
1.99: `cargo check --workspace --all-targets --all-features --locked`, and
`cargo check -p hrdr-transcript --target wasm32-unknown-unknown --locked` after
adding that target to the 1.99 toolchain. That leaves code gated to Windows or
macOS unchecked; covering it takes the same workspace `cargo check` in the
`windows` and `macos` jobs.

**Evidence:** `rust-version` in the root `Cargo.toml`;
`.github/workflows/ci.yml`. The workspace `cargo check` passed by hand on 1.99.1
on 2026-12-26 (#46); the wasm one has not been run on 1.99.
