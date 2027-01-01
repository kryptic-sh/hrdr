# The prompt promises shell guardrails that yolo mode turns off

2027-01-01

Reported by a peer hrdr session (2027-01-01): with the prompt's rule "hrdr
blocks blanket staging (`git add -A`, `git add .`) at the shell with a
corrective error" in force, `git add -A -- <pathspec>` ran and exited 0.
Reproduced in a scratch repository.

**Cause:** not a gap in the rule's pattern — the regex does match `-A` after
`--`. `sandbox = "none"` (yolo) is the explicit no-guardrails mode and skips
every built-in guardrail, pinned by
`yolo_shell_skips_builtin_guardrails_but_write_mode_keeps_them`
(`crates/hrdr-tools/src/tools/shell/tests.rs`). The prompt text is what is
wrong: it promises a block that cannot fire in the mode the session is in.

**Open:** either the prompt should state that the git rules apply only when a
sandbox/approval mode is active, or a safety rule like blanket staging should
keep blocking under yolo while the foot-gun approvals stay off. Owner's call.

**Evidence:** `yolo_shell_skips_builtin_guardrails_but_write_mode_keeps_them` in
`crates/hrdr-tools/src/tools/shell/tests.rs`, the blanket-staging rule in
`crates/hrdr-tools/src/guardrails.rs`, the prompt sentence in the shell section
(`crates/hrdr-tools/src/tools/shell/interpreter.rs`).
