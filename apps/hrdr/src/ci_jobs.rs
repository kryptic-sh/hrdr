//! The CI jobs self-update reads off a commit's run: the ones that must have
//! succeeded, and the tag-only ones that may have been skipped. `update_check`
//! enforces them; the self-update end-to-end fixture (`tests/common/update.rs`)
//! includes this file by path to fake a green run; `update_check`'s tests hold
//! both lists to the job names `.github/workflows/ci.yml` actually produces.

pub(crate) const REQUIRED_JOBS: &[&str] = &[
    "select jobs",
    "rustfmt",
    "clippy ubuntu-latest",
    "clippy macos-latest",
    "clippy windows-latest",
    "cargo-machete (unused deps)",
    "cargo-deny",
    "cargo-audit",
    "test ubuntu-latest",
    "test macos-latest",
    "test windows-latest",
    "no test writes real user state ubuntu-latest",
    "no test writes real user state macos-latest",
    "no test writes real user state windows-latest",
    "build + smoke ubuntu-latest",
    "build + smoke macos-latest",
    "build + smoke windows-latest",
    "Build x86_64-unknown-linux-gnu",
    "Build aarch64-unknown-linux-gnu",
    "Build x86_64-unknown-linux-musl",
    "Build aarch64-unknown-linux-musl",
    "Build x86_64-pc-windows-msvc",
    "Build aarch64-apple-darwin",
    "Build x86_64-apple-darwin",
    "CI result",
];

pub(crate) const ALLOWED_SKIPS: &[&str] = &[
    "Publish GitHub Release",
    "Publish to crates.io",
    "Publish AUR (hrdr-bin)",
    "Publish Homebrew formula",
    "Publish Scoop manifest",
    "Publish Alpine .apk",
    "tag-release status",
];
