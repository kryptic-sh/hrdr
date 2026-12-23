# AGENTS.md

Project instructions for agents working on hrdr itself. The global
`~/.config/agents/AGENTS.md` still applies; this file adds what a session
working **on** hrdr needs to know and the harness cannot infer.

## Project bookkeeping

- Open work and the decisions it waits on: `docs/backlog.md`.
- Intended work, in order: `docs/plan/00-index.md` and one file per phase.
- Every other doc, and how they are laid out: `docs/README.md`. Its "How these
  docs are organized" section states the rules below in brief; read it before
  moving or adding a doc.

A topic has one owning doc. Facts, measurements, decisions already made and
declined ideas live there, not in the backlog or a plan, and other docs link to
it.

This overrides the global file's Backlog and Coder and reviewer rules for hrdr:
declined ideas (a declined review finding among them), behaviour that surprised
us and coverage gaps go to the doc that owns the topic, not to the backlog. When
no doc owns the topic yet, the change creates `docs/<kebab-topic>.md` and adds
it to the index in `docs/README.md` in the same commit.

### The backlog is open work only

- **An entry holds only what is still open:** the work, what it would take, the
  evidence in a line or two (a symbol, a test name, a sha), and the decision it
  waits on, with the options. A decision waiting on the owner is open work; one
  already made is not.
- **No lab notebook.** Measurements, diagnosis narratives, history, decisions
  already made and declined ideas go to the doc that owns the topic, linked from
  the entry in one line.
- **Delete, never annotate.** A slice that ships or closes an item deletes its
  entry in the same commit. A partly done item is cut down to what is left. No
  "done", "fixed", "closed" or "landed" text stays behind: `git log` is the
  history.
- **Re-verify before carrying an entry forward.** Whoever touches an entry
  checks its claims against the tree and deletes what no longer holds.
- **Prune as you go, without being asked.** When the backlog has grown past what
  one read can take in, the orchestrator runs a pruning pass: a reader proposes
  delete, move or trim for each entry, a writer applies it, and a reviewer
  checks that nothing open was lost.

### Plans are deleted when they ship

When a phase ships, its leftovers go to the backlog, what it established goes to
the doc that owns the topic, the phase file is deleted, and its line in
`docs/plan/00-index.md` is marked done without a link. A topic doc never cites a
plan's slice ids ("plan 21 Slice 6a"): the plan file is deleted when it ships,
and the citation dies with it.

### Moves land apart from wording edits

A move changes no wording and lands in its own commit, with the links and
indexes that point at it updated in that same commit.

## File size

A Rust file holds one responsibility. Size is the signal to look for a second
one; the seam, not the line count, decides the split (owner, 2026-12-21).

- **Count production and test lines apart.** Inline `#[cfg(test)]` modules often
  double a file; judge the production code on its own.
- **Production code:** comfortable under about 500 lines; fine up to about 1,000
  when it is one responsibility; past about 1,500, or as soon as you can name a
  second responsibility in it, split it. A file past about 2,000 lines almost
  always holds several modules.
- **Tests:** a test module past about 3,000 lines is split by feature area into
  a directory of modules (`e2e/goal.rs`, `e2e/queue.rs`, …) with the shared
  harness in its own module. Inline tests that outgrow their file move to a
  sibling `tests.rs` (`#[cfg(test)] mod tests;`).
- **Functions matter as much as files:** a long function is split at its steps,
  whatever the file's size.
- **New code lands in the module it belongs to.** A change that would push a
  file past these limits, or add a new responsibility to it, puts the new code
  in its own module instead; the reviewer sends it back like any other nit.
- **Splitting existing code is a move**, so it follows "Moves land apart from
  wording edits" above: split along seams the code already has, keep the public
  surface (re-export from the old path), and change no behaviour in the same
  commit.

## Naming

Name new things the way the code and config around them already are; these are
the conventions in use.

- **Rust:** rustc's casing lints (`non_snake_case`, `non_camel_case_types`,
  `non_upper_case_globals`): `snake_case` functions and modules, `CamelCase`
  types, `SCREAMING_SNAKE_CASE` constants; clippy adds e.g.
  `upper_case_acronyms`.
- **Config keys:** flat `snake_case` in `config.toml`, grouped by family
  (`retention_*`, `statusline_*`, `max_*`). A table is for a structured or
  repeatable value: `[lsp]` (with `[[lsp.servers]]`), `[[hooks]]`,
  `[[guardrails]]`, `[[mcp]]`, `[[subagent]]`, `[providers.<name>]`,
  `[tool_output]`, and `[hudr]`, which is hudr's own schema passed through.
- **Units and shape:** a duration or size names its unit
  (`statusline_interval_secs`, `lsp.wait_secs`, `max_attachment_bytes`);
  `request_timeout` and `retention_sweep_interval` are the older bare-seconds
  keys, and `max_cost` is USD without saying so. A threshold reads `*_after`,
  and the `retention_*_after` family is bare seconds by design — the suffix
  carries the unit, so `retention_session_compress_after` is not a `_secs` key.
  A ceiling is `max_*` (`max_readonly_subagents`), and a family prefix wins over
  position (`retention_keep_recent` is a count without `max_`). A boolean states
  the positive (`auto_resume`, `allow_unpriced`, `stream_usage`) — the negation
  lives in the CLI (`--no-bell`, `--no-auto-resume`).
- **Environment variables:** every name hrdr reads itself starts `HRDR_`, with
  one exception it owns the meaning of: `SEARXNG_URL`. A config-backed one is
  its key in upper snake (`HRDR_GOAL_NUDGE_TIMEOUT_SECS`,
  `HRDR_STATUSLINE_INTERVAL_SECS`); a knob with no key keeps the prefix
  (`HRDR_MODELS_PATH`, `HRDR_LOG_REQUESTS`). A name another tool owns keeps its
  own, whether hrdr reads it or scrubs it from a child's environment: the
  platform's (`HOME`, `USERPROFILE`, `PATH`, `LOGNAME`, `USER`, `XDG_*`, `TERM`,
  `NO_COLOR`, `COLORTERM`, `WT_SESSION`, `SystemRoot`), the editor's (`VISUAL`,
  `EDITOR`), the locale's (`LC_ALL`, `LC_CTYPE`, `LANG`), CI's (`CI`), Cargo's
  (`CARGO_*`, and the `OUT_DIR` / `TARGET` a build script is given —
  `apps/hrdr/build.rs`), `RUST_LOG` (`apps/hrdr/src/logging.rs`), the `GIT_*`
  injection variables `sanitize_git_environment` removes
  (`crates/hrdr-tools/src/proc.rs`: `GIT_DIR`, `GIT_WORK_TREE`,
  `GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_*`, `GIT_CONFIG_VALUE_*` and the rest),
  and the provider keys `OPENAI_API_KEY`, `OPENCODE_API_KEY`,
  `OPENROUTER_API_KEY`, `ANTHROPIC_API_KEY`, `DEEPSEEK_API_KEY`,
  `COMMAND_CODE_API_KEY`.
- **CLI flags:** the config key in kebab-case (`--statusline-interval-secs`,
  `--retention-session-compress-after`, `--max-readonly-subagents`), with a
  `value_name` where the value's shape is not obvious
  (`--model <PROVIDER://MODEL|MODEL>`). A repeatable flag is singular even where
  its config key is plural (`--sandbox-writable-root` extends
  `sandbox_writable_roots`); a switch that turns something off is
  `--no-<thing>`.
- **Constants:** a config key's default is `DEFAULT_<KEY>`
  (`DEFAULT_GOAL_NUDGE_TIMEOUT_SECS`,
  `DEFAULT_RETENTION_SUBAGENT_COMPRESS_AFTER`); a new size is `*_MAX_BYTES` /
  `*_MAX_CHARS` (`COMMAND_OUTPUT_MAX_BYTES`, `LISTING_DESCRIPTION_MAX_CHARS`) —
  `DEFAULT_MAX_OUTPUT` (bytes) and `DEFAULT_READ_LIMIT` (lines) predate the rule
  and keep their names; a wait `*_RETRY_DELAY` (`LOCK_RETRY_DELAY`), a bounded
  buffer `*_CAPACITY` (`RING_CAPACITY`; `MESSAGE_CAP` is now
  `MESSAGE_MAX_BYTES`). A bare `CAP`/`LIMIT`/`RETRY` for something with a unit
  is wrong.
- **Status-line JSON:** flat `snake_case` with the unit in the name where it is
  not obvious (`cost_usd`, `tokens_out`, `cache_read_tokens`; `ttft` is seconds,
  `ctx_used` and `context_window` are tokens), and hudr's compatibility shapes
  nested beside the flat ones (`cost`, `vim`, `subagents`, `quota`).
- **Tests:** the property in a sentence, so a failure reads as the broken claim
  (`a_finished_run_is_kept_for_its_retention_window`), never `test_...` — the
  vendored crossterm VT parser in `vt_input/parse.rs` keeps its upstream names.
- **Backlog and plans:** a new backlog entry names symbols, not line numbers; a
  plan is `docs/plan/NN-kebab-name.md`, listed in `docs/plan/00-index.md`; a
  topic doc is `docs/<kebab-topic>.md`, listed in `docs/README.md`.
- **Renaming** any name above is a breaking change with no alias kept: hrdr is
  pre-1.0 and carries no back-compat, so an old name is refused as the unknown
  key or flag it now is. Two legacy spellings are exceptions and stay:
  `[lsp] enabled` is still accepted (`legacy_lsp_mode` in
  `crates/hrdr-agent/src/config/tables.rs`), and the old fractional
  `auto_compact` spelling still works in config and CLI (`de_bool_or_num`,
  `parse_toggle_or_num`).

When a name does not fit these, the reviewer sends it back like any other nit.
