# Open Dependabot PRs on the workflows

Raised 2026-12-22.

**Open:** PRs #27 (`actions/upload-artifact` 7.0.1 to 7.0.2), #41
(`taiki-e/install-action` 2.90.11 to 2.91.4), #30 (`actions/download-artifact`
4.3.0 to 8.0.2) and #34 (`actions-rust-lang/setup-rust-toolchain` 1.17.0 to
2.0.2, `fuzz.yml` only). #30 and #34 passed CI before the pull request trigger
was dropped, but no run exercised either bump: the release job runs on tags only
and `fuzz.yml` never ran on pull requests. The current heads of #27 and #41 have
no CI run.

**What it takes:** either take them in one hrdr slice, dispatching both `ci.yml`
and `fuzz.yml` on its branch, or leave them. A dispatch does not reach the
release job, the only user of #30, and #34 goes away if `fuzz.yml` moves to the
shared `rust-setup`.

**Options:** take them in one hrdr slice with both workflows dispatched on the
branch, or leave them.

**Recommendation (not an answer):** leave them until answered — neither current
head has a CI run, #30 is used only by the tag-only release job, and #34 goes
away if `fuzz.yml` moves to the shared `rust-setup`.

**Evidence:** `.github/workflows/fuzz.yml`, `.github/dependabot.yml`; PR heads
live on GitHub.
