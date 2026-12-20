# Audit records

What dated correctness, security, tidy and performance reviews traced and
cleared, and what each pass covered, so nobody re-derives them.

## Traced and cleared, 2026-08-04 to 2026-08-06

Suspected by a dated pass, traced, and found sound. Recorded so nobody
re-derives them.

- **Correctness 2026-08-04.** SSE decoder overlong-line/UTF-8/EOF handling;
  jsonl torn-line rollback and offsets; token/cost arithmetic clamps;
  cache-breakpoint offsets (char-boundary guarded); retry budgets; the OAuth
  single-flight coordinator; registry turn generations vs cancelled runs; TUI
  completion `items.len() - 1` underflow (guarded by non-empty lists); save
  pipeline lost-wakeup (`Notify` permit semantics); `truncate`/`middle_bounds`/
  `collect_lines` boundary math; `truncate_inline`; history dedup/cursor math;
  guardrail regex escapes (`--force-with-lease`, `git checkout .`); shell-arg
  recursion bounds; sandbox canonicalization/write-escape/linked-worktree
  grants/ Landlock/Seatbelt; memory slug/traversal and index skips;
  completion-offset char boundaries; login/OAuth state checks;
  `mega_turn_tail_start` reachability (it is reachable — the sub-agent opener is
  a real user turn).
- **Correctness 2026-08-05 (half A).** fork jsonl copy (`std::fs::copy`
  preserves 0600; `Session::save` never truncates the sibling jsonl; `load_path`
  folds it); retry taxonomy (typed errors short-circuit on kind, so the phrase
  scan can't override a correctly-classified `Transient`;
  `is_context_overflow`'s `UsageLimit => false` arm is reached before any body
  scan); `compact()` indexing (`before <= 2` early-return and `tail_start >= 2`
  keep `messages[1..]`/`messages[tail_start..]` in bounds); `thinking_budget`
  ceiling math (clamped into `[1024, max_tokens-1024]`); `model_version` segment
  rejection (snapshot dates read 4.0, not 4.20250514); `parse_imf_fixdate`
  same-era past dates (`saturating_sub` → `None`); wire-log test hooks
  (visibility-only, no process-global state); prompt assembly /
  `prefix_len_before` (char-boundary split guarded); config persistence
  (read-modify-write under `StoreLock`, unique sibling temp + rename);
  `discover_commands`/`read_dir_profiles` caps (off-by-one checked); `pane.rs`
  sync cursor (no replays; main pane never pruned).
- **Correctness 2026-08-05 (half B).** history draft-stash vs vim's trailing
  newline (symmetric per engine); Enter-path reservation dropped before the
  first write (`reserve_session_id` early-return); save-coalescer lost wakeup
  (`Notify` permit semantics); `/temp` edges (`is_finite` + `0.0..=2.0` covers
  2, 0, nan, inf, 1e40; `default`/`reset` clears); `/export` hardening (second
  token and existing path refused before write); `replace` capture-expansion OOM
  (`refs × match_len` over-estimates and refuses before `expand`); `grep`
  multiline line math; `read` coverage/CRLF/budget; `tree` depth consistency;
  SSRF guards (connect-time resolver closes the rebinding TOCTOU; IPv4-mapped
  v6, 100.64/10, link-local, unique-local covered); LSP framing
  (`take(remaining+1)`, Content-Length cap, colliding-id skip); mouse drag band
  clamps; arrow history walk (deliberate behavior change, symmetric);
  `/copy msg` huge-range scan (breaks at first `None`); `todo` evidence gate and
  id minting; `edit` CRLF recovery; proc.rs pid guard (`pid > 1`); MCP pending
  bookkeeping (`PendingGuard` removes id on failure/timeout).
- **Security audit 2026-08-05 (half A).** `5bc2e5d` memory-drift backup
  (`std::fs::copy` preserves the source's bits; `.bak` lands in the same memory
  root and can never be ingested — `load_memories` loads only `*.md`; the stem
  is `safe_stem`-sanitized, no traversal); `f901485` fork jsonl copy (copy
  preserves 0600; `outcome.id` is a slugified `unique_session_id`, so the copy
  target can't leave the session dir); `7eca4b7` repo-plan hunting (a `base.md`
  fragment instructing the model; no code reads any file — follow-up reads go
  through the sandboxed tools); `2a78ec2` `#[doc(hidden)] pub` test hooks
  (visibility-only; `serve_response` binds 127.0.0.1 ephemeral;
  `set_backend_for_test` mutates one instance); `12fb89c` taxonomy beyond the
  quota needle (typed errors short-circuit on kind; mid-stream downgrades fire
  only after a `Transient` classification; saturation on every usage counter);
  config.rs remainder (`deny_unknown_fields`, per-field bounds, absolute-only
  writable roots, alias-collision refusal, StoreLock read-modify-write);
  agents_dir/commands (bounded discovery, fail-closed frontmatter,
  extension+stem path use only); trust.rs (0600 store, exact canonical match, no
  ancestor trust, idempotent check-then-append); anthropic/codex stream parsing
  (SSE capped 32 MiB, unknown indices ignored not defaulted, unknown stop_reason
  passes through with a warning, `Retry-After` clamped); chatgpt_models (10 MiB
  body cap, redirect policy none, `AuthFailed` never serves stale, cache stores
  only sanitized rows); prompt.rs (AGENTS.md gated on metadata size before read,
  no ancestor walk, jail passes `ProjectInstructions::Skip`, bounded memory
  index); sweep_sessions (auto-named only, open-lock held for the whole action,
  sibling jsonl + subagents/ removed with the `.json`, unparseable files left
  for `/doctor`); cwd_slug/sanitize_name (alphanumeric + hash suffix, no path
  escape).
- **Security audit 2026-08-05 (half B).** `/export` path traversal (the argument
  comes from the TUI input box a human types — no model or headless path reaches
  dispatch; existing file refused, so no overwrite through a symlink to an
  existing target); `/temp` hardening (`is_finite` + `0.0..=2.0`,
  `default`/`reset` clears); mouse select-to-copy (anchor/head clamped, band
  read from the painted buffer only); arrow-history walk and Enter-path lag
  (`Reservation`'s `Drop` releases the id lock on every path); hjkl 0.41
  (mechanical `Buffer`→`View` migration, disabled default render fields); SSRF
  (`SsrfGuardResolver` closes the DNS-rebinding TOCTOU; alternate IP encodings
  normalized by `getaddrinfo` before `is_blocked_ip`; redirect targets covered;
  bodies capped); MCP (10 MiB body caps, per-message SSE cap with
  `buffered_bytes()` reset, colliding server-initiated ids rejected, stdio
  writes bounded by the 64-slot channel, `PendingGuard` removes ids on
  failure/timeout); LSP (16 MiB frame / 16 KiB header / 64 headers caps, errors
  degrade to "no diagnostics" never a failed edit, `uri_to_path` percent-decodes
  lossy-never-panics); shell tool (`bash -c` arg is one argv element by design,
  output bounded per-line and in-memory, secret filter + diff redactor on every
  line, `!command` unsandboxed but still filtered); read/edit/replace OOM and
  swap-TOCTOU guards; main.rs (trust gate runs before `Agent::new`, jail forces
  `read_only` — the second flag is what makes the jail hold).
- **Correctness 2026-08-06 (hrdr-agent + hrdr-llm).** the budget-reset loop
  (`turn_loop.rs`'s `Agent::run` round loop — `while step < max_steps` guards,
  so `max_steps - step` cannot underflow; the steer-reset round-counting matches
  the in-tree test); `drain_steering`'s `bool` (the no-hook/recall delivery path
  cannot return `Err`); compaction `context_after` (computed after
  `self.messages` is replaced, over the same `[system, summary, tail]` +
  `tools.defs()` the next turn sends; `saturating_add`; `0` only on the no-op
  path the TUI ignores); the `config.rs` UI-key removal (the two key lists are
  pinned together by `the_agent_accepts_every_ui_key`); the `Tool.expanded`
  removal (always `#[serde(skip)]`, never serialized, no construction sites
  left); the `edit | replace → ToolBody::Diff` splice (both tools return a
  `unified_diff`; the renderer only colors lines); the command
  registry/`build.rs` generation (`files.sort()` deterministic, per-file
  `rerun-if-changed`, CRLF/BOM/invalid-YAML handled, tested); the unchanged
  hrdr-llm decode paths (sse/retry/capped_read/fs skimmed — no new issues).
- **Correctness 2026-08-06 (hrdr-tui and the rest).** the
  frozen-spinner-in-summary suspicion (animated bodies bypass `BLOCK_CACHE` via
  `lazy_height`, rebuilt per visible frame); summary-vs-head-call cache-key
  collision (separate thread-local caches, and the 5th `BodyKey` element
  separates preview from full); `tool_group_head` walking past the head (reverse
  `take_while(group_absorbs)` + `.last()` lands on the first tool); a groupable
  tool after a group rendering standalone (impossible — `tool_group_end` absorbs
  it); `content_rect` band math vs painted content; `split_add_remove`
  byte-indexing (all indices from `find('+')` + ASCII runs, all char
  boundaries); `browsing()` underflow (`pos ∈ 0..total` always);
  `classify_diff_line` vs `---` headers; the uncapped edit/write/replace result
  diffs (deliberate, tests updated); compaction-gauge no-op; `MAX_DIAG_LINES`
  8→10 arithmetic; row-hit misplacement on wrapped rows (every hit in a call
  block carries the same `ToggleToolCall(idx)` — a wrap-misaligned rect makes a
  row dead, never toggles the wrong call).
- **Security audit 2026-08-06 (hrdr-agent + hrdr-llm).** OAuth CSRF/state
  (constant-time compare; the `!=` probe only decides whether to keep
  listening); PKCE (RFC 7636 vector-pinned); credentials on disk (0600/0700,
  `create_new` + atomic rename, locked RMW); token leakage in errors/logs
  (sanitized bodies, no auth headers in the wire log, 8 KiB error cap);
  cross-provider key leak (`resolve_api_key`'s parent fallback gated on
  identical `base_url`); path traversal (session ids sanitized, cache names
  slugged, sub-agent `cwd` canonicalized + containment- checked); unbounded
  retries (`RetryBudget` caps at 10 attempts/≈6¼ min, `Retry-After` clamped);
  SSE/JSON overflow (32 MiB per-event caps, truncated- event rejection,
  char-boundary-guarded slices); auth-header confusion (provider-configured auth
  headers stripped from `extra_headers`); JWT account id without signature check
  (feeds only a routing header); prompt-injection framing (AGENTS.md labeled +
  TOFU-gated per directory, commands source-labeled).
- **Security audit 2026-08-06 (hrdr-tools and the rest).** sandbox escape via
  `canonicalize_nearest` (lexical `..` normalization, 40-hop symlink budget,
  regression-tested); symlink race in temp writes (`create_new` + rename; the
  in-place fallback is deliberate); SSRF in `fetch` (connect-time resolver
  filters internal/loopback/ link-local/CGNAT, no TOCTOU; `::` unblocked but
  fails at the OS level); MCP transport (bounded reads, id-space separation,
  host-match SSRF guard, group- killed children); shell injection in hooks
  (`Shell::quote` substitution, metacharacter tests); command injection in
  `shell` (the command string IS the intended payload; guardrails documented as
  a non-boundary); path traversal in the file tools
  (canonicalize-before-root-check); memory-tool path escape (`safe_stem` +
  component `Normal` check); secret-file exfiltration (structural deny-list
  post-canonicalization in read/write/edit/grep/attach/shell-line filter);
  terminal escape injection (ratatui cell buffers, ANSI-stripped for the model);
  `@file` expansion (secret deny + handle-identity TOCTOU check + 100 KiB cap);
  trust-gate bypass (headless auto-jail; ask is interactive-only); Windows
  re-exec token (hrdr-emitted only, fatal if not lowered);
  config/session/history files (0600 atomic writes, 10 MiB history cap, lenient
  TOML parse); uncontrolled allocation (all reads byte-capped, `replace_all`
  projected before allocating).

## Correctness review 2026-08-14

**Cleared (suspected, traced, safe — do not re-investigate):** Anthropic
cache-token accounting (`message_start_usage`:
`input_tokens + cache_read + cache_write` is the correct total per the
provider's wire semantics, and the `call_cost` partition + `Accumulator::push`
merge preserve all three fields — the "breakdown, not addition" comment is
confusing but defensible); SSE overflow handling (`sse.rs` line-buffer cap,
`data:` fold cap with char-boundary truncation, discard-after-overflow contract
— all test-pinned); the mid-stream rate-limit 429-only classification asymmetry
(deliberately pinned by the test table in `client.rs`); `edit` over a stale read
(refuses when the anchor only fuzzy-matches — the conservative direction); the
viewport paint-one-screenful math (`first`/`last` via `partition_point` over
`cum`, rows pre-wrapped to `inner_width` — test-pinned); read/write
`covered_through`/`clipped` sig model; `Retry-After` delta-seconds + IMF-fixdate
parsing (clamped, pinned against the RFC's worked example);
`mentions_identifier` (a token cannot match inside
`max_output_tokens`/`max_completion_tokens` — not substrings); `Accumulator`
tool-call index (≥1024 skipped before resize; id-less calls get nonce-qualified
synthetic ids so replays don't collide); `read_capped_text` exact-cap vs
oversized distinction (one extra chunk read decides); proc tree-kill disarm +
unix group-kill `pid > 1` guard; `compaction_tail_start`'s empty/leaderless
return (`compact` guards `before <= 2` upstream, so the >len index is never
reached); `command_arg_offset`'s `+1` (the sigil byte, traced with
`"/verbose   off"`); `extract_agent_mention` byte-offset splicing (token walk
lands on the real mention; `foo@explore` correctly not matched); u32 overflow in
the token estimators (needs >4G estimated tokens ≈ 17 GB of text — a hardening
note at most); `coordinated_oauth_access` single-flight race (waiter registers
under the state lock before `refreshing` is set, so `notify_waiters()` cannot
fire between decision and await; `RefresherGuard` clears on every exit including
cancellation); cross-process session/store lock correctness on Linux/macOS (PID
TIMESTAMP format, mtime fallback, dead-owner probe, re-exec child-process
tests); `compute_wrapped_layout` (wide-glyph, zero-width, whitespace-crossing,
hard-break paths agree with tests); `run()`'s budget-exhausted wrap-up and
mid-stream retry (no text duplication; overflow recovery compacts canonical
history); `last_prompt_tokens` surviving `/clear` (one no-op
`maybe_self_compact`, no wasted model call); `is_quit_command("q")` (deliberate
cross-CLI design, tested); `budget.rs` / `usage.rs` / `turn.rs` arithmetic (no
underflow/overflow path); `session.rs` v1-v2 deserialization, `sanitize_name`,
`session_id_from_path`, `persisted_messages` wire-vs-file serialization
(`#[serde(default)]` covers every re-added field); history-writer coalescing and
the config watcher's ping-under-lock ordering; `parse_imf_fixdate` tolerating
`Feb 31`/`hour 99` (computes a wrong-but-clamped delay — harmless).

**Coverage:** reviewed in full — hrdr-agent (all modules; prompt _text_ skimmed,
`chatgpt_models.rs` skimmed — catalog mapping), hrdr-app, hrdr-editor, hrdr-llm
(`client.rs`, `types.rs`, `retry.rs`, `sse.rs`, `capped_read.rs`, `fs.rs`,
`lib.rs`, `anthropic.rs` 1-1096, `codex.rs` 1-788, `media.rs`, `pdf.rs` 1-1300,
`catalog.rs` 1-590), hrdr-tools (`lib.rs` 1-2800, `tools/shell.rs`, `read.rs`,
`write.rs`, `edit.rs`, `mutation.rs`, `grep.rs` 1-460, `mod.rs` 1-800,
`sandbox.rs` 1-1600, `memory.rs` 1-730, `lsp.rs` 1-1150, `proc.rs`), hrdr-tui
(`ui.rs` draw/viewport/block-render core, `app.rs` EventSender +
prune/clear/apply), hrdr-test-support, `apps/hrdr/src/main.rs`. Skimmed, not
line-by-line: `tools/replace.rs`, `todo.rs`, `tree.rs`, `ls.rs`, `find.rs`,
`verify.rs`, `watch.rs`, `secret_diff.rs`, `gate.rs`, `guardrails.rs`,
`hooks.rs`, `web.rs`, `verification.rs`, `ansi.rs`, `test_nudge.rs`, `mcp/*`,
the remaining TUI (selectors, popups, theme, tui.rs, trust_prompt.rs), the bulk
of test modules, and all integration-test dirs. `hrdr-app/src/login.rs`, skimmed
here, was reviewed in full 2026-10-20 (see the dispatch.rs review).
Security-specific classes were out of scope for this pass (the audit covers
them).

## Security audit 2026-08-14

**Cleared (suspected, traced, safe — do not re-investigate):** TUI terminal
injection via tool results/model text (ratatui drops control-char graphemes on
every render path — the only unfiltered sinks are the headless ones in finding
4); SSRF in `fetch`/`search` (connect-time `SsrfGuardResolver` filters resolved
addresses with no check→use gap, redirects disabled, bodies capped); SSE /
Accumulator memory caps on the OpenAI path (32 MiB per-event, 64 MiB total,
tool-call index capped at 1024 — finding 1 is the native-backend gap around it);
`pdf.rs` (checked offsets, 16 MiB inflate cap, xref/length verification, no deep
recursion — returns `None` on anything hostile); media image headers (bounded
walks, zero-dimension rejected); sandbox escapes (`resolve_read` /
`resolve_write` canonicalize through `canonicalize_nearest` before
`starts_with`; Landlock inode-anchored and fail-closed; macOS pinned by absolute
path; Windows refuses to run unconfined on failure; jail holds only the 5
read-only tools); shell command construction (`bash -c <model text>` is the
documented purpose; guardrails word-split with quote awareness and nested
`sh -c` re-scan; output line-capped and ANSI-cleaned); `secret_file_reason`
deny-list + shell-output redaction (structural path matching, open-then-
`guard_not_swapped` on reads); API-key handling (key only in headers, stripped
from provider config, 0600 wire log with `O_NOFOLLOW`, keys masked in the login
modal); memory-tool path traversal (`safe_stem` rejects separators / lengths /
device names); LSP/MCP framing (body/header/line caps, wall-clock read bounds,
SSE `endpoint` host-matched against the base, id-space collision fixed);
panics/unwraps on untrusted input (none in library code — the non-test `expect`s
are TLS init, infallible YAML serialization, compile-time regexes, a
provably-set `settle_until`); command injection (no shell string building;
`kill -0` and `touch` are arg-vector); YAML frontmatter caps + fail-closed
parsing (a `read_only`/`tools` restriction is never silently dropped); session
load TOCTOU (one-handle read), atomic writes, `O_EXCL` locks with dead-PID
reaping; OAuth CSPRNG PKCE + state with constant-time comparison, listener bound
to 127.0.0.1 only, HTML-escaped error pages, no secret echoed in errors;
`auth.json` 0600/dir 0700 with atomic locked read-modify-write; kind +
canonical-endpoint double-gated credential resolution; jail mode skips project
AGENTS.md/commands and is re-asserted on `set_cwd`; attachment-store digest +
length verification and 64-hex-only sweep; `Retry-After` parsing (strict,
clamped, cannot stall or panic).

**Coverage:** walked in full — hrdr-agent (`agents_dir`, commands, skills,
trust, attachment*store, session load/save/locks/sweep/compression, auth_store,
auth, oauth both flows + refresh coordinator, store_lock, transcript_log,
registry, config, resolve, provider_catalog, prompt, turn_loop, delegation,
hooks, history), hrdr-app (config/sessions/login/util), hrdr-editor, hrdr-llm
(client, anthropic, codex, sse, capped_read, retry, types, media, pdf, fs,
catalog), hrdr-tools (lib, sandbox, shell, web, memory, lsp, hooks, proc,
guardrails, gate, mcp/*, the tool implementations), hrdr-tui (render paths,
`trust_prompt`), `apps/hrdr/src/main.rs`. Skimmed, not line-by-line:
`chatgpt_models.rs` account-catalog fetch, compaction summarization internals,
budget.rs, MCP client wiring, the TUI's `app.rs` input-handler detail and
selectors, `apps/hrdr/tests/*`beyond the headless suite.
GAP:`hrdr-agent/src/prompt.rs` prompt \_text\* — read, not audited line-by-line.
(`hrdr-app/src/login.rs`, also listed here, was reviewed in full 2026-10-20.)
`apps/hrdr/src/main.rs` beyond the trust gate was not audited by chunk 1
(covered by chunk 2).

## Performance review 2026-08-14

**Coverage:** traced end-to-end — hrdr-llm (sse, capped_read, client stream,
retry, catalog, media, pdf), hrdr-tools (read, replace, shell, watch, find,
tree, ls, sandbox, lsp, gate, guardrails, hooks, web, mcp, ansi, proc),
hrdr-agent (session save/load, compaction, transcript fold, turn_loop, budget,
delegation snapshot, oauth refresh), hrdr-app (completion, session listing,
status), hrdr-editor, hrdr-tui frame/input path, apps/hrdr (startup only). Not
settled without profiling: the full per-frame transcript render cost in
`hrdr-tui` (the frame loop is out of both chunks' scope; the walk itself is the
already-tracked backlog item, and finding 2 is its frequency amplifier),
hrdr-llm request serialization per round, selector filter functions
(per-keystroke over small lists — tens/hundreds), `status_sections` per-frame
formatting. Dropped as noise: per-chunk `Reasoning`/`Text` event clones
(inherent to event ownership, coalesced downstream); `refresh_oauth_if_needed`'s
per-round `auth.json` read (small file, ChatGPT-identity only); `find_hits`
re-lowering per `/next`/`/prev` (command-frequency, not per-keystroke). GAP:
`hrdr-tui/src/app/e2e.rs` is test-only, skipped.

## Correctness review 2026-08-28

**Cleared (suspected, traced, safe — do not re-investigate):** attachment digest
memoization (`00989fd` — `Attachment.bytes` is a private `Arc<[u8]>` with no
mutation path, so the construction-time `sha256` cannot drift; `read_blob`
re-hashes loaded bytes for verification, so the memo cannot weaken the
corruption check); `AttachmentRef::of`/`write_blobs` zip pairing (both derive
from the same `self.state.messages` snapshot with no interleaved mutation);
trust.rs newline guard + test change (`key` preserves a literal `\n` through
canonicalize and fallback arms, so the refusal fires whether or not the
directory exists); PlainEngine cursor math; history-writer coalescing
(capacity-1 `try_send` under the pending lock cannot lose the newest snapshot —
the wakeup sees the stored snapshot); completion `items.len() - 1` underflow
(`compute_completions` only returns `Some` when `items` is non-empty);
`spinner_live()` coverage (every animated source is covered; only the wall-clock
header logo is intentionally frozen); `Agent::agent_names` static profile list
(built once, cannot drift mid-session — the only dynamic part is the
lock-held-empty case, which is finding 2).

- The completion cache key omits `suppress_completions` — cleared 2026-10-16,
  not a defect: `active_completions` returns `None` before the cache while
  suppressed, and suppression is not an input to `compute_completions`, so the
  cached value for a given content and `completion_generation` is the same
  either way. Only a completion input changing without a generation bump could
  serve a stale entry, and that holds for every input, not this flag.

**Coverage:** reviewed in depth — the three post-sweep commits and every file
they touch (`session.rs` lock/reserve/save paths, `store_lock.rs`,
`attachment_store.rs`, `media.rs`, `trust.rs`), `hrdr-tui` `completion.rs` /
`commands.rs` `cwd_changed` / `session.rs` save flow / `util.rs`,
`hrdr-app/src/commands/helpers.rs`, `hrdr-test-support`,
`apps/hrdr/src/main.rs`. GAP: not re-reviewed line-by-line — the bulk of
`hrdr-agent` (`lib.rs`, `prompt.rs`, `compaction.rs`, `delegation.rs`,
`turn_loop.rs`, `config.rs`, `commands/dispatch.rs`, `login.rs`), `hrdr-llm`
(`client.rs`/`anthropic.rs`/
`codex.rs`/`sse.rs`/`types.rs`/`catalog.rs`/`pdf.rs`), `hrdr-tools` (`lib.rs`,
`sandbox.rs`, most `tools/*`, `mcp/*`), `hrdr-tui` (`ui.rs`, most of `app.rs`,
`e2e.rs`, selectors, theme), and all integration-test dirs. These were covered
by the 2026-08-14 passes; their cleared items were not re-derived.

## Security audit 2026-08-28

**Cleared (suspected, traced, safe — do not re-investigate):** SSRF in
`fetch`/`search` (connect-time `SsrfGuardResolver`, `is_blocked_ip` covers
loopback/private/link-local/CGNAT/unspecified plus IPv4-mapped v6, redirects
re-checked); `catalog` fetch has no SSRF guard but `HRDR_MODELS_URL` is
operator-set env, not attacker-influenceable; MCP `endpoint` event SSRF (host
matched against the operator-configured base before POST, fail-closed); shell
command injection (the command string is the tool's stated payload; guardrails +
sandbox first); hook injection via `{path}` (`Shell::quote` single-quotes, so an
embedded `'; rm …; '` stays one inert argument); terminal escape injection
(ratatui drops control-char graphemes on every render path; the only unfiltered
sinks were the headless ones, closed 2026-08-14); completion memoization
(correctness-only — the correctness finding #2); attachment digest memo
(`Attachment.bytes` private immutable `Arc<[u8]>`; `read_blob` re-hashes on
load); SSE/JSON overflow caps; `gate.rs` CI YAML recursion (bounded by
`serde_yaml_ng`'s 128-level limit plus byte/file caps); OAuth CSRF/state
(constant-time compare), PKCE (CSPRNG), HTML-escaped error pages, loopback-only
listener, bind-before-browser; token leakage (sanitized errors never echo the
body); credential store (0600 atomic, StoreLock RMW, refuses to clobber
malformed); trust store (canonicalize, exact-match, refuses `\n`/`\r` before
write); session id/path traversal (`sanitize_name` + `id != sanitize_name(&id)`
guard); `attachments_arg` (model `task` attachments) routed through
`resolve_read` + `check_attachments`; `resolve_subagent_cwd` containment; OAuth
single-flight coordinator (cancel-safe `RefresherGuard`).

**Coverage:** walked line-by-line — hrdr-agent `trust.rs`, `auth.rs`,
`auth_store.rs`, `oauth.rs`, `session.rs` lock/reserve/save/load/sweep core,
`attachment_store.rs`, `resolve.rs`, `paths.rs`, `hooks.rs`, `transcript_log.rs`
read side, `delegation.rs` attachments/`cwd`/`resolve_subagent_cwd`,
`skills.rs`/ `commands.rs`/`config.rs` (targeted); hrdr-app `login.rs`,
`dispatch.rs` `open_system_handler`, `host.rs`; hrdr-tools `web.rs`,
`tools/shell.rs`, `gate.rs`, `proc.rs`, `hooks.rs`, `mcp/transport.rs`,
`mcp/client.rs`, `lib.rs` resolve/identity/secret/truncate; hrdr-llm `sse.rs`,
`capped_read.rs`, `catalog.rs`, `fs.rs`, `media.rs`, `lib.rs`; hrdr-tui
`completion.rs` plus the ff2c949 diff; `hrdr-test-support`;
`apps/hrdr/src/main.rs` (trust gate + sandbox-exec wrapper). GAP: not re-audited
line-by-line — `hrdr-editor` (`plain.rs`/`host.rs`/`lib.rs`); the bulk of
`hrdr-agent` (`lib.rs`, `prompt.rs`, `compaction.rs`, `turn_loop.rs`,
`registry.rs`, `transcript.rs`, `transcript_log.rs` write side,
`chatgpt_models.rs`, `provider_catalog.rs`, `models.rs`, `budget.rs`); hrdr-app
`config.rs`, `sessions.rs`, `history.rs`, `util.rs`, `completion.rs`,
`subagents.rs`; hrdr-llm `client.rs`/`anthropic.rs`/
`codex.rs`/`types.rs`/`pdf.rs`; hrdr-tools `sandbox.rs`, `memory.rs`, `lsp.rs`,
`guardrails.rs`, and the remaining tool impls; hrdr-tui `ui.rs`, `app.rs` input
handlers, selectors, theme; `hrdr-tui/src/app/e2e.rs` (test-only). These were
covered by the 2026-08-14 audit; their cleared items were not re-derived.

## Tidy review 2026-08-28

**Coverage:** hrdr-editor read in full; hrdr-app `lib.rs`/`sessions.rs`/
`themes.rs`/`effort.rs`/`palette.rs`/`pane.rs`/`transcript.rs`/`subagents.rs`/
`helpers.rs`; hrdr-agent `auth.rs`/`paths.rs`/`hooks.rs`/`usage.rs`/
`turn_state.rs`/`store_lock.rs`/`attachment_store.rs`/`validate.rs`/`models.rs`;
hrdr-tui `completion.rs`/`selector.rs`/`util.rs`/`session.rs`; hrdr-tools
`verify.rs`; `hrdr-test-support`; `apps/hrdr/src/main.rs`; plus the diffs of the
recent commits. GAP: not line-by-line — the bulk of `hrdr-tools/src/tools/*` and
`mcp/*`, `hrdr-llm` `client.rs`/`anthropic.rs`/`codex.rs`/`sse.rs`/`pdf.rs`/
`fs.rs`, `hrdr-tui` `app.rs`/`ui.rs`/`theme.rs`/`trust_prompt.rs`,
`hrdr-tui/src/app/e2e.rs` (test-only), and the large `hrdr-agent` modules
(`lib.rs` body, `prompt.rs`, `session.rs` beyond the lock sections,
`delegation.rs`, `compaction.rs`, `config.rs`).

## Performance review 2026-08-28

**Coverage:** traced end-to-end — hrdr-tui `ui.rs` (transcript_chunks/flush/
cache, status bar, selectors), `app.rs` on_key, `completion.rs`, `selector.rs`;
hrdr-llm `sse.rs`, `client.rs` request/stream, `anthropic.rs`/`codex.rs` body +
decode, `media.rs`, `catalog.rs`; hrdr-tools `read.rs`/`replace.rs`/`edit.rs`/
`find.rs`/`tree.rs`/`lib.rs`; hrdr-agent `turn_loop`, `budget`, `prompt`,
`transcript`, `delegation`, `session`/`attachment_store`, `trust`, `commands`/
`skills`/`agents_dir`, `pane`; hrdr-app `completion`, `util`, `format`,
`highlight`, `history`, `sessions`, `status`, `transcript`, `helpers`;
hrdr-editor `lib`/`plain`/`host`. Not settled without profiling: the full
per-frame transcript render walk in `hrdr-tui` (already the tracked gap) and the
absolute weight of the base64 re-encode vs its memory tradeoff. GAP: not traced
line-by-line — `hrdr-tools/src/sandbox.rs`, `lsp.rs`, `shell.rs`, `watch.rs`,
`mcp/*`, `hooks.rs`, `guardrails.rs`, `verification.rs`, `proc.rs`, `web.rs`
(mostly per-tool-call frequency); `apps/hrdr/src/main.rs` (startup only);
`hrdr-test-support` (test-only).

## Correctness review 2026-08-30

**Cleared (top of the list):** sandbox escapes (`..` and dangling-symlink
canonicalization — the dangling case is a documented accepted write-TOCTOU, and
reads are open-first guard-second); Landlock failure mode fails the spawn rather
than running half-confined; `atomic_write` symlink/hardlink identity; `edit`
CRLF+fuzzy mapping; MCP id routing and SSE endpoint host-match; SSRF
(`SsrfGuardResolver` at connect time, redirect re-check per hop); OAuth CSRF
hand-rolled constant-time state compare; jail containment (`cap_to_jail_set`
applied last); blob path traversal (gated on `is_blob_name`); session/transcript
bombs (100 MiB caps before parse); prompt-injection via command bodies (bounded
by trust prompt + `model_invocable:false`); all OAuth/PKCE/token-leak
candidates; batching panic/cancel paths backfill `[interrupted]` stubs.

**Coverage:** hrdr-tools full (a few test-module tails skimmed); hrdr-agent
production code walked, with `chatgpt_models.rs`, `provider_catalog.rs`,
`agents_dir.rs`, `commands.rs`, `skills.rs`, `validate.rs`, `trust.rs`,
`auth_store.rs` + test tails fn-mapped only; hrdr-llm full, no gaps; tui/app/
editor full, with
`app/commands/{conversation,model,prompt_commands, compaction,helpers,types}.rs`,
`config.rs`, `login.rs`, `status.rs`, `effort.rs`, `subagents.rs`,
`sessions.rs`, `themes.rs`, `transcript.rs`, tui
`lib.rs`/`theme.rs`/`trust_prompt.rs`, and the e2e suite named as gaps; apps +
test-support full except the Windows-only wrapper (read, not run).

## Security audit 2026-08-30

**Cleared (top of list):** SSRF — connect-time `SsrfGuardResolver`, redirects
re-checked per hop, SearXNG operator-env-only (justified); command injection —
no `Command::new` on untrusted input anywhere, hooks' `{path}` POSIX-quoted;
path traversal in sandbox/memory/diff headers; unbounded allocation / fd
exhaustion — every seam capped (shell lines 8 KiB, fetch/web bodies byte-capped,
MCP 10 MiB/60 s, LSP 16 MiB, `replace` projected-output caps 64 MiB); integer
overflow — saturating arithmetic throughout (the Retry-After case is fixed
2026-08-30 — RFC-7231 bounds + `u64::try_from(days)` in `parse_imf_fixdate`);
TOCTOU on reads open-first guard-second; secret/token leakage —
`secret_file_reason` structural, wire-log records URL+body never headers,
auth-header names filtered from config headers; `ChatError` never interpolates
keys; TLS rustls, no cert bypass; OAuth CSRF/ state/PKCE; blob traversal;
session/transcript 100 MiB caps; untrusted-content envelope nonce forgery —
`wrap_untrusted` verifies the nonce absent from the body.

**Coverage:** hrdr-tools walked in full incl. `mcp/` and secret_diff; the
platform-gated backends (Windows LowIntegrity, macOS Seatbelt) were only read —
never compiled or run on this Linux host (CI round trips needed). hrdr-agent:
delegation, oauth, auth, trust, resolve, attachment_store, transcript_log,
paths, budget, prompt, commands/skills/agents_dir discovery, config env/key
resolution, session deserialization, turn_loop tool-execution; skimmed (not
line-read) models.rs, chatgpt_models.rs, registry.rs, pane.rs, usage.rs,
turn.rs, ~/11k lines of lib.rs. hrdr-llm walked in full (build_body block
assembly read contextually; no remote-fetch-then-attach path exists).
tui/app/editor walked at entry points; hrdr-agent/tools internals read only at
the traced interfaces.

## Tidy review 2026-08-30

**Coverage:** hrdr-tools + hrdr-tui read in full (test files scanned at
signature level); hrdr-llm full; hrdr-agent/app sampled (satellite reads +
targeted greps; the 14.7k-line `lib.rs` not exhaustively read); hrdr-editor +
hrdr-test-support + apps full incl. all test binaries.

## Performance review 2026-08-30

**Coverage:** hrdr-tools — all tools traced, sandbox process/bind-mount setup
dominated by the spawned command itself (not traced in depth); hrdr-agent —
traced end-to-end from `History` emission and the per-round loop; not settled
without profiling: real fsync/serialize wall-clock vs network round-trip (the
O(n²) _shape_ is certain), and whether hrdr-app's `PaneSet::sync` drains every
agent's events deque per tick (a pane nobody renders would retain every delta);
tui/app/editor — draw path, event loop, ticker, spinner-live, both engines,
highlight cache, todo panel traced; `hjkl_markdown`/syntect internals assumed
linear (not measured); absolute per-frame times need a profile. hrdr-llm —
findings below were appended after the section was written.

## Correctness review 2026-09-04

- **SSE drain extraction is behavior-preserving.** Diffed each backend's
  pre-refactor loop against `next_sse_events`: error texts byte-identical (the
  `\`-continued string folds to the same single space), overflow and EOF
  handling match, and `finish()`'s post-flush overflow recheck is present in all
  three callers' semantics.
- **gate/sandbox/whitespace dedup.** `is_whole` is literally
  `classify(...) == Scope::Whole`; `collapse_whitespace` is the same
  `split_whitespace().join(" ")` as all four old copies; the `join_paths`
  generic iterates `&&Path`/`&PathBuf` identically under `AsRef<Path>`.
- **`x-opencode-session`.** Host-gated (`is_opencode`, host == opencode.ai
  exactly, mirroring `is_openrouter`); never duplicates an operator-set header
  (`extra_headers_contains`); re-asserted on `/model` switch, re-minted on
  `clear()`, TUI pushes the durable id at the single funnel (`session.rs`
  `refresh_subagent_dir` — first reserve, resume, first save), and the first
  reserve runs at turn start while the agent lock is free, so the durable id
  normally lands before the first request.
- **Paste cap.** `take(MAX_PASTE_CHARS)` in `on_paste` and the toast's counted
  `pasted` agree; both composer and login field capped.
- **Accumulator usage merge.** `max` + don't-clobber-Some preserves Anthropic's
  two-phase usage; `cache_creation_input_tokens` survives `message_delta`
  (tested both orders).
- **`system_cache_split`.** Both consumers (`mark_system_cache` in `types.rs`,
  `split_system_for_cache` in `anthropic.rs`) guard `is_char_boundary` and fall
  back to the single-block shape; the offset is a byte sum of sections
  (`prefix_len_before` in `prompt.rs`), safe to compute.

- **cron scheduling arithmetic.** `next_fire` scans minute-by-minute from
  from+1, `wait` computed from the same `now`; unreachable-schedule refusal at
  create time; `id = max + 1` monotonic.
- **Watch lifecycle.** Entry pushed before the poller spawns, so `task_cancel`
  can always address a fresh watch; poller self-terminates on cancel/absence;
  `finish` never clears `cancelled`, so a cancelled-then-finished watch cannot
  deliver.
- **`expect("array")` in the models tool** (`ModelsTool::execute` in
  `hrdr-agent/src/lib.rs`) is structurally safe — `value` is built with
  `"warnings": <vec>`.
- **`read_line_capped`** indexing safe (`take >= 1` whenever the buffer is
  non-empty); shell overflow spool seeding + per-line append consistent
  (regression test present); display re-trim to the real budget present.
- **`ToolContext::resolve/write/read` gate + signature bookkeeping** — no new
  gaps found in the read-before-edit or stale-modifier paths.

**Coverage:** full codebase scope (working tree clean at review start). Read in
full: `hrdr-llm` sse.rs + the three backends' stream loops and map_event,
types.rs (Accumulator, usage merge, cache breakpoints), retry.rs classifiers;
`hrdr-tools` shell.rs (run_streamed_command, caps, spool), watch.rs, cron.rs,
goal.rs, gate.rs, sandbox.rs join paths, agents_dir.rs; `hrdr-agent`
turn_loop.rs (run loop, nudge/goal backstops, tool batch + cancellation guards),
turn_state.rs, session.rs serialization + persisted_messages, delegation.rs
(background spawn/reap, task_cancel), prompt.rs SystemPrompt, usage.rs;
`hrdr-tui` tui.rs run loop, app.rs paste cap + idle wake + with_agent,
app/session.rs reserve/adopt/autosave, app/commands.rs clear_all, app/e2e.rs
cited tests. NOT line-read this pass (covered by the 2026-08-30 sweep;
skimmed/fn-mapped only): hrdr-llm pdf.rs, media.rs, fs.rs, capped_read.rs,
catalog.rs internals and test tails; hrdr-agent compaction.rs, oauth/, trust.rs,
auth_store.rs internals, chatgpt_models.rs, provider_catalog.rs; hrdr-tools
lsp.rs, mcp/, memory.rs (tails), guardrails.rs, verification.rs internals;
hrdr-app dispatch/engine internals; hrdr-editor; apps/hrdr (Windows-only wrapper
read, not run); the bulk of the e2e/mock_server suites. Those areas rode the
previous sweep's verification and this pass's broader read; new findings there
remain possible. Platform-gated backends (Windows LowIntegrity, macOS Seatbelt)
were read only — never compiled or run on this Linux host.

## Security audit 2026-09-04

- **cron scheduler concurrency / deadlock.** `deliver` and `cancel` share one
  lock order — `crons` first, then `background_tasks` (nested) — so the
  existence check and the push are atomic with respect to a cancel and there is
  no lock-order inversion. `arm_cron` holds `cron_armed` alone.
- **Double-arm across create/resume (`/clear`-then-recreate).** `cron_armed` is
  inserted before the spawn; `arm_crons` is idempotent; a second arm is a no-op,
  so two schedulers cannot race to deliver one fire.
- **cron schedule arithmetic.** `parse_field` bounds-checks every range
  (`start`/`end` inside `lo..=hi`, `start <= end`, `step != 0`), `step_by`
  cannot overflow, the Feb-29 case is bounded by `NEXT_FIRE_HORIZON_DAYS`, and
  the unreachable-schedule refusal happens at create time. The one recorded
  mistiming (a late fire after a clock jump) has no security content.
- **`cron`/`goal` in jail.** `JAIL_TOOLS` is the fixed 5-tool set
  (`hrdr-tools/src/lib.rs`) — read/grep/find/ls/tree — so neither tool reaches a
  jailed agent.
- **`x-opencode-session` / OpenCode gateway.** The id is CSPRNG-minted
  (`new_prompt_cache_key` in `hrdr-agent/src/lib.rs`, 16 random bytes); the
  header is host-gated (`is_opencode` in `client.rs`, exact host or
  `.opencode.ai` suffix), never duplicates an operator-set header (the
  `extra_headers_contains` check in `Client::auth`), rides `auth()` on every
  request including the `/models` GETs, and is re-asserted/re-minted on the
  paths the review traced. The 08-30 cross-host redirect fix (`Policy::none`, in
  `client.rs`'s `Client::try_new` and `Client::set_timeout`, and the same client
  object is what both native backends send on) is present, so the new header —
  and the old `x-api-key`/Bearer — cannot ride a redirect.
- **SSE drain extraction.** Caps and overflow semantics preserved (32 MiB
  line/event, overflow → error never a truncated event, char-boundary-safe
  cuts), `[DONE]` handled before `finish()`, `finish()` re-checks overflow;
  behavior-preserving per the 09-04 review diff.
- **codex/anthropic map_event paths.** No indexing into untrusted arrays
  (`tool_slot.get`, `.copied()`, `Option`-chained); `assign_slot` and
  `capture_reasoning_item` are capped by `MAX_CAPTURED_ENTRIES` /
  `MAX_ACCUMULATED_BYTES`; unknown event types ignored; error objects classified
  by `code`/`type` first, message text only as a fallback.
- **Background-delivery gating.** `drain_background`, the TUI's idle wake and
  `task_cancel` all read `hrdr_tools::report_is_owed` — a result exists and
  neither a delivery nor a cancellation has taken it, deliberately independent
  of `done`, so a steered continuation's earlier answer stays owed while the new
  stretch runs. A cancelled task's result is discarded, and the delivered result
  rides the arrival-reminder framing ("a report to read", not an instruction).

- **Paste cap and gate/sandbox/whitespace dedup.** `take(MAX_PASTE_CHARS)` (also
  bounds memory from a poisoned clipboard); `join_paths`/`is_whole`/
  `collapse_whitespace` verified byte-equivalent to the originals.

**Coverage:** walked in full this pass — `hrdr-tools` cron.rs, goal.rs,
ToolContext + registration + `JAIL_TOOLS`, lib.rs secret/identity/resolve
surface around the tools; `hrdr-agent` `turn_loop.rs` (run loop, nudge/goal
backstops, connect_stream/connect_and_drain, retry + overflow recovery,
drain_background), turn_state.rs, session.rs (crons/goals serialize/load/adopt,
persisted_messages), agent_impl.rs session-id mint + adopt, delegation.rs cancel
window (re-read for re-confirmation), events.rs; `hrdr-llm` sse.rs, client.rs
(auth/redirect/session header/get_json/SSE loop), anthropic.rs (request build +
stream loop + error paths), codex.rs (map_event, slot/reasoning caps), retry.rs
classification, types.rs; split-commit diffs (78d329e/f2e2f7e) read as diffs.
NOT re-audited line-by-line (no new code since 08-30; covered by the previous
audits, whose cleared items were not re-derived): lsp.rs, `mcp/`, memory.rs,
guardrails.rs, verification.rs, web.rs, shell.rs internals, sandbox.rs policy
build, compaction.rs, `oauth/`, auth_store.rs, attachment_store.rs, trust.rs,
history/transcript write side, `hrdr-tui` ui.rs/app.rs render + input detail +
selectors, `hrdr-editor`, `hrdr-app` dispatch internals, `apps/hrdr/src/main.rs`
beyond the probe, and the bulk of the mock_server/e2e test suites.
Platform-gated backends (Windows LowIntegrity, macOS Seatbelt) were read only —
never compiled or run on this Linux host. GAP: those areas ride prior-sweep
verification; new findings there remain possible.

## Tidy review 2026-09-04

**Coverage:** hrdr-tools goal.rs, cron.rs, todo.rs, gate.rs, verification.rs,
lib.rs (`tool_args`, `collapse_whitespace`, `next_id` area), sandbox.rs
(join/whitespace region) in full; hrdr-tui app.rs (paste paths both entry
points, cwd view tail, session-id reserve), ui.rs (tool_lines, cached_body/
cached_block), commands.rs sampled; hrdr-agent events.rs in full, agent_impl.rs
(accessors, session-id, adopt_resolved), turn_loop.rs nudge region, lib.rs
re-exports + goal/cron test modules, mock_server.rs at signature level;
hrdr-editor lib.rs wrap region in full; hrdr-llm sse.rs in full + all three
chat_stream loops; hrdr-app + apps/hrdr tests (env tables in all three PTY
files, common/mod.rs) and main.rs (grep for chrome/run_hrdr_inner). Remainder
(sandbox policy internals, memory/lsp/mcp, ui.rs blocks beyond the cached
regions, the mock_server/e2e suites) carries prior-sweep coverage.

## Performance review 2026-09-04

**Coverage:** read in full this pass — cron.rs (scheduler + `next_fire` +
deliver), goal.rs, sse.rs + all three backend stream loops, types.rs
`Accumulator::push`, registry.rs (`record`/`since`/`compact`/`prune`) + pane.rs
`sync`, delegation.rs (snapshot save + task_cancel), session.rs save path,
transcript_log.rs write side, events.rs; re-verified every re-confirmed item
above at its cited line against the current tree. NOT re-traced (untouched since
08-30; ride prior coverage): hrdr-editor internals, hrdr-app beyond the
highlight cache, memory.rs/lsp/mcp, guardrails/verification, e2e/mock_server
suites, apps/hrdr. Still needs profiling, as at 08-30: absolute per-frame draw
times, per-token clone/lock cost vs network round-trip, catalog-scan µs,
snapshot/session fsync wall time.
