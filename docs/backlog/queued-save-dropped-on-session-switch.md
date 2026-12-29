# A session switch can drop the queued save of the session left

Raised 2026-12-26. Read in the code, not tested.

**Open:** saves are coalesced: while one is being written, the newest snapshot
waits in `pending_save`. `App::promote_pending_save` writes it only when its id
is still the current session's, so a `/resume` or a fork made while an older
save is in flight drops the last state of the session being left: its last
messages, and the background work it lists, a repeating watch included, which
its next resume would report. The old session's lock goes at once too, also with
nothing waiting, so another window can open the file before the save is written.
`/new` keeps the save and the lock (`App::keep_saves_of_left_session`).

**What it takes:** call `keep_saves_of_left_session` before the open-lock of the
next session replaces the old one, at each place that does so, and see to a
`/resume` of the session that is already open. A test that holds the first save
while switching.
