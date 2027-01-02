# Known issues

Faults met here that we cannot fix ourselves. Our own bugs are in the
[backlog](backlog/README.md).

## GitHub had no macOS runner for a job

- **Affects:** the macOS arm64 runners that GitHub hosts.
- **Looks like:** the job `macos (checks; darwin build)` ends as "cancelled"
  after 30 minutes with no steps, with the annotation "The job was not acquired
  by Runner of type hosted even after multiple attempts". Later jobs that need
  it are skipped.
- **Cause:** capacity constraints for macOS arm64 runners, by GitHub's own
  annotation. Seen 2026-12-28, run 52142550104. Earlier macOS cancellations, at
  15 minutes and without a known cause, are in
  [testing.md](testing.md#ci-know-how).
- **Avoid it:** when the run has finished, rerun the failed and cancelled jobs,
  or let the next push run everything. It says nothing about the code.
- **Upstream:** not reported.
- **Delete when:** unknown.

## ld warns that __eh_frame is too large

- **Affects:** the lib test binary of `hrdr-agent` on macOS arm64, in CI: runner
  image `macos-26-arm64` 20261215.0569.1 and its Xcode linker, Rust 1.101.0.
- **Looks like:**
  `ld: __eh_frame section too large (max 16MB) to encode dwarf unwind offsets in compact unwind table`,
  reported by rustc's `linker_messages` lint. The job denies warnings, so it
  ends with "`hrdr-agent` (lib test) generated 1 warning".
- **Cause:** seen 2027-01-02 on pull request #73, and not in the run of #71, the
  branch below it. Inferred: the code and tests #73 adds took the section over
  the limit. By the message, what suffers is the speed of unwinding.
- **Avoid it:** the crate's root allows `linker_messages` for macOS test builds
  only. That also hides any other linker warning from this binary. Removing it:
  [backlog](backlog/macos-linker-messages-allow.md).
- **Upstream:** none known.
- **Delete when:** unknown, retry when the macOS runner image changes its Xcode.
