# A session switch can drop the queued save of the session left

Raised 2026-12-26. Read in the code, not tested.

**Open:** saves are coalesced: while one is being written, the newest snapshot
waits in `pending_save`. `App::promote_pending_save` writes it only when its id
is still the current session's, so a switch (`/resume`, `/clear`) made while an
older save is in flight drops the last state of the session being left: its last
messages, and the background work it lists, a repeating watch included, which
its next resume would report.

**What it takes:** write the queued snapshot of the session left under its own
id before adopting the next one, or let a pending snapshot carry its target path
and be written after the switch. A test that holds the first save while
switching.
