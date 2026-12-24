# Release gate for v0.34.0

Raised 2026-12-23 (owner decision; supersedes the earlier “next cut waits until
tiers 1 and 2 have all landed”). Updated 2026-12-25 on wrap-up.

**State:** all pre-`v0.34.0` release work has landed on `main` (`c18fb4e`, green
CI run `51677545521`). The version bump and `CHANGELOG.md` audit (`Cargo.toml`,
`Cargo.lock`, `fuzz/Cargo.lock`, `CHANGELOG.md`) passed dual review (0 blockers,
0 nits) and is parked on branch `park/v0.34.0-bump` (`f1bdf50`) because its
local gate was interrupted mid-run during `pty`.

**What is left:**

1. Rebase `park/v0.34.0-bump` onto `main` (if needed), run the full gate on it,
   fast-forward `main`, delete `park/v0.34.0-bump`, and push `main`.
2. Wait for `main` CI to go green on the bump commit, then tag `v0.34.0`, push
   the tag, and watch the release workflow to confirmed publish across all
   targets (GitHub Release, crates.io, Alpine `.apk`, Homebrew, Scoop, AUR
   `hrdr-bin`).
3. Update the local install with `paru` (`hrdr-bin`) without restarting the
   running session or hub (the owner restarts it), and remove this backlog item.

The priority queue in the backlog README remains the work queue (starting with
the plans restructure after `v0.34.0`).
