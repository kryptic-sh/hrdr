# A `--yolo` session shows nothing about its sandbox on the hudr-style bar

2027-01-01

The default status bar renderer is hrdr's embedded hudr renderer
(`StatusBarRenderer::Hudr`, the default in `crates/hrdr-app/src/config.rs`). In
it the sandbox segment is switched on **only for a jailed session**
(`facts.jailed`, `crates/hrdr-tui/src/hudr_status.rs` around line 182; hudr
ships the segment off and hrdr turns it on for jail only). The `native` renderer
labels every mode (`sandbox_label`: `Yolo` / `Write` / `Read Only` / `Jail`,
`crates/hrdr-app/src/status.rs`).

So a session launched with `--yolo` (unconfined — the fish alias for `hrdr`
passes it) looks exactly like a confined one on the bar: nothing says the tools
are unconfined.

## What it would take

- Show the sandbox state for the unconfined case too — at least `Yolo` (warn
  colour), best alongside the other modes — by enabling hudr's sandbox segment
  for `SandboxMode::None` as it is for `Jail` (`-yolo` value from
  `sandbox_label`), keeping the layout insertion rule
  (`segments_at_hudrs_default`).
- Tests for the hudr renderer: a `--yolo` bar carries the segment with the
  label; a plain write session does or does not, as decided; jail keeps its
  segment.
- Update `docs/status-line.md` / `docs/tui.md` for the badge rules.
