# AGENTS.md

Project instructions for agents working on hrdr itself. The global
`~/.config/agents/AGENTS.md` still applies; this file adds what a session
working **on** hrdr needs to know and the harness cannot infer.

## Project bookkeeping

- Unsolved work and decisions: `docs/backlog.md` (delete an entry when it
  ships).
- Intended work, in order: `docs/plan/00-index.md` and one file per phase.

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
  plan is `docs/plan/NN-kebab-name.md`, listed in `docs/plan/00-index.md`.
- **Renaming** any name above is a breaking change with no alias kept: hrdr is
  pre-1.0 and carries no back-compat, so an old name is refused as the unknown
  key or flag it now is. Two legacy spellings are exceptions and stay:
  `[lsp] enabled` is still accepted (`legacy_lsp_mode` in
  `crates/hrdr-agent/src/config.rs`), and the old fractional `auto_compact`
  spelling still works in config and CLI (`de_bool_or_num`,
  `parse_toggle_or_num`).

When a name does not fit these, the reviewer sends it back like any other nit.
