# Release and CI

How the CI and release pipeline is set up and protected, and how its publishing
jobs behave.

## Triggers

Since 2026-12-22, CI runs only on pushes to `main`, `v*` tags and
`workflow_dispatch`: work is gated by the full local gate before it lands, and a
pull request does not trigger CI.

A newer push to `main` cancels the older run, which then does not run
`ci-result` (see [Release rehearsal](#release-rehearsal) for what this means for
a release). Tag runs, manual runs and re-runs are never cancelled by another
run. A cancelled job that `ci-result` needs, in a run that is not itself
cancelled, still turns the verdict red.

The checks run as one job per OS (`linux`, `windows`, `macos`), so the org's
concurrent-job limit is not spent on a job per check. Each calls the shared
`kryptic-sh/actions/rust-checks` action: all three run clippy, build, nextest
and doctests, and `linux` additionally enables fmt, doc, audit, deny and
machete; each check is its own step, later checks still running after an earlier
failure, the action failing at the end if any failed. Each job then runs hrdr's
other checks for that OS as later steps of the same job, each gated on the
action's `setup-ok` output (or on the checkout for the PWA and GUI steps, the
PWA steps also on the Node setup). A step that needs an earlier step's result,
such as `--version` after the smoke build, is gated on that step too; any other
step still runs after a failed check. The exception is `rust-checks` on Windows,
which still runs when the ConPTY pin for its nextest step failed: the job is
already red by then, and gating it would hide clippy and the build. `linux` also
runs the fuzz lockfile check, the wasm32 check for the core and its bridge, the
pinned-toolchain rebuild and freshness check of the checked-in transcript WASM
artifact (installing rustc 1.100.1 and wasm-bindgen-cli 0.2.131), the leak
guard, the smoke checks, the hub PWA checks and the GUI-guidance checks;
`windows` also runs the leak guard and smoke checks, and pins the ConPTY host
for the nextest run, the leak guard and the smoke TUI test; `macos` also runs
the leak guard and smoke checks, and builds, packages and uploads the darwin
dry-run artifact. `linux`, `windows` and `macos` each set
`all-features: 'true'`, `extra-clippy-args: --all-features` and
`nextest-args: --no-fail-fast` on `rust-checks`, so it passes `--all-features`
to every check that takes features (clippy, doc, build, nextest and doc-tests) —
`all-features: 'true'` on doc, build, nextest and doctests,
`extra-clippy-args: --all-features` on clippy — and runs nextest with
`--no-fail-fast`; the action's defaults are off, so dropping those inputs would
drop the flags. `deny` passes `--all-features` by its own command, and `fmt`,
`audit` and `machete` take none. `rust-checks` builds with
`CARGO_BUILD_WARNINGS=deny`, which persists to the later steps of each check job
(the `macos` dry-run/release build included); the Linux and Windows release
builds in `build` leave it unset (`build-warnings: ''`). `ci-result` calls
`ci-verdict` over `preflight`, `linux`, `windows`, `macos` and `build` with no
job allowed to be skipped, so an unexpected skip fails it.

The full local gate, each command run as `gatr job -- <command>` (any env var
goes before `gatr job`):

- `cargo fmtv --check`
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`
- `RUSTDOCFLAGS=-Dwarnings gatr job -- cargo doc --workspace --no-deps --all-features --locked --keep-going`
- `cargo build --workspace --locked --all-features`
- the fuzz lockfile check:
  `cargo metadata --manifest-path fuzz/Cargo.toml --locked --format-version 1 > /dev/null`
- `cargo nextest run --workspace --all-features --locked --no-fail-fast` plus
  `cargo test --workspace --doc --all-features --locked`
- `cargo machete` (as the machete action runs it)
- `cargo check -p hrdr-transcript -p hrdr-transcript-wasm --target wasm32-unknown-unknown --locked`
- `cargo deny --all-features check` and `cargo audit` (as their actions run
  them)
- `HRDR_LEAK_GUARD=1 gatr job -- cargo test --locked -p hrdr-test-support --test leak_guard -- --nocapture`
- the smoke checks: `cargo build --locked -p hrdr`,
  `cargo run --locked -p hrdr -- --version`,
  `cargo run --locked -p hrdr -- --help`,
  `cargo test --locked --release -p hrdr --test tui_pty`, the completions loop
  `gatr job -- bash -c 'for s in bash zsh fish powershell elvish nushell; do cargo run --locked -q -p hrdr -- --completions "$s" > /dev/null; done'`
  and `cargo run --locked -q -p hrdr -- --man > /dev/null`
- the windows-gnu clippy cross-check (local only; CI compiles Windows natively):
  `cargo clippy --target x86_64-pc-windows-gnu --workspace --all-targets --all-features --locked -- -D warnings`;
  `zstd-sys`, `tree-sitter` and `libmimalloc-sys` build C code and need a C
  compiler for the target (the TLS stack, `rustls-graviola`, does not), but
  clippy never links, so a stand-in C compiler that writes empty files is enough
  to lint for Windows and macOS targets on Linux
- the hub PWA's `npm run check:build`, `npm test` and (after
  `npx playwright install --with-deps chromium`) `npm run test:e2e` when the PWA
  changes, and the transcript WASM artifact's `node scripts/check-wasm.mjs`
  (needs rustc 1.100.1 with `wasm32-unknown-unknown` and wasm-bindgen-cli
  0.2.131 on `PATH`) when the bridge, core or artifact changes: the npm commands
  run in `crates/hrdr-agent/web/hub` after `npm ci`, as CI does
- a workspace version bump leaves the checked-in transcript WASM stale (the
  module embeds the crate version), so the bump commit rebuilds it with
  `npm run build:wasm` in `crates/hrdr-agent/web/hub` — otherwise
  `npm run check:wasm` fails CI on the first commit after the bump (seen
  2027-01-01 on the 0.40.0 bump)

The actions pin their tool versions (cargo-nextest 0.9.152, cargo-deny 0.22.3,
cargo-audit 0.23.0, cargo-machete 0.10.1), so a different local version can
disagree with CI.

Left to CI only:

- the GUI-guidance checks in `linux`: need `xvfb` and headless Sway.
- the `macos` and `windows` jobs: native macOS/Windows checks, darwin/msvc
  builds and the Windows ConPTY pinning cannot run on a Linux dev box.
- the release, packaging and verdict jobs (`preflight`, `build`,
  `github-release`, `publish-crates`, `alpine`, `aur-bin`, `brew-tap`,
  `scoop-bucket`, `rehearse-release`, `ci-result`, `tag-release-status`):
  tag/main-only, read repository secrets or SSH keys, or drive GitHub and
  publishing actions.

Platform-gated (macOS/Windows) code gets its real verdict only from the main
run, so watch it after each push.

## Rulesets and the release environment

What did ship on 2026-11-28, for hrdr only: rulesets keep `main` from
force-pushes and deletion, keep `v*` tags from being moved or deleted, and let
only repository admins create them; the `release` environment admits `v*` tags
only, with admin bypass off, and every job in `ci.yml` that reads a publishing
secret runs in it. Not verified by a push: the rulesets were read back from the
API, not exercised, since a probe that wrongly succeeded would rewind `main` or
move a release tag.

`github-release` and `alpine` no longer run in the `release` environment: they
read no secret (the workflow's own token, with `contents: write`), so the
environment's `v*` tag policy no longer stands behind them and only their `if:`
gates them to a `v*` ref.

## Action pinning and supply chain

Since 2026-11-29 every third-party action in `ci.yml` and `cron.yml` is pinned
by commit SHA, with its exact version as a comment. Since 2026-12-09
`.github/dependabot.yml` (`github-actions`, weekly on Monday) refreshes the
`uses:` references. Since the move onto `kryptic-sh/actions` (the CI section
below) that repository's actions are pinned by commit SHA with a version comment
(see `ci.yml`), and the Alpine and Arch image digests are the actions' own
defaults. The packages `aur-bin` installs from Arch's mirrors at run time are
not pinned; `pacman` checks their signatures. `publish-crates` runs
`kryptic-sh/actions` code with `CARGO_REGISTRY_TOKEN`, and `aur-bin`, `brew-tap`
and `scoop-bucket` run it with their SSH keys, so a changed pin there would
reach those secrets.

Dependabot pull requests no longer get CI: before merging one, run the CI
workflow on its branch with `workflow_dispatch`
(`gh workflow run ci.yml --ref <branch>`), which runs every check and the
dry-run build, skipping the tag-gated release jobs and the main-only
`rehearse-release`, and merge only when that run is green.

## setup-zig cache verification

`step-security/setup-zig` v2.2.2 was adopted for its Node.js 24 runtime after a
confined source audit. Fresh Zig archives are verified with Zig's minisign key,
but archives restored from GitHub Actions cache are extracted and executed
without re-verification. The current workflow limits that residual risk to a
public repository on GitHub-hosted runners with a literal Zig version and pins
the action to its audited commit. Revisit this dependency when `mlugg/setup-zig`
ships a Node.js 24 release or the replacement verifies cache hits. Checked
2026-11-28: `mlugg/setup-zig`'s newest release, v2.2.1, still runs on `node20`,
and v2.2.2 is still `step-security`'s newest.

## Release rehearsal

- **The bump commit's `rehearse-release` run skips the `aur-bin`, `brew-tap` and
  `scoop-bucket` dry runs** (2026-12-14): they read the `.sha256` files of the
  release of the current version, which does not exist until the tag, so the
  step that finds no release skips them with a notice. The first run of those
  channels against a new version is the real one. The package channels' metadata
  (description, license, homepage, maintainer, completions, man and Scoop notes)
  comes from hrdr's Cargo metadata: `apps/hrdr/Cargo.toml` (with its
  `[package.metadata.kryptic]` table) and the license, homepage and authors it
  inherits from `[workspace.package]` in the root `Cargo.toml`; the workflow
  passes none of it.

- **Nothing is pushed to `main` between a release's bump commit and its tag**
  (2026-12-21): a newer push to `main` cancels an older `main` run (the
  `concurrency` block in `ci.yml`), so a push in between would cancel the bump
  commit's run before it can go green.

## Publishing crates

- **`publish-crates` against the old publish script.** The old job skipped any
  version already on crates.io, retried a `429` up to six times (the timestamp
  crates.io gives, else eleven minutes) and paused 25 s after each crate.
  `crates-publish` waits out a `429` until the time crates.io names (else eleven
  minutes) plus up to 30 s at random, and gives up once the run's waits would
  pass 90 minutes; the `timeout-minutes` of `publish-crates` must leave room for
  that. It skips a published version only when it is the same code and fails
  otherwise, which is stricter: a re-run of a tag whose crates were published
  from a different tree now fails instead of skipping. It also waits for the
  sparse index to list each crate it published, where the old script paced a
  fixed 25 s and let cargo wait for the index.

- **A new workspace member is published without a decision.** The old `ORDER`
  list and its drift check made every new publishable member an explicit choice
  before a release. `crates-publish` publishes every member without
  `publish = false`, so a new one goes to crates.io on the next tag as a
  brand-new crate, under crates.io's new-crate rate limit. The action's `crates`
  input only names which crates to publish and in what order, so it cannot
  restore the check; a member that should stay private needs `publish = false`
  before the tag. `hrdr-test-support` and `hrdr-transcript-wasm` are the private
  members today.
