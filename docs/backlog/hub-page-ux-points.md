# More UX points on the hub page

Raised 2026-12-27, from a walk through the page on a phone and a desktop width.
Not agreed one by one.

- An old error stays after the hub is back; clear it on the next success.
- With the browser offline, Send stays enabled and fails.
- "Cancel" stops at one tap and drops queued messages: give the text back, and
  ask first when something is queued. The stopped call then reads "error".
- Your own message appears only once the hub has answered.
- One usage line per turn instead of one per model round.
- Task lists lose their ticks, an image vanishes without its text, table words
  break inside a cell on a phone.
- With no session, a phone shows only "No session selected."; say how to start.
- The phone's header shows the model's whole address and cuts folder and state.
- Touch targets are 15 to 29 px high; 44 is the usual minimum.
- `--text-dim` is 3.15 to 4.12:1 in five places; about `#8b949e` fixes them.
- The closed drawer keeps keyboard focus, `Escape` does not close it, and the
  transcript is one live region for a screen reader.
- No light mode and no `prefers-reduced-motion`; no copy button on code.
