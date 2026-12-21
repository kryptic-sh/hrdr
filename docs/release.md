# Release and CI

How the CI and release pipeline is set up and protected, and how its publishing
jobs behave.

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
`uses:` references (the SHA-pinned third-party actions and the tag-pinned
`kryptic-sh/actions`). Since the move onto `kryptic-sh/actions` (the CI section
below) that repository's actions are pinned by exact tag (`v0.6.3`), not by
commit, and the Alpine and Arch image digests are the actions' own defaults. The
packages `aur-bin` installs from Arch's mirrors at run time are not pinned;
`pacman` checks their signatures. `publish-crates` runs tag-pinned
`kryptic-sh/actions` code with `CARGO_REGISTRY_TOKEN`, and `aur-bin`, `brew-tap`
and `scoop-bucket` run it with their SSH keys, so a re-pointed tag there would
reach those secrets.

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
  channels against a new version is the real one. The Homebrew formula's `desc`
  is `BREW_DESCRIPTION`, the capitalized form of `APK_DESCRIPTION`, because
  `brew style` refuses a description that starts in lower case.

- **Nothing is pushed to `main` between a release's bump commit and its tag**
  (2026-12-21): a newer push to `main` cancels an older `main` run (the
  `concurrency` block in `ci.yml`), so a push in between would cancel the bump
  commit's run before it can go green.

## Publishing crates

- **`publish-crates` against the old publish script.** The old job skipped any
  version already on crates.io, retried a `429` up to six times (the timestamp
  crates.io gives, else eleven minutes) and paused 25 s after each crate.
  `crates-publish` keeps the same `429` handling, but skips a published version
  only when it is the same code and fails otherwise, which is stricter: a re-run
  of a tag whose crates were published from a different tree now fails instead
  of skipping. It also waits for the sparse index to list each crate it
  published, where the old script paced a fixed 25 s and let cargo wait for the
  index.

- **A new workspace member is published without a decision.** The old `ORDER`
  list and its drift check made every new publishable member an explicit choice
  before a release. `crates-publish` publishes every member without
  `publish = false`, so a new one goes to crates.io on the next tag as a
  brand-new crate, under crates.io's new-crate rate limit. The action's `crates`
  input only names which crates to publish and in what order, so it cannot
  restore the check; a member that should stay private needs `publish = false`
  before the tag.
