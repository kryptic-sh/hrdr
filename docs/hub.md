# Hub

How `hrdr hub` and its PWA are built, how the API behaves, and its known
limitations.

## PWA stack

The PWA framework and toolchain decisions are resolved (2026-12-20): plan 21
Slice 1 shipped the Svelte 5/Vite PWA with embedded built assets, strict CSP,
service-worker v2, Vitest unit/component tests, Playwright headless-Chromium E2E
and the CI `pwa` freshness gate, and Slice 2 shipped sanitized GFM Markdown
rendering (`marked` 18.4.2 + `DOMPurify` 3.5.1, exact-pinned) with per-entry LRU
caching, debounced streaming parses, measured-height windowed transcripts,
sticky-bottom/trim scroll anchoring, bounded retention and the Markdown
parser/cache microbenchmark harness.

## Known limitations

- **Tailscale sign-out cannot revoke hub identity.** In Tailscale mode the PWA
  deliberately shows no bearer form or Sign out button: Tailscale manages
  logout, and the hub trusts the `Tailscale-User-Login` header, so the PWA
  cannot revoke or switch the hub-side identity (loopback header spoofing
  remains a deployment concern). Tied to plan 21 Slice 13 and Open decisions
  2/7; not resolved by the parity slices unless that policy decision changes it.
