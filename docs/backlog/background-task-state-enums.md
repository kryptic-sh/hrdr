# Run state split across overlapping fields

Raised 2026-12-20.

**Open:** `BackgroundTask` has `done`/`cancelled`/`delivered` booleans (status
derived), and `PersistedBackgroundTask.kind`/`command_type` are strings
hand-mirroring `BackgroundKind`/`ShellCommandType`. Replace the overlapping
booleans with a derived state and the stringly persisted kinds with enum-typed
kinds; adjust serialization and tests.

**Evidence:** `crates/hrdr-tools/src/background.rs`,
`crates/hrdr-agent/src/session/state.rs`.
