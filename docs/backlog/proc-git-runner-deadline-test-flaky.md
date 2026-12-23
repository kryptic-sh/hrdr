# `git_runner_deadline_covers_readers_after_the_leader_exits` is flaky

Raised 2026-10-14 (seen under the leak guard and plain `cargo test`, and on
macOS CI).

**Open:** two failure shapes, both from reading the code (not reproduced), and
both pointing at the test, not the runner:

- `SpawnFailed`: `ETXTBSY`, a sibling test's fork still holding the script open
  for writing when it is executed. Fix to try: run `/bin/sh` with the script as
  its argument, so the new file is never executed.
- marker written: the subshell writes it 1 s after it starts, while the kill
  waits for the runner's 100 ms deadline to be polled; a process stalled for
  about a second kills late but correctly. Fix to try: have the descendant
  append to a file repeatedly, and assert it stops growing after `run` returns.

**What it takes:** apply the two test fixes in `crates/hrdr-tools/src/proc.rs`
tests and mutation-check them.
