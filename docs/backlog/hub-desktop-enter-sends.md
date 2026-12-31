# Hub desktop composer: Enter sends, Shift+Enter adds a newline

Raised 2027-01-01 by the owner.

**Open:** in the hub PWA desktop view, pressing `Enter` in the composer should
always send the message, while `Shift+Enter` inserts a newline. Today
`handlePromptKeydown` in `crates/hrdr-agent/web/hub/src/App.svelte` only submits
on `Ctrl+Enter`/`Meta+Enter`; plain `Enter` stays a textarea newline. Keep
`Ctrl+Enter`/`Meta+Enter` as an additional send shortcut, ignore IME composition
events, and define/handle the mobile touch-keyboard behaviour so a soft-keyboard
newline is not accidentally sent (desktop-only requirement).

**What it takes:** composer keydown handling + tests (component keydown for
Enter, Shift+Enter, Ctrl/Meta+Enter, IME composition and empty input; Playwright
desktop-keyboard test), `docs/hub.md` + `CHANGELOG.md`, `dist/` rebuild.

**Evidence:** `crates/hrdr-agent/web/hub/src/App.svelte` (`handlePromptKeydown`,
`sendPrompt`), `crates/hrdr-agent/web/hub/tests/`,
`crates/hrdr-agent/web/hub/src/app.css`.
