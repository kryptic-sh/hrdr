# `apps/hrdr/src/main.rs` becomes a thin entry point

Raised 2026-12-22; decided 2026-12-23 as a normal refactor.

**Open:** split `run_main` at its steps (setup, hub/peer dispatch, config and
flag application, startup checks, the trust gate, and the per-command `match`)
into named functions, one per command arm, so `run_main` reads as the sequence.
Not a move: one behaviour-neutral commit, reviewed as a refactor, with the
existing CLI, trust-gate and headless tests unchanged and green.

**What it takes:** extract step functions; no behaviour change.
