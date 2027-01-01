# The hub update banner prints full commit hashes

2027-01-01

Owner request (2027-01-01): the PWA's reload banner spells out both 40-character
build strings ("A new hrdr hub is available (0.40.0+<sha> → 0.40.0+<sha>).
Reload to load the new app."), which wraps on a phone and tells nobody anything.

- `hub_build_version` (`apps/hrdr/src/hub_cli.rs`) formats the build as
  `<version>+<40-char commit>`, and the header carries that identity verbatim.
- `hubUpdateMessage` (`crates/hrdr-agent/web/hub/src/lib/hub-version.js`) puts
  `state.baseline` and `state.latest` into the sentence unchanged.

**Open:** show a short form in the banner — the version plus a short
(7-character) commit suffix — while the `X-Hdr-Version` header and the version
comparison keep the exact strings. Decision needed: whether the banner shortens
the commit to 7 characters, or shows only the version when both sides share it.

**Would take:** a display helper beside `hubUpdateMessage` with tests in
`crates/hrdr-agent/web/hub/tests/hub-version.test.js`, the `docs/hub.md` line
that quotes the banner, and a rebuilt `dist/`.
