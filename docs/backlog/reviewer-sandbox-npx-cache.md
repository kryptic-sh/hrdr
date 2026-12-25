# Writable temp cache for `npx` inside read-only reviewer sandbox

2026-12-26.

In `hrdr run --agent reviewer`, the read-only sandbox blocks writes to the
default npm cache (`EACCES`), so `npx --yes prettier@<ver> --check` fails.
Reviewers then fall back to older system/editor binaries on `PATH` (e.g. Mason's
`prettier` 3.8.3), which produce false formatting blockers and diverge from CI's
pinned version.

What is needed:

- Point `npm_config_cache` (or `XDG_CACHE_HOME`) inside the read-only reviewer
  sandbox at a private writable scratch directory, or allow read-only access to
  the host's existing npm cache so pinned `npx` checks work without modifying
  the workspace.
