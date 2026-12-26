# `CommandHost` cleanup: test-only default bodies and a dead `show_as_user` branch

Raised 2026-10-20.

**Open:** two `CommandHost` leftovers:

- In `hrdr-app/src/commands/host.rs`, the default `begin_login`,
  `begin_model_selector`/`begin_model_selector_for`, `begin_session_selector`,
  `begin_command_selector`, `begin_effort_selector` and `begin_theme_selector`
  print "isn't available in this frontend" or list choices as text. `TuiHost`
  overrides every one, so only test hosts (`TestHost`, `RouteTestHost`,
  `AcpTestHost`) reach them. Decided 2026-12-23: delete the defaults; the test
  hosts spell out the no-ops. `supports_command` defaults to `true` and
  `TuiHost` returns `true`, so `help_body_for`'s `show` closure never filters
  anything; check that too.
- `CommandHost::send_prompt`'s `show_as_user` branch is dead: every production
  call passes `false` (`/init` and `/grill-me` in `commands/dispatch.rs`); only
  the TUI's impl and test hosts handle `true`. Delete the flag (and branch) or
  give it a real caller.

**What it takes:** remove the default bodies, update the test hosts, and keep
the trait a documented UI-only seam after [plan 28](../plan/28-agent-seam.md)
slice 4.4; delete `show_as_user` or add a caller.

**Evidence:** `crates/hrdr-app/src/commands/host.rs`, `dispatch.rs`,
`crates/hrdr-tui/src/app/commands/host.rs`.
