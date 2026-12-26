# Remote slash and `!` command output is not captured remotely

Raised 2026-12-20.

**Open:** hub prompts route through the TUI's slash/`!` handling, but
output/errors land in local toasts/popups or detached background delivery
instead of the hub transcript, and interactive commands have no non-interactive
form. Command classification, authorization and confirmation policy are also
undefined ([hub-tui-parity](../plan/hub-tui-parity.md) Slices 12-13).

**What it takes:** [agent-seam](../plan/agent-seam.md) slice 5.3 (remote
commands: non-interactive forms, captured `!` output, authorization,
confirmation) with [hub-tui-parity](../plan/hub-tui-parity.md) Slice 13's
classification policy and Slice 14's UI; host classification comes from
[input-queue](../plan/input-queue.md) slice 1 and execution from
[agent-seam](../plan/agent-seam.md) slice 4.4.
