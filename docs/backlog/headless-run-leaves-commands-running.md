# A stopped `hrdr run` leaves its commands running

2026-12-26.

**Open:** when `hrdr run` is ended from outside (`timeout`, a closed client, a
plain `kill`), the shell command it is running lives on without a parent. Only
`hrdr hub` handles SIGTERM (`apps/hrdr/src/hub_cli.rs`); `run_headless`
(`apps/hrdr/src/headless.rs`) has no handler, so the process ends at once and
the guards that stop a command's process group on drop
(`crates/hrdr-tools/src/proc.rs`) never run. The group is the command's own, so
a signal sent to hrdr's group does not reach it either.

**Evidence:** a review stopped by `timeout` on 2026-12-26 left a `find /` that
read the disk for 83 minutes until it was stopped by hand.

**What it takes:** on SIGTERM, SIGINT and SIGHUP (and Ctrl+C or a console close
on Windows), cancel the turn, stop the running and background commands, print
what there is, and exit with a status of its own; a second signal ends at once.
Test: start a run whose mock model calls a long `sleep`, send SIGTERM, and check
that the sleep is gone. A SIGKILL cannot be handled this way; on Linux a
parent-death signal on the child would cover it.

Check the TUI for the same. The session seam
([agent-seam](../plan/agent-seam.md)) moves the cancel into the session host, so
build it there if that slice comes first.

Related: [headless-run-output-gaps](headless-run-output-gaps.md).
