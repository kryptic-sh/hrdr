# `/paste` inserts nothing

Raised 2026-12-27.

**Open:** `/paste` puts the clipboard's text, or the `@mention` of a file, in
the input box, and the box is emptied right after it. `insert_input`
(`crates/hrdr-tui/src/app/commands/host.rs`) runs inside `handle_slash`, and
`route_submitted_input` (`crates/hrdr-tui/src/app/input.rs`) then clears the
editor for every handled command. Found by reading; `Ctrl+]` is not affected.

**What it takes:** clear the box before the command runs, or keep what the
command put there. A TUI test: the existing `paste_attaches_an_image_path_…`
uses a test host without that clearing step, so it stays green.
