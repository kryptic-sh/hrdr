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
