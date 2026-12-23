# Terminal migration from crossterm to ttyr (plan 30)

Raised 2026-12-11; nothing started.

**Open:** execute [plan 30](../plan/30-ttyr-migration.md): move the ratatui
backend, event reader, terminal modes, title/cursor, Windows VT handling and PTY
tests onto `ttyr 0.3`, then drop crossterm from the workspace; re-check the
Windows cursor flicker on ttyr. `hrdr-editor` already uses `ttyr` but still also
depends on `crossterm`; `crates/hrdr-tui`, `crates/hrdr-editor` and `apps/hrdr`
all take `crossterm` 0.29.0 from the workspace pin. The owner's three calls
(non-VT Windows consoles dropped, win32-input-mode on under Windows Terminal,
synchronized output written unconditionally) are in
`docs/tui.md#terminal-backend-ttyr`.

**Evidence:** root and crate `Cargo.toml` crossterm pins,
`docs/plan/30-ttyr-migration.md`.
