# Detaching a running call: live log routing

Raised 2026-12-12.

**Open:** a call moved to the background by an interrupt keeps running and its
block settles with its result, but its live output stops at the interrupt: the
turn's output channel died with it. Route an already-running call's live tail to
its block (or its background entry's `log`).

**What it takes:** route the detached call's output stream to its
block/background `log` after `interrupt_and_flush`.

**Evidence:** `App::interrupt_and_flush`, `run_tool_batch`'s per-call stream
forwarder, the `BackgroundKind::Tool` entry.
