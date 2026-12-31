# Hub mobile UX parity: sticky header, icon send button, web/mobile-first TUI parity

Raised 2026-01-01 by the owner.

**Open:** improve the hub PWA's UX so it matches the TUI's feature set where it
makes sense, while designing deliberately for web and mobile use instead of
copying the TUI. Concrete design changes the owner asked for:

- The send button is only an icon on the right side of the input box.
- The header is sticky and stays visible while typing with the on-screen
  keyboard.
- Mobile/web polish: touch targets at least 44px, safe-area insets, compact
  header behaviour on narrow screens, responsive layout, and clear
  offline/connection/status affordances.

Also audit the TUI surface against the PWA and adapt features for web/mobile
where they differ (composer, state, session/sub-agent navigation, slash
commands, asks, attachments, etc.) instead of treating the TUI's keyboard-first
layout as the target. The TUI-style collapsed summary lines for thinking, tool
calls and file reads are tracked in
[Group thinking and tool calls into transcript sections](thinking-tool-grouping.md),
and per-tool visual renderers in
[Custom hub renderers for every tool call](hub-tool-call-renderers.md).
Coordinate with [hub-tui-parity](../plan/hub-tui-parity.md) Slices 10, 11, 14,
15 and 17, and with the existing [hub page UX points](hub-page-ux-points.md)
item.

**What it takes:** a small design pass on the Svelte PWA (`App.svelte`,
`app.css`, composer/header components) with Playwright mobile-viewport coverage
for the sticky header and icon send button, plus tests for changed behaviour.

**Evidence:** `crates/hrdr-agent/web/hub/src/App.svelte`,
`crates/hrdr-agent/web/hub/src/app.css`,
`crates/hrdr-agent/web/hub/tests/e2e/hub-pwa.spec.js`, `docs/hub.md`.
