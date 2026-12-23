# Write-mode boundaries: temp dir, reads outside workspace, pre-flight

Raised 2026-07-27.

**Open:** three `write`-mode boundary calls:

- `std::env::temp_dir()` is granted whole, not just `session_scratch_dir()`;
  narrow it (compilers/tools writing `TMPDIR` would then need pointing there),
  or keep the whole temp dir writable.
- no curated read allow-list: a `write`-mode shell can still
  `cat ~/.ssh/id_rsa`; build an allow-list of paths outside the workspace it may
  read, or leave reads open with output redaction as the only guard.
- no shell-command pre-flight: decide whether one is wanted and what it should
  check before a command runs (the EROFS note already names the remedy:
  `sandbox_writable_roots`, `--sandbox-writable-root`, `!command`).

**What it takes:** three decisions; each changes sandbox policy/tests or docs.

**Options:** narrow the temp dir or keep `std::env::temp_dir()` writable whole;
build a curated read allow-list or leave reads open with output redaction; add a
shell-command pre-flight or not.

**Recommendation (not an answer):** keep the whole temp dir writable (tools
expect `TMPDIR`), leave reads open with output redaction as the sole guard, and
add no shell-command pre-flight — the EROFS note already names
`sandbox_writable_roots`, `--sandbox-writable-root` and `!command` as the
remedy.

**Evidence:** `hrdr-tools/src/sandbox.rs` (`std::env::temp_dir()` in writable
roots, `SandboxPolicy::for_agent`), `sandbox/scratch.rs`,
`docs/sandbox.md#output-redaction` and `#lessons-from-the-redesign`.
