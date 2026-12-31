# Nudge the main agent when a newer hrdr version is installed

2027-01-01.

**Open:** when the hrdr binary on the machine is updated while a session is
running (for example after `cargo install --path apps/hrdr`), the running main
agent keeps using the old code and is never told an update exists. The owner
wants hrdr to detect a newer installed binary and nudge the main agent: tell it
an update is available and that it should either wrap up the current work and
cleanly rebirth, or finish the slice it is on and then rebirth. The idle case
should update/rebirth promptly rather than waiting for the next user turn.

**What it takes:** detect the installed binary's build identity against the
running process (version plus commit, e.g. `--build-info`/binary fingerprint, on
a bounded poll, Unix and Windows, skipped in headless/ACP/MCP), deliver a
main-agent-only harness nudge at a safe point (wake an idle agent; queue or
deliver to a busy one without cancelling work), decide how strongly the nudge
directs the agent to run the update + `rebirth`, avoid duplicate nudges, and
cover detection, idle delivery, busy delivery, and no-nudge cases with tests;
document the behaviour and update the changelog.

**Evidence:** build identity comes from `HRDR_BUILD_COMMIT`/`HRDR_BUILD_VERSION`
used by `--build-info` (`apps/hrdr/src/main.rs`); existing harness nudge and
idle-wait plumbing lives in `crates/hrdr-agent/src/idle_nudge.rs` and
`crates/hrdr-agent/src/seam.rs`; the main-only `rebirth` tool is landed
(`crates/hrdr-tools/src/tools/rebirth.rs`).
