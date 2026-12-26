# Headless `hrdr run` drops background command reports

Raised 2026-12-21.

**Open:** `hrdr run` exits with background `shell` commands still running, and
their reports are lost: `wait_for_main_work`
(`apps/hrdr/src/headless_messaging.rs`) waits only on sub-agent work
(`has_active_subagent_work`). Seen on 2026-12-26: a coder run put its test suite
in the background, ended its turn and exited without the result.

**What it takes:** make `wait_for_main_work` also wait on running background
rows (not done/cancelled) so their reports are not lost when headless exits;
re-check against the host's background delivery and `SessionSnapshot.background`
in [plan 28](../plan/28-agent-seam.md) slices 1 and 4.4.
