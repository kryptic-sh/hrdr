# A fork starts auto-named

Raised 2026-12-21 (owner decision).

**Open:** `Session::fork` renames the copy to `<name> (fork)` but copies
`named_by_user`, so `rename_session` refuses to rename it. Decided: clear the
pin on the fork (`named_by_user = false`) so auto-naming can rename it.

**What it takes:** a one-line change in `Session::fork` and a test; detail in
`docs/sessions.md#naming`.
