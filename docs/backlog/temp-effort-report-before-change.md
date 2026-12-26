# `/temp` and `/effort` report before their queued change has run

Raised 2026-12-23.

**Open:** in `dispatch.rs` the `"temp"` arm with a value and the `"effort"` arm
report `temperature → …`/`effort → …` at once while the change is queued behind
a busy lock, and the `/effort` picker (`apply_selected_effort`) reports
immediately too; `TuiHost::set_effort` itself reports nothing. The next turn now
waits for the queued change, so only the report can run ahead of its effect.
Read from the code, not observed.

**What it takes:** post the line from inside the queued mutation (as `/cwd` now
does with `AgentHandle::mutate_cwd`), or report only after the change has run;
add a regression test. Fixed when host `SessionCommand::SetEffort`/`SetTemp` ack
lands in [plan 28](../plan/28-agent-seam.md) slice 4.4.
