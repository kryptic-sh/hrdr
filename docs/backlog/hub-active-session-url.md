# The hub PWA does not keep the active session in the URL

2027-01-01.

**Open:** the hub PWA keeps the selected session only in memory
(`selectedHubSessionId` in `src/App.svelte`), so reloading or reopening the page
drops back to the default selection instead of the session that was in view. The
owner wants the active session in the URL so a reload restores the same session.

**What it takes:** put the active hub session id in the page URL (e.g.
`?session=<hub_session_id>`, no token or secret), parse it on startup and prefer
that session when present while keeping the existing fallback when it is missing
or offline, update the URL with `history.replaceState` when the selection
changes or clears, and support browser back/forward where practical. Add pure
URL helper unit tests, component tests, Playwright reload/deep-link tests,
rebuild `dist/`, update `docs/hub.md` and the changelog.

**Evidence:** session selection and startup live in
`crates/hrdr-agent/web/hub/src/App.svelte` (`selectedHubSessionId`,
`syncSelectedSession`, `selectSession`) and `src/lib/stream-core.js`
(`planSelection`); the hub serves the PWA on `/` with the static path ignoring
query strings.
