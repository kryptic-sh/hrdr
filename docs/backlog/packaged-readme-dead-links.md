# The packaged README links to docs the packages leave out

Raised 2026-12-26 by a review of v0.36.0.

**Open:** the README is a short quickstart now and sends the reader to
`docs/*.md` and to pictures in `docs/images/`, with relative links. The `.deb`,
the `.rpm` and the release archives carry `README.md` but no `docs/`, so those
links lead nowhere there.

**What it takes:** one of these, with a check in the release rehearsal:

- write absolute GitHub links into the packaged copy at build time, pinned to
  the release's tag (recommended: one step, and the README in the repo stays as
  it is);
- ship `docs/` with every package.

**Evidence:** `assets` in `apps/hrdr/Cargo.toml` (deb and rpm) and the
`Copy-Item README.md` step in `.github/workflows/ci.yml`; read, not tried with
an installed package.
