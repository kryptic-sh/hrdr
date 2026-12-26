# Update `hudr` integration for new layout options

2026-12-26.

**Open:** `hudr` is landing new layout options in its upcoming release. Once
that `hudr` release ships, update `hrdr`'s `[hudr]` config pass-through,
status-line rendering, and docs so the new `hudr` layout options work cleanly
end-to-end.

**What it takes:** audit the released `hudr` layout options against
`crates/hrdr-app/src/statusline.rs`, `crates/hrdr-agent/src/config/tables.rs`
(`[hudr]` pass-through), and `crates/hrdr-tui/src/ui/` status-row rendering, add
any needed support/tests, and update `docs/status-line.md`.

**Evidence:** `crates/hrdr-app/src/statusline.rs`,
`crates/hrdr-agent/src/config/tables.rs`, `docs/backlog/hudr-status-row.md`.
Waits on `hudr`'s upcoming release.
