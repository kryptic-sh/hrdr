# Dependency updates that wait for their own change: hjkl 0.50 and the hub page

Raised 2026-12-26, while cutting v0.36.0; re-checked at the v0.41.0 cut
(2027-01-02).

**Open:** a cut takes compatible releases only, so these were left:

- the `hjkl-*` crates, 0.47 to 0.50.1, all together;
- the wasm-bindgen family (`wasm-bindgen`, `js-sys`, `web-sys`), held by the
  exact `wasm-bindgen = "=0.2.131"` pin in
  `crates/hrdr-transcript-wasm/Cargo.toml`, which the hub's
  `scripts/build-wasm.mjs` matches (`WASM_BINDGEN_VERSION`). Bumping it means
  bumping both and rebuilding the checked-in wasm artifact in the same change;
- the hub page (`crates/hrdr-agent/web/hub/package.json`): `jsdom` 28 to 31, and
  the exact pins `dompurify` 3.5.1, `marked` 18.4.2, `svelte` 5.62.0, `vite`
  8.4.4, `vitest` 5.1.2 and `@sveltejs/vite-plugin-svelte` 7.3.3. All but
  `jsdom` and `vitest` can change the checked-in build, so rebuild it in the
  same change.

`windows-sys` ([windows-sys-major-upgrade](windows-sys-major-upgrade.md)) has an
item of its own.

**What it takes:** one slice for hjkl (read its changelog, fix the TUI and
editor code, full gate), one for the wasm-bindgen family (the pin, the CLI
version in `build-wasm.mjs`, the rebuilt wasm artifact, `check-wasm.mjs`) and
one for the hub page (its `check:build`, unit and end-to-end tests).

**Evidence:** `cargo update --dry-run --verbose` and npm's report, last on
2027-01-02 (the v0.41.0 cut). `docs/hub.md` names the exact pins but not the
reason for them: write it there, or drop them.
