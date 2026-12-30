# Project cargo aliases (`cargo fmtv`) are invisible to the check classifier

2026-12-31.

**Open:** `classify_segment` (`crates/hrdr-tools/src/verification.rs`) knows
`cargo fmt` and `cargo format`, not cargo aliases from `.cargo/config.toml`. A
project whose `.cargo/config.toml` defines
`fmtv = "fmt --all -- --config imports_layout=Vertical"` and whose AGENTS.md and
CI format with `cargo fmtv --check` gets no classification for that command. The
CI gate parser (`gate.rs` `checks_in`) drops the project's format check from the
gate, the ledger never records a format pass for it, and the `[verify]` note
asks for a "project-wide format run" after a session ran the exact command its
project mandates.

**What it takes:** read `[alias]` from `.cargo/config.toml` (and `CARGO_HOME`'s)
when classifying `cargo <subcommand>` and classify the alias target instead; add
a test with a fmtv-style alias.

Related:
[gate-command-split-at-quoted-pipe](gate-command-split-at-quoted-pipe.md),
[verify-ledger-chained-checks](verify-ledger-chained-checks.md).
