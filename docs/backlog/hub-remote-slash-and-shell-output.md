# Remote slash and `!` command output is not captured remotely

Raised 2026-12-20.

**Open:** hub prompts route through the TUI's slash/`!` handling, but
output/errors land in local toasts/popups or detached background delivery
instead of the hub transcript, and interactive commands have no non-interactive
form. Command classification, authorization and confirmation policy are also
undefined (plan 21 Slices 12-13).

**What it takes:** [plan 28](../plan/28-agent-seam.md) slice 5.4 (remote
commands and their UI: non-interactive forms, captured `!` output,
authorization, confirmation) with [plan 21](../plan/21-hub-tui-parity.md) Slice
13's classification policy; host classification and execution come from
[plan 27](../plan/27-input-queue.md) slice 1.
