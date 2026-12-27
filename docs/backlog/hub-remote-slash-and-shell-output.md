# Remote slash and `!` command output is not captured remotely

Raised 2026-12-20.

**Open:** hub prompts route through the TUI's slash/`!` handling, but
output/errors land in local toasts/popups or the terminal's transcript instead
of the hub transcript, and interactive commands have no non-interactive form. A
`!command` sent from the hub runs, but the page shows no output, only the text
it sent and a note that the output is not shown there (`commandNoteFor`): the
TUI writes its block to its own transcript and the model reads it with the next
message, with no hub event for it. Command classification, authorization and
confirmation policy are also undefined
([hub-tui-parity](../plan/hub-tui-parity.md) Slices 12-13).

**What it takes:** [agent-seam](../plan/agent-seam.md) slice 5.3 (remote
commands: non-interactive forms, captured `!` output, authorization,
confirmation) with [hub-tui-parity](../plan/hub-tui-parity.md) Slice 13's
classification policy and Slice 14's UI; host classification comes from
[input-queue](../plan/input-queue.md) slice 1 and execution from
[agent-seam](../plan/agent-seam.md) slice 4.4.
