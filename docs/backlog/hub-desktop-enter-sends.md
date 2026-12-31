# Hub desktop composer: match the TUI key bindings

Raised 2027-01-01 by the owner ("the binds should match the TUI for the desktop
so it feels and works similarly").

**Open:** the hub PWA desktop composer should use the TUI plain-composer key
bindings. Today `handlePromptKeydown` in
`crates/hrdr-agent/web/hub/src/App.svelte` only submits on
`Ctrl+Enter`/`Meta+Enter`; plain `Enter` stays a textarea newline.

TUI plain-editor bindings to mirror (`crates/hrdr-editor/src/plain.rs`,
`crates/hrdr-tui/src/app/keys.rs`, `keybind_hint`):

- `Enter` (no modifiers) sends; `Shift+Enter` and `Alt+Enter` insert a newline;
  a trailing `\` before `Enter` inserts a newline and strips the backslash.
- `Ctrl+Enter` sends the typed message and delivers queued messages now
  (`Action::Flush` in the TUI); in the hub map it to the same submit/flush
  semantics the one prompt route supports and document any difference.
- Completion popup: whenever the hub adds slash/`@` completion, `Enter` accepts
  an incomplete mention/command first and the next `Enter` sends; a fully typed
  command submits in one press (match `keys.rs`).
- History/queue recall: `Up` on an empty composer takes back queued input when
  there is one, else recalls previous submissions; `Up`/`Down` recall history;
  add if the hub stores session history, otherwise state what is out of scope.
- Do not hijack browser-reserved chords (`Ctrl/Cmd+C`, `Q`, `L`, `S`, `G`, `T`,
  `W`, `R`, etc.) and ignore IME composition events. Keep the mobile
  soft-keyboard behaviour (do not send on a touch keyboard's newline) — the
  matching is for the desktop keyboard, e.g. gated on a fine pointer/keyboard or
  explicit desktop detection.

**What it takes:** composer keydown handling + tests (component keydown for
Enter, Shift+Enter, Alt+Enter, `\`+Enter, Ctrl/Meta+Enter, IME composition,
empty input, completion-first if applicable; Playwright desktop-keyboard test),
`docs/hub.md` + `CHANGELOG.md`, `dist/` rebuild.

**Evidence:** `crates/hrdr-agent/web/hub/src/App.svelte` (`handlePromptKeydown`,
`sendPrompt`), `crates/hrdr-editor/src/plain.rs` (`wants_submit`,
`keybind_hint`), `crates/hrdr-tui/src/app/keys.rs`, `docs/tui.md`,
`crates/hrdr-agent/web/hub/tests/`, `crates/hrdr-agent/web/hub/src/app.css`.
