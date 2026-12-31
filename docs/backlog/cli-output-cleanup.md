# CLI output cleanup: hidden `__peer` in completions and a maintainer note in `--help`

Raised 2026-12-22.

**Open:** two CLI text leaks:

- Shell completions offer the hidden `__peer` command: the bash, zsh and fish
  output of `hrdr --completions` all name `__peer`, since `clap_complete` does
  not skip `hide = true`. Fix as gatr did for `__hold` (gatr `219db6b`), with a
  test over every shell; filter hidden subcommands in completion generation.
- `hrdr --help` prints a maintainer note: the `--sandbox-writable-root` doc
  comment in `apps/hrdr/src/cli.rs` includes "The 'repeat' is load-bearing
  documentation, not a stylistic note: …" and the "…would silently break
  `cargo build`" aside, which explain the wording to a developer, not the flag
  to a user. Move the asides to a plain `//` comment so `--help` shows only
  user-facing text.

**What it takes:** completion filtering with a per-shell test, and moving the
asides out of the clap doc comment.

**Parked:** implementation is on `wt/cli-output-cleanup` at `a027de4` (pushed);
the four review nits were applied and only the final re-review was cancelled
when the slice was parked. Resume by re-reviewing, rebasing onto `main`, adding
the changelog entry and deleting this item.
