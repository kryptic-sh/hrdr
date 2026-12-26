# A session switch can drop the queued save of the session left

Raised 2026-12-26. Read in the code, not tested.

**Open:** saves are coalesced: while one is being written, the newest snapshot
waits in `pending_save`. `App::promote_pending_save` writes it only when its id
is still the current session's, so a `/resume` or a fork made while an older
save is in flight drops the last state of the session being left: its last
messages, and the background work it lists, a repeating watch included, which
its next resume would report. `/new` keeps such a save
(`App::keep_queued_save`).

**What it takes:** call `keep_queued_save` before the open-lock of the next
session replaces the old one, at each place that does so, and see to a `/resume`
of the session that is already open. A test that holds the first save while
switching.
