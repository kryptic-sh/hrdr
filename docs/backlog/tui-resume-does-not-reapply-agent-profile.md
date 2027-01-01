# A TUI resume does not re-apply the persisted agent profile

2027-01-01

Found while reviewing the agent-list type labels slice (reviewer #72).

The session-host resume path re-applies the profile a session was saved under:
`prepare_restored_config` → `apply_persisted_profile`
(`crates/hrdr-agent/src/session_host/startup.rs`) restores the profile's prompt,
temperature, effort, read-only flag, sandbox, tool list and `max_steps`. The
TUI's `/resume` does not — capability is re-derived from the live config
(`crates/hrdr-tui/src/app/session.rs`, `adopt_state_inner`), and nothing there
touches `self.cfg` — so `hrdr --agent reviewer` → quit → `hrdr` → `/resume` runs
the built-in main agent (write-capable, main prompt and tools) for a session
that was narrowed by a profile.

Related, same gap: `apply_config_reload`
(`crates/hrdr-tui/src/app/config_reload.rs` ~210-217) rebuilds `cfg` from the
file and re-lays only `launch_overrides.agent` / `sandbox_flag` /
`builtin_jail`, so a config reload drops the `--agent` profile's
prompt/tools/model from `self.cfg` while the launch still names the profile. The
running agent keeps its startup tools; the config diverges.

The agent-list slice only makes the row name the profile **this launch runs as**
(so a plain TUI resume shows `main`, matching what runs); the behaviour above is
the open question.

## What it would take

- Decide whether a TUI resume should re-apply a persisted profile the way the
  session host does, and if so share one narrowing-style helper in `hrdr_agent`
  rather than two implementations.
- Re-apply `launch_overrides.profile` (with the other launch overrides) in
  `apply_config_reload` so a reload keeps the profile's config.
- Tests: resume without `--agent` keeps the host behaviour or the chosen one;
  config reload preserves the profile's prompt/tools.
