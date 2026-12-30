# The CI gate command is cut at a `|` inside quotes

2026-12-31.

**Open:** `checks_in` (`crates/hrdr-tools/src/gate.rs`) splits each CI `run:`
line with `verification::segments`, which splits on bare `|`, `&` and `;`
regardless of quoting (as do `classify` and `is_git_commit`). hjkl's CI nextest
step ends in `-E '(package(hjkl-bonsai) | package(hjkl-syntax) | …)'`, so the
gate check is recorded as the fragment before the first pipe —
`cargo nextest run … -E '(package(hjkl-bonsai)` — and the `[verify]` hint prints
that as the command to run: it does not parse as written. The token-subset match
in `Gate::matched` still matches the real invocation only because the fragment's
tokens are a prefix of the real argument's tokens.

**What it takes:** make `segments` (or at least `checks_in`) quote-aware so
`|`/`&`/`;` inside single or double quotes stay in the command; add a case with
a `-E 'a | b'` argument.

Related: [verify-cargo-alias-format](verify-cargo-alias-format.md),
[verify-ledger-chained-checks](verify-ledger-chained-checks.md).
