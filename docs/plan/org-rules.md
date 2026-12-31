# Shared organisation rules for existing code

Status: **in progress** — docs layout conversion (slice 1) completed 2026-12-25:
the backlog conversion, `docs/plan/README.md` rename, deletion of shipped plans
04 and 05, and retired/merged plans 20/22/23 are done; remaining plan/slice
citations in Rust files are tracked in slice 8 below. The rest starts after the
jail work, in the order within it. Figures re-checked 2027-01-01 in
[Measurements](#measurements) below; no slice is started.

**Direction (owner, 2026-12-23):** hrdr takes the shared kryptic-sh rules in the
marked block of [AGENTS.md](../../AGENTS.md). This plan is the refactor work
those rules ask of existing code: no new features, and each slice lands as a
refactor of its own, apart from moves and behavioural changes.

## Measurements (2026-12-23)

Re-check (2027-01-01): the workspace has **10 members** now
(`crates/hrdr-transcript-wasm` was added), there is still no
`[workspace.lints.clippy]` and no `[lints]` in any member or `fuzz/`, and the
`cargo fmtv` alias exists in `.cargo/config.toml`.
`find crates apps -type f -name mod.rs | wc -l` = 27: 9 test/shared helpers (the
four `tests/mod.rs` roots, `lib_tests/mod.rs`, `mock_server/mod.rs`,
`mock_server/subagents/mod.rs`, `apps/hrdr/tests/common/mod.rs` and
`crates/hrdr-agent/tests/common/mod.rs`) and 18 production `mod.rs` files.
`x.rs` with a sibling `x/` directory = 33; split-out test files = 32 `tests.rs`
against 26 `*_tests.rs`, the two `#[path]` files unchanged. The ten bare
`CAP`/`LIMIT` names below are still present, and the slice 8 citation list still
matches every file it names.

- **Workspace members:** 9 (`crates/hrdr-agent`, `hrdr-app`, `hrdr-editor`,
  `hrdr-llm`, `hrdr-test-support`, `hrdr-tools`, `hrdr-transcript`, `hrdr-tui`
  and `apps/hrdr`). `fuzz/` is a workspace of its own (`[workspace]` in
  `fuzz/Cargo.toml`, single package `hrdr-fuzz`), so the root lints table cannot
  reach it. `grep -rn 'lints' --include='Cargo.toml' .` finds no
  `[workspace.lints]` and no `[lints]` in any member or in `fuzz/`; clippy was
  not run.
- **Module file style:** `find crates apps -type f -name mod.rs | wc -l` = 21;
  `x.rs` with an `x/` directory beside it = 28 (scanning `*.rs` except `mod.rs`,
  `lib.rs`, `main.rs`, `build.rs`). Eight of the 21 `mod.rs` are test modules or
  the shared test helper: the four `tests/mod.rs` roots
  (`crates/hrdr-agent/src/hub/client/tests/mod.rs`, `hub/server/tests/mod.rs`,
  `prompt/tests/mod.rs`, `crates/hrdr-llm/src/client/tests/mod.rs`),
  `crates/hrdr-agent/src/lib_tests/mod.rs`, `mock_server/mod.rs` and
  `mock_server/subagents/mod.rs` (the mock server is `#[cfg(test)]`) and
  `apps/hrdr/tests/common/mod.rs`. That leaves 13 production `mod.rs` against 28
  `x.rs`. **Recommendation: `x.rs`** (28 against 13; keep only
  `apps/hrdr/tests/common/mod.rs`, which the block requires as a shared helper
  under `tests/`).
- **Split-out test file style:** 25 `tests.rs` files; 17 named `*_tests.rs`, of
  which 2 are split out with `#[path]`
  (`crates/hrdr-tools/src/local_ipc/registration_tests.rs`,
  `transport_tests.rs`) and 15 are submodules under `delegation/tests/` and
  `lib_tests/`. The repository mixes styles; the block default is
  `<module>/tests.rs`, and 25 against 2 split-out files favours it.
- **Names breaking the naming rules (not exceptions):**
  - Config keys lacking a unit: `context_window` (tokens), `compaction_reserved`
    (tokens), `todo_ttl` (turns), `scrollback` (transcript entries).
    `prompt_cache_ttl` carries its unit in the string value (`"5m"`/`"1h"`), and
    `auto_compact_size` is the typed `AutoCompactSize` (percent or tokens), so
    neither is a bare number.
  - Constants with a bare `CAP`/`LIMIT` (12 declarations, 10 distinct names):
    `TUI_EVENT_CAP` (1024 channel events,
    `crates/hrdr-tui/src/app/turn_msg.rs`), `UI_STREAM_CAP` (1024 streamed
    events, `crates/hrdr-agent/src/turn_loop/tools.rs`), `MODELS_ROW_CAP` (50
    rows, `crates/hrdr-agent/src/models_tool.rs`), `SEARCH_BODY_CAP` (8 MiB of
    bytes, `crates/hrdr-tools/src/web.rs`), `OUTPUT_LIMIT` (16 KiB of bytes,
    `crates/hrdr-tools/src/proc.rs`, declared for `CommandRunner` and exported
    as `CommandProbeRunner`), `BASH_LINE_CAP` (8192 bytes per line,
    `crates/hrdr-tools/src/tools/mod.rs`), `MCP_STDIN_CAP` (64 queued messages,
    `crates/hrdr-tools/src/mcp/mod.rs`), `WORD_LIMIT` (100 words, test-local,
    `crates/hrdr-agent/src/shell_failure_note.rs`), `PROBE_MARKER_LIMIT` (5 s
    `Duration`, `apps/hrdr/tests/headless.rs`), and `CAP` itself twice
    (test-local, 4 and 8, `crates/hrdr-tui/src/app/tests.rs` and
    `crates/hrdr-tools/src/lib.rs`). `DEFAULT_MAX_OUTPUT` and
    `DEFAULT_READ_LIMIT` are the exceptions kept in AGENTS.md.
  - Environment variables without `HRDR_`: none in `crates/` and `apps/`.
    Scanning `env::var`, `env::var_os`, `env::set_var`, `env::remove_var`,
    `.env(` and `.env_remove(` over `crates/`, `apps/`, `scripts/` and
    `.github/` (with the constant names resolved, test helpers included) finds
    only `HRDR_` names plus names owned by other tools (those hrdr reads or
    scrubs are kept in AGENTS.md: platform, editor, locale, CI, Cargo, Git,
    provider keys, `SEARXNG_URL`, `CODEX_HOME`, `GH_TOKEN`, `CLICOLOR`,
    `RUSTUP_HOME`, `TMP*`, `HOSTNAME`), and hrdr's own `MAX_TOTAL_TIME` in
    `.github/workflows/fuzz.yml` and `TAG` and `REPOSITORY` in
    `.github/workflows/ci.yml`, all renamed in slice 5.
- **`#[allow]` without a reason:** 24 direct attributes in 13 files (22
  `clippy::too_many_arguments`, 1 `unused_imports`, 1
  `clippy::type_complexity`), plus the inner `#![allow(dead_code)]` in
  `apps/hrdr/tests/common/mod.rs`; none carries `reason =`, and no `#[expect]`
  exists. Plus 5 `#[cfg_attr(..., allow(...))]`: 4 `allow(dead_code)` in
  `crates/hrdr-tools/src/sandbox/backend_macos.rs` (3) and `backend_windows.rs`
  (1), and 1 `allow(unused_variables)` in `crates/hrdr-tools/src/sandbox.rs`.
- **Typed errors:** `docs/architecture.md` names no crate meant for other
  projects: every crate is hrdr's own (`hrdr-agent` owns all agent logic,
  `hrdr-app` is agent/TUI glue, `hrdr-transcript` is the pure shared model for
  hrdr's TUI and hub PWA, the rest support the same app). The typed-error rule
  therefore asks no rewrite of existing error types or `anyhow` use.

## Slices

2. **Workspace clippy lints (10 members, 0 tables today; `fuzz/` separately).**
   Add `[workspace.lints.clippy]` to the root `Cargo.toml`: deny `or_fun_call`
   and `unused_peekable`; warn `assigning_clones`, `format_push_string`,
   `manual_let_else`, `map_unwrap_or`, `use_self` and `redundant_pub_crate`.
   Give every member its `[lints]` table in the same change (`workspace = true`
   where clean; an empty `[lints]` where not clean yet); there are no
   member-specific lint settings to move. A crate's empty `[lints]` becomes
   `workspace = true` in the commit that makes it clean. `fuzz/` is a workspace
   of its own, so it gets the same lints in its own `[lints.clippy]` (the
   block's single-crate form). Fix what clippy finds in per-crate commits, not
   in moves. Do not run clippy for this plan's writing; the slice runs it.
3. **One module file style: `x.rs` (33 `x.rs` with a sibling directory already,
   18 production `mod.rs` left at the 2027-01-01 re-check).** Convert those 18
   `mod.rs` files (all 27 except the 9 test/shared ones listed above) to `x.rs`
   with their directories beside them, as move-only commits with the same
   test-name list before and after.
4. **One split-out test file style: `tests.rs` (32 `tests.rs` files against 26
   `*_tests.rs` at the 2027-01-01 re-check).** Move
   `local_ipc/registration_tests.rs` and `transport_tests.rs` (the two split-out
   `#[path]` files) to the `<module>/tests.rs` spelling and drop their `#[path]`
   attributes; leave the 24 `*_tests.rs` test-submodule files
   (`delegation/tests/`, `lib_tests/`, `registry/`, `session_host/`,
   `hrdr-app/src/commands/`, `hrdr-tools/src/sandbox/`) as they are unless the
   reviewer asks for them too.
5. **Config key names (4 keys) and the workflow variables.** Rename
   `context_window` (also `[providers.<name>].context_window`),
   `compaction_reserved`, `todo_ttl` and `scrollback` so the unit is in the
   name, with their env vars and CLI flags where they exist, as separate
   breaking changes before 1.0 (no alias kept, per AGENTS.md): the status-line
   JSON names are a separate exception and stay. It also renames the workflow
   env var `MAX_TOTAL_TIME` in `.github/workflows/fuzz.yml` to
   `HRDR_FUZZ_MAX_TOTAL_TIME_SECS` and the `TAG` and `REPOSITORY` env vars in
   `.github/workflows/ci.yml` to `HRDR_TAG` and `HRDR_REPOSITORY`.
6. **Constants with a bare `CAP`/`LIMIT` (12 declarations, 10 distinct names).**
   Rename the 10 distinct names above to the block's constant forms
   (`*_CAPACITY`, `*_MAX_BYTES`, or a unit in the name) and update their call
   sites; test-local constants included.
7. **`#[allow]` without a reason (24 + inner + 5 `cfg_attr`).** Replace each
   with `#[expect(lint, reason = "…")]` on the smallest item where the lint
   fires always, and keep `#[allow(lint, reason = "…")]` only for a
   platform/feature/test-gated firing (the five `cfg_attr` allows included).
   Re-check the inner `#![allow(dead_code)]` in `apps/hrdr/tests/common/mod.rs`
   and the two inline-comment allows (`system_prompt.rs`, `anthropic.rs`).
8. **Existing plan/slice citations (list below).** Clean these when their file
   is touched or in one cleanup commit; only the backlog and open plans keep
   slice citations, and shipped plans are deleted. Links from lasting docs to
   plans that are still open (`docs/messaging.md` to
   [messaging-router](messaging-router.md), `docs/tui.md` to
   [ttyr-migration](ttyr-migration.md)) go when that plan ships. The 2026-12-25
   docs layout conversion fixed the docs links and the `docs/plan/README.md`
   rename; the remaining Rust-file citations, including the plan-05 citations in
   `statusline.rs` and `hudr_status.rs` and the plan-04 link in `background.rs`,
   are listed below and cleaned as their files are touched. File paths with the
   cited text:

   - `crates/hrdr-app/src/background.rs` — "Slice 3 of [the background panel
     plan]" (plan 04, deleted)
   - `crates/hrdr-app/src/statusline.rs` — "See plan 05 and the backlog" (plan
     05, deleted)
   - `crates/hrdr-tui/src/hudr_status.rs` — "the native path in plan 05" (plan
     05, deleted)
   - `crates/hrdr-agent/src/templates/commands/plan.md` —
     `docs/plan/00-index.md` (renamed to `docs/plan/README.md`)
   - `crates/hrdr-agent/src/templates/committing_main.md` —
     `docs/plan/00-index.md` (renamed to `docs/plan/README.md`)
   - `crates/hrdr-agent/src/prompt/tests/bookkeeping.rs` — `"00-index"` (follows
     the template wording)
   - `crates/hrdr-tui/src/ui/panels.rs` — "slice 1 lists what is"
   - `crates/hrdr-tui/src/app/e2e/persistence.rs` — "Regression against Slice 3"
   - `crates/hrdr-tui/src/app/e2e/background.rs` — "Background command panel
     (slice 1)"
   - `crates/hrdr-tui/src/app/e2e/agent_panes.rs` — "Slice 2 from the pane's
     side" and "The slice's point"
   - `crates/hrdr-tui/src/app/e2e/attachments.rs` — "The slice's point"
   - `crates/hrdr-tui/src/app/e2e/models.rs` — "the login slice seeds"
   - `crates/hrdr-tui/src/app.rs` — "needs somewhere durable and is its own"
   - `crates/hrdr-agent/src/registry/runs.rs` — "Slice 2 rebuilds it"
   - `crates/hrdr-agent/src/registry/entry.rs` — "until slice 2 rebuilds one"
     and "what gives it an `Agent` again"
   - `crates/hrdr-agent/src/mock_server/subagents/continuations.rs` — "Slice 2's
     point"
   - `crates/hrdr-agent/src/resolve.rs` — "this slice deliberately does NOT" and
     "A later slice wiring `resolve()`" and "this slice permits none"
   - `crates/hrdr-agent/src/session/tests.rs` — "The whole point of the slice"
   - `crates/hrdr-tools/src/sandbox/backend_macos.rs` — "§4 slice 8, verbatim"
   - `crates/hrdr-tools/src/sandbox/backend_windows.rs` — "separate slice —
     until then"
   - `crates/hrdr-tools/src/sandbox/tests.rs` — "the slice-3/5/6 trap"
   - `docs/testing.md` — "the slice's tests ran on"

9. **Typed errors: no slice.** Per `docs/architecture.md` no crate is a library
   meant for other projects; keep existing typed errors and `anyhow` use until
   an owner call says otherwise.
