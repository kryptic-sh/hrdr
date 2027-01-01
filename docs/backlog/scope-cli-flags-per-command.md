# Scope every CLI flag to the commands that use it

Raised 2026-12-21 (owner decision).

**Open:** every flag is shared between the TUI and `hrdr run` (and offered
beside `models` and `hub`), so `hrdr run --help` lists flags that do nothing
headless: `--no-auto-resume`, `--vim`, `--theme`, `--icons`, `--glyph-mode`,
`--color`, `--statusbar`, `--statusbar-renderer`, `--statusline-command`,
`--statusline-interval-secs`, `--statusline-padded`, `--no-statusline-padded`,
`--no-bell`, `--todo-panel-max-items` (45 args are `global = true`). Audit every
flag on every command (`hrdr`, `run`, `models`, `hub`): find what reads it on
that command's path and accept it only where something does. A flag on a command
that ignores it is refused as unknown (pre-1.0, no aliases). Config keys are
unchanged.

**What it takes:** per-command flag scoping, an audit table in the change's
review, and help-text tests pinning the new per-command sets.
