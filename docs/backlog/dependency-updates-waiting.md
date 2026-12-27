# Dependency updates that wait for their own change: hjkl 0.48 and the hub page

Raised 2026-12-26, while cutting v0.36.0.

**Open:** a cut takes compatible releases only, so these were left:

- the `hjkl-*` crates, 0.47 to 0.48, all together;
- the hub page (`crates/hrdr-agent/web/hub/package.json`): `jsdom` 28 to 31, and
  the exact pins `dompurify` 3.5.2, `marked` 18.4.4, `svelte` 5.63.0, `vite`
  8.4.6 and `@sveltejs/vite-plugin-svelte` 7.4.0. All but `jsdom` can change the
  checked-in build, so rebuild it in the same change.

`windows-sys` ([windows-sys-major-upgrade](windows-sys-major-upgrade.md)) and
hudr ([hudr-layout-options](hudr-layout-options.md)) have items of their own.

**What it takes:** one slice for hjkl (read its changelog, fix the TUI and
editor code, full gate) and one for the hub page (its `check:build`, unit and
end-to-end tests).

**Evidence:** `cargo update --dry-run --verbose` and npm's report, last on
2026-12-27. `docs/hub.md` names the exact pins but not the reason for them:
write it there, or drop them.
