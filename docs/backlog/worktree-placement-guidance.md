# Worktree placement and shared build-cache guidance

_2026-12-31_

Parallel writer sub-agents get their own git worktree inside the working
directory (`git worktree add`, passed as `cwd`), but the repository has no
guidance on where to place one or how to build in it. A worktree created inside
`target/` was wiped by `cargo clean`/disk cleanup together with its uncommitted
work (2026-12-31, in a sibling project), because build directories are
disposable by definition.

## What is open

- Add concise guidance to `AGENTS.md` and `docs/subagent-guide.md`: place
  parallel-writer worktrees under `.worktrees/<name>` at the repository root,
  exclude `.worktrees/` in `.git/info/exclude` (local, untracked), and never
  place one inside `target/` or another build directory.
- State the build-cache convention: share the warm target directory with
  `CARGO_TARGET_DIR` and tell worktree coders never to run `cargo clean` or
  delete shared build output; stop and report if disk is short.
- State the cleanup flow: rebase/cherry-pick the reviewed branch onto main,
  remove the worktree, delete the branch, and never leave stale branches.

## What it would take

A small docs-only slice through coder → reviewer; keep it generic (no host names
or home paths), match existing `docs/subagent-guide.md` and `AGENTS.md` wording,
and run prettier.
