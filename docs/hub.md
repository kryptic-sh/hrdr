# Hub

How `hrdr hub`'s PWA is built, how the API behaves while a session is offline,
and the hub's known limitations.

## PWA stack

The PWA framework and toolchain decisions are resolved (2026-12-20): the PWA is
Svelte 5/Vite with embedded built assets, strict CSP, service-worker v2, Vitest
unit/component tests, Playwright headless-Chromium E2E and the CI `pwa`
freshness gate, and it renders sanitized GFM Markdown (`marked` 18.4.2 +
`DOMPurify` 3.5.1, exact-pinned) with per-entry LRU caching, debounced streaming
parses, measured-height windowed transcripts, sticky-bottom/trim scroll
anchoring, bounded retention and the Markdown parser/cache microbenchmark
harness.

## API and stream behaviour offline

Unknown session IDs return 404, and command endpoints for offline sessions
return 409 `"session is offline"`. Only the embedded PWA preserves the selected
session and cursor across offline periods; other API/SSE clients must implement
their own retry/cursor handling.

## Known limitations

- **Tailscale sign-out cannot revoke hub identity.** In Tailscale mode the PWA
  deliberately shows no bearer form or Sign out button: Tailscale manages
  logout, and the hub trusts the `Tailscale-User-Login` header, so the PWA
  cannot revoke or switch the hub-side identity (loopback header spoofing
  remains a deployment concern). Changing it waits on the hub's open remote-auth
  decision.
