# The verification ledger keeps only the strongest check in a chained command

2026-12-31.

**Open:** `VerificationLedger::record` (`crates/hrdr-tools/src/verification.rs`)
classifies a shell call with `classify`, which reduces the command's `segments`
to the single strongest `(kind, scope)` (`max_by_key` over `is_whole` and
`kind_rank`). A session that runs its gate in one call —
`cargo fmtv --check && cargo clippy … && cargo check … && cargo nextest …` —
records only the test (or build) run, so the formatter and linter passes vanish.
The next `git commit` then carries a false note:
`[verify] committed, but no project-wide format run is recorded since your last source edit …`
even though the format check passed in the same command. Seen three times in one
session (twice naming only format, then format and test).

**What it takes:** in `VerificationLedger::record`, classify every segment and
record each recognised run (or mark each kind whole at the current epoch),
keeping `classify` for callers that want one answer.

Related:
[gate-command-split-at-quoted-pipe](gate-command-split-at-quoted-pipe.md),
[verify-cargo-alias-format](verify-cargo-alias-format.md).
