# One layout setting: fold the status line's padding into `layout`

2027-01-02, owner request.

**Open:** vertical chrome is decided by two independent settings:
`layout = "comfy" | "compact"` (`$HRDR_LAYOUT`, `--layout`, default `comfy`)
pads the transcript blocks and live panels, while `statusline_padded` (default
`false`, snug) is a separate boolean for the status line. `docs/tui.md` records
the earlier decision ("`statusline_padded` stays its own setting, not tied to
`layout`"). The owner wants a single setting: `comfy` should mean the padded
look throughout, `compact` the snug one, and the separate status line padding
key should go.

**What it would take:** make `layout` drive the status line's padding too
(`crates/hrdr-app/src/config.rs` `LayoutStyle`, `UiConfig`/file-config
`statusline_padded`, the CLI flags `--statusline-padded` /
`--no-statusline-padded` and the status-line code in `crates/hrdr-tui`), and
remove the now-redundant `statusline_padded` key, flag and env — pre-1.0, so the
old spelling is refused as an unknown key rather than aliased (see
`docs/backlog/scope-cli-flags-per-command.md`). Update `docs/configuration.md`,
`docs/tui-guide.md`, `docs/tui.md` and the tests that pin the two settings, and
the `--statusline-padded` references in `scope-cli-flags-per-command.md`.

**Decision needed:** the default look. Today `layout` defaults to `comfy` while
the status line defaults to snug (unpadded). Tying them makes `comfy` padded by
default — a visible change to the default screen — unless the default layout
changes too. Options: (a) keep `comfy` as the default and accept the padded
status line as the default look; (b) make `compact` the default so the default
screen stays snug; (c) keep the default look snug by making `comfy` imply the
snug status line and adding a third style for the padded one.

**Evidence:** `crates/hrdr-app/src/config.rs:101` (`statusline_padded`), `:657`
(`LayoutStyle`), `docs/configuration.md:284`, `docs/tui-guide.md:285-297`,
`docs/tui.md:187-200` ("stays its own setting, not tied to `layout`").
