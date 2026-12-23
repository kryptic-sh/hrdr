# Fold the shared `kryptic-sh/actions` templates into `fuzz.yml` and add miri

Raised 2026-12-22.

**Open:** `.github/workflows/fuzz.yml` still uses
`actions-rust-lang/setup-rust-toolchain` and `Swatinem/rust-cache` directly
instead of `kryptic-sh/actions/rust-setup`, and nothing uses
`kryptic-sh/actions/miri`.

**What it takes:** move `fuzz.yml` onto the shared actions and add the miri
check, pinned by SHA with a version comment.
