# 31 — Split large files into modules

Status: **in progress** — owner request 2026-12-21. The rules are in
[AGENTS.md](../../AGENTS.md) "File size": one responsibility per file,
production and test lines counted apart, production code split past about 1,500
lines or a second responsibility, test modules split by feature area past about
3,000.

Every slice here is a **pure move** in its own commit: split along a seam the
code already has, keep the public surface (`pub use` from the old path), change
no behaviour, and touch no wording. A child module sees its parent's private
items, so most moves compile with `use super::*`; the exceptions are items
shared between sibling modules (`pub(super)`), `include_str!` paths that are
relative to the moved file, and tests relocated out of a crate root (imports
adjusted). The reviewer checks each slice is a move and nothing else.

## Survey

Measured on 2026-12-22; a slice that changes a listed file measures its row
again. Production / inline-test lines. Test lines are those of each inline
`#[cfg(test)] mod … { }` block, its wrapper lines and attributes included; a
file whose tests live in a sibling counts 0, apart from such a block that only
declares them (`delegation/mod.rs`). `e2e.rs` is itself a test module.

| File                                  | Prod / tests  | Verdict                                                                                    |
| ------------------------------------- | ------------- | ------------------------------------------------------------------------------------------ |
| `hrdr-tui/src/app/e2e.rs`             | 0 / 25,544    | split by area into `e2e/` (precedent: `e2e/{ask,messaging,…}.rs`)                          |
| `hrdr-agent/src/delegation/mod.rs`    | 74 / 30       | split: declarations and re-exports only                                                    |
| `hrdr-tui/src/app.rs`                 | 5,814 / 1,927 | `app/{types,startup,keys,input,mouse,panes,config_reload,turn_events,file_watch,tests}.rs` |
| `hrdr-llm/src/client.rs`              | 600 / 0       | leave: the client, its construction and settings                                           |
| `hrdr-agent/src/turn_loop.rs`         | 719 / 39      | leave: `run` stays; the rest is in `turn_loop/`                                            |
| `hrdr-tui/src/app/commands.rs`        | 2,603 / 562   | `usage_view.rs`, `pickers.rs`; `TuiHost` waits for plan 28                                 |
| `hrdr-tools/src/sandbox.rs`           | 1,635 / 0     | OS backends to `sandbox/backend_*.rs` (cfg-gated: CI-only check)                           |
| `hrdr-agent/src/messaging/network.rs` | 118 / 0       | split into `network/`; leave. Largest part: `listener.rs`, 732 / 0                         |
| `hrdr-agent/src/compaction.rs`        | 1,908 / 1,344 | leave: one responsibility                                                                  |
| `apps/hrdr/src/main.rs`               | 670 / 0       | leave: splitting `run_main` is a refactor, [in the backlog](../backlog.md)                 |

## Slices, in order

1. `delegation/mod.rs`: the modules its row lists, once plan 26 has landed.
   28a24582 left that code in place for it.
2. `apps/hrdr/src/main.rs`: the move-only commits of the backlog entry
   [`apps/hrdr/src/main.rs` becomes a thin entry point](../backlog.md), one per
   seam. Its last step, splitting `run_main`, is a refactor, not part of this
   plan, and stays in the backlog.
3. `llm/client.rs` production split; `turn_loop.rs` `acp` and `tools`;
   `commands.rs` `usage_view` and `pickers`; the sandbox OS backends (needs a CI
   round trip).
4. `e2e.rs` by area, one or two areas per commit, `hub.rs` first, only while no
   writer has e2e open. The helpers defined mid-file (`subagent_entry`,
   `register_subagent_with_tool`, `finished_subagent_entry`, `tool_block`,
   `queued_peer`, `png_bytes`, `install_png_clipboard`, `startup_checks_app`)
   move to the harness first.
5. `app.rs` (`types`, `startup`, `keys`, `input`, `mouse`, `panes`,
   `config_reload`, `turn_events`, `file_watch`, `tests`): right after plan 27
   slice 1 lands and before plan 28 slice 1 and plan 30 slice 3, so each of
   those diffs lands in one file.

## Ordering against the other plans

Slice 1 waits for plan 26. Slices 2 and 3 can start now. Slice 2 is best done
before plan 30 slice 7, which rewrites `chrome_line` in `main.rs`. Slice 3's
`commands.rs` part and slice 4 are best done before plan 30 slice 3, which
rewrites the key handlers in `commands.rs` and the key constructors in `e2e.rs`.
In each case, whichever lands second follows the code to its new file. Slice 4
goes between slices that add e2e tests. Slice 5 goes after plan 27 slice 1 and
before plan 28 slice 1 and plan 30 slice 3. `registry.rs`'s production code is
left to plan 26 and `TuiHost` to plan 28, which restructure them anyway.
