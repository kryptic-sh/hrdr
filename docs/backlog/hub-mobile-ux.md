# Make the hub PWA work well on a phone

2027-01-01

Owner request (2027-01-01): look at how hrdr hub works on mobile and improve its
UX/UI. Read-only audit of the PWA (`crates/hrdr-agent/web/hub`) at phone widths.
The first slice landed the 16px input floor, `color-scheme: dark` and a Chromium
mobile Playwright project (`mobile-chromium`, `tests/e2e/mobile.spec.js`,
recorded in `docs/hub.md`'s "Mobile viewport." bullet); the rest is open.

**Open — findings, by value** (lettered as in the audit):

- **F2 Safe-area insets.** `viewport-fit=cover` and `black-translucent` are set,
  but only `env(safe-area-inset-bottom)` is honoured (composer). The topbar and
  drawer header sit under the status bar; a landscape notch clips the transcript
  and composer.
- **F3 Soft keyboard can cover the composer.** `.app` is `height: 100dvh` with
  no `visualViewport` handling; add `interactive-widget=resizes-content` and a
  `--vvh` from `visualViewport` feeding `handleViewportResize` (device check
  needed).
- **F5 Sessions button never closes the drawer** (`openDrawer` does not toggle;
  only the ~54px backdrop or a session pick closes it). Toggle with
  `aria-expanded` plus a close control in the drawer header.
- **F8 Composer does not autosize** (fixed 58–180px textarea with an inner
  scrollbar): grow from `scrollHeight` capped at the existing max.
- **F6 `overscroll-behavior: contain`** on `.transcript` and `.session-list` so
  over-scroll does not chain to the document.
- **F7 10–11px text** on a phone (machine header/badge, session meta, tool
  label/badge, usage/stream pills, failed-turn): 12px floor under
  `@media (max-width: 768px)`.
- **F11 PWA install polish:** a full-bleed icon marked `"any maskable"` in
  `public/manifest.webmanifest` (circle-cropped on Android), no
  `id`/`orientation`/`shortcuts`, and `apple-touch-icon` is the 192px icon (iOS
  wants 180).
- **F4 tap targets (18–34px)** and **F10 cramped header** are already covered by
  `hub-page-ux-points.md` and `hub-mobile-ux-parity.md` — land those there.

**What it takes:** the rest in small CSS slices, each rebuilding `dist/`
(`npm run check:build`) and extending `tests/e2e/mobile.spec.js` where the
assertion is cheap; device-only checks: real iOS zoom, keyboard/dvh, safe-area
insets, maskable crop.

**Evidence:** the audit read `index.html`, `src/App.svelte`, `src/app.css`,
`src/lib/*`, `public/manifest.webmanifest`, `playwright.config.js` and
`tests/e2e/hub-pwa.spec.js`; it also noted `WINDOW_ESTIMATE_HEIGHT = 72`
(`src/lib/window.js`) is a desktop-row estimate that multiplies scroll
corrections at 390px — feed that into `hub-mobile-scroll-jitter.md`.
