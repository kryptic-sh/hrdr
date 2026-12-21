# 31 — Split large files into modules

Status: **planned** — owner request 2026-12-21. The rules are in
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

## Survey (origin/main 22c646c, 2026-12-21)

Production / inline-test lines. Most of the bulk is tests: in the agent, llm and
tools crates inline `mod tests` blocks are 45–75% of each file.

| File                                                                              | Prod / tests      | Verdict                                                                                                                                                                                                      |
| --------------------------------------------------------------------------------- | ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `hrdr-tui/src/app/e2e.rs`                                                         | 0 / 25,210        | split by area into `e2e/` (precedent: `e2e/{ask,messaging,…}.rs`)                                                                                                                                            |
| `hrdr-agent/src/mock_server.rs`                                                   | 0 / 11,402        | `mock_server/` directory: harness in `mod.rs`, tests by area                                                                                                                                                 |
| `hrdr-agent/src/hub/server.rs`                                                    | 3,685 / 8,365     | six responsibilities: `hub/server/{config,store,state,node,http,sse,http_util,pwa,lifecycle,auth}.rs`                                                                                                        |
| `hrdr-agent/src/lib.rs`                                                           | 1,798 / 8,363     | `models_tool.rs`, `system_prompt.rs`; disperse the grab-bag tests to their owning modules                                                                                                                    |
| `hrdr-agent/src/delegation.rs`                                                    | 4,371 / 4,507     | `delegation/{slots,background,restore,task_config,task_tool,cancel,release,peer_access,workspace_map,profiles}.rs`                                                                                           |
| `hrdr-agent/src/session.rs`                                                       | 3,019 / 4,976     | `session/{state,store,lock,retention,naming}.rs`                                                                                                                                                             |
| `hrdr-tui/src/ui.rs`                                                              | 5,215 / 2,748     | `ui/{modals,panels,status,assembly,tool_group,tool_render}.rs`                                                                                                                                               |
| `hrdr-tui/src/app.rs`                                                             | 5,754 / 1,944     | `app/{types,startup,keys,input,mouse,panes,config_reload,turn_events,file_watch,tests}.rs`                                                                                                                   |
| `hrdr-agent/src/config.rs`                                                        | 3,695 / 2,170     | `config/{providers,env,persist}.rs`, types stay                                                                                                                                                              |
| `hrdr-tools/src/lib.rs`                                                           | 3,153 / 2,447     | `items`, `background`, `paths`, `attach`, `secrets`, `registry`, `output`                                                                                                                                    |
| `hrdr-llm/src/client.rs`                                                          | 2,349 / 3,505     | `wire_log`, `errors`, `backend`; `impl Client` stays                                                                                                                                                         |
| `hrdr-agent/src/registry.rs`                                                      | 2,691 / 2,847     | tests out only; plan 26 restructures the production code                                                                                                                                                     |
| `hrdr-agent/src/turn_loop.rs`                                                     | 2,822 / 528       | `turn_loop/{acp,tools}.rs`, `run` stays                                                                                                                                                                      |
| `hrdr-tui/src/app/commands.rs`                                                    | 2,605 / 562       | `usage_view.rs`, `pickers.rs`; `TuiHost` waits for plan 28                                                                                                                                                   |
| `hrdr-tools/src/tools/shell.rs`                                                   | 1,775 / 2,156     | `shell/background.rs`; tests out                                                                                                                                                                             |
| `hrdr-tools/src/sandbox.rs`                                                       | 1,634 / 2,180     | OS backends to `sandbox/backend_*.rs` (cfg-gated: CI-only check)                                                                                                                                             |
| `prompt.rs`, `hub/client.rs`, `anthropic.rs`, `memory.rs`, `messaging/network.rs` | under ~2,100 prod | tests out only                                                                                                                                                                                               |
| `compaction.rs`                                                                   | 1,913 / 957       | leave: one responsibility                                                                                                                                                                                    |
| `apps/hrdr/src/main.rs`                                                           | 2,405 total       | done: exit-code table to `run_exit.rs`, headless runner (`run_headless`, `event_json`, `sanitize_terminal_text`, `chrome_fragment`) to `headless.rs`; later the trust gate, retention CLI and colour helpers |

## Slices, in order

1. `hrdr-tools/src/lib.rs`: one commit per module (`items`, `background`,
   `paths`, `attach`, `secrets`, `output`, `registry`), each with its test
   section. `#[cfg(unix)]`/`#[cfg(windows)]` pairs (`plain_spelling`,
   `file_identity`, `ensure_private_dir`) move together; run the windows-gnu
   clippy cross-check.
2. Tests out to a sibling `tests.rs`, one commit per file: `llm/anthropic.rs`,
   `llm/client.rs`, `tools/memory.rs`, `tools/sandbox.rs`,
   `tools/tools/shell.rs`, `agent/prompt.rs`, `agent/hub/client.rs`,
   `agent/registry.rs`.
3. `mock_server.rs` to `mock_server/`: the harness (`MockResp`, `MockServer`,
   the chunk builders, `test_cfg`, `Agent::run_input`, and the helpers `lib.rs`,
   `messaging/tests.rs`, `provider_usage.rs` and `turn_loop.rs` import) first,
   then one commit per test area.
4. `delegation.rs` cold seams: `profiles`, `task_config`, `slots`,
   `workspace_map`, then the named test modules. The messaging half waits for
   plan 26.
5. `session.rs`: `lock`, `retention`, `naming`, then `state` — before plan 24
   slice 2b, which moves the durable format into `hrdr-transcript`.
6. `ui.rs`: `modals`, `panels`, `status`, then `tool_group` (before plan 24
   slice 3 replaces the grouping), then `assembly`.
7. `config.rs`: `providers`, `env`, `persist`, and the config tests out of
   `lib.rs`.
8. `hrdr-agent/src/lib.rs`: `models_tool.rs`, `system_prompt.rs`, then the tests
   dispersed to the modules they test.
9. `hub/server.rs`: production modules, then test areas, between plan 21 slices.
   Check `include_str!` paths and the hub's `check-build` script.
10. `llm/client.rs` production split; `turn_loop.rs` `acp` and `tools`;
    `commands.rs` `usage_view` and `pickers`; the sandbox OS backends (needs a
    CI round trip).
11. `e2e.rs` by area, one or two areas per commit, `hub.rs` first, only while no
    writer has e2e open. The helpers defined mid-file (`subagent_entry`,
    `register_subagent_with_tool`, `finished_subagent_entry`, `tool_block`,
    `queued_peer`, `png_bytes`, `install_png_clipboard`, `startup_checks_app`)
    move to the harness first.
12. `app.rs` (`types`, `keys`, `mouse`, `input`, `startup`, `config_reload`,
    `turn_events`, `file_watch`, `tests`): right after plan 27 slice 1 lands and
    before plan 28 slice 1 and plan 30 slice 3, so each of those diffs lands in
    one file.

## Ordering against the other plans

Slices 1–8 touch nothing a tier-2 slice in flight is editing and can start now.
Slice 9 goes between plan 21 slices, 11 between slices that add e2e tests, 12 in
the window after plan 27 slice 1. `registry.rs`'s production code is left to
plan 26 and `TuiHost` to plan 28, which restructure them anyway.
