# Comments, docs and private rustdoc on the wrong item; whether CI documents private items

Raised 2026-12-22.

**Open:** docs/comments wording commit and private-rustdoc decision:

- `delegation/workspace_map.rs` (`WORKSPACE_MAP_MAX` doc above
  `short_file_list`); `delegation/background.rs` (`spawn_background` doc above
  `BACKGROUND_REPORT_MAX_BYTES`); `delegation/task_tool.rs` (space runs where a
  `\` continuation was lost); `delegation/mod.rs` (names removed tools and
  `task*`, now `agent*`).
- `hrdr-tui/src/ui/status.rs` (`header_lines` doc opens `splash_grid`'s);
  `ui/mod.rs` (`INC_HL` cites `BLOCK_CACHE` below, moved to `ui/assembly.rs`);
  `lib_tests/config.rs` (dangling section header); `lib_tests/messages.rs` (the
  `timestamps + durations` header no longer covers
  `format_duration_is_magnitude_relative`, now in `turn_loop.rs`).
- `usage.rs`/`usage_report.rs` ("any ACP turn is unpriced";
  `AcpTurnCost::settle` prices metered agents); `turn_msg.rs` (`RoundCursor`
  carries `EventSender`'s doc); `refresh.rs`
  (`project_docs_changed`/`project_docs` docs); `model.rs` (merged
  `set_model_ref` doc and "as at HEAD"); `history.rs`
  (`repair_dangling_tool_calls` doc fused above `UNPARSED_TOOL_CALL_NOTICE`);
  `hrdr-llm/src/client.rs` (`set_system_cache_split` carries `set_api_version`'s
  doc); `model_catalog.rs` (`on_chatgpt_oauth` carries
  `spawn_model_catalog_load`'s doc).
- `transcript.rs` (`App::transcript`) and `alerts.rs` (`App::system`): stale
  paragraphs describe gone functions (busy `with_agent`; masked input) —
  **delete, do not move**.
- `docs/architecture.md`: names `Agent::new_inner` (it is `Agent::new`) and its
  `CommandHost` list lacks `AcpTestHost`; broken links:
  `sandbox/backend_linux.rs` cites missing
  `STRICT_DEGRADES_UNDER_LANDLOCK_NOTICE`, `package_caches.rs` and `shell.rs`
  say `sandbox_denial` for `sandbox_denial_note`.
- `hrdr-app/src/background.rs` cites `docs/plan/04-background-panel.md`, which
  is not in the tree.
- Private rustdoc is broken: `cargo doc --document-private-items` with
  `-D warnings` fails on links in `hrdr-tui` (`app.rs`, `app/completion.rs`,
  `app/messaging.rs`, `trust_prompt.rs`, `tui.rs`, `ui/mod.rs`
  (`SPINNER_FRAME_MS`'s [`tui`]), unclosed `<text>` in `app/send.rs`) and
  `hrdr-agent` diagnostics; CI documents public items. Fix links, then decide.

**What it takes:** fix the wording; decide the private-rustdoc CI gate.
