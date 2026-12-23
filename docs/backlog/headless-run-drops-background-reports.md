# Headless `hrdr run` drops background command reports

Raised 2026-12-21.

**Open:** `hrdr run` exits with background `shell` commands still running, and
their reports are lost: `wait_for_main_work`
(`apps/hrdr/src/headless_messaging.rs`) waits only on sub-agent work
(`has_active_subagent_work`).

**What it takes:** make `wait_for_main_work` also wait on running background
rows (not done/cancelled) so their reports are not lost when headless exits.
