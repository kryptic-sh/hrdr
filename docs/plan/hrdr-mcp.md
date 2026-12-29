# `hrdr mcp` (MCP server)

Status: **in progress** (owner, 2026-12-26). `hrdr mcp` is a stdio MCP
translator over [agent-seam](agent-seam.md)'s `SessionService` /
`SessionHandle`. It owns no agent, queue, event log or save writer; it carries
messages and results between MCP and the seam. Sessions are saved
(`Persistence::Save`) so a coder and a reviewer can return to them across client
restarts.

Prerequisites, decisions and safety rules are stated in
[agent-seam](agent-seam.md) (Prerequisites, Direction, Design rules and decided
calls); this plan owns only the MCP translator. The build order is in the
[plan index](README.md#build-order).

## Protocol version and client limits

Protocol basis: `modelcontextprotocol.io` (`2026-07-28` is the latest revision:
a stateless major version that removes `initialize` and puts `protocolVersion`
in `_meta`), and client docs fetched 2026-12-26 (sources below).

`hrdr mcp` starts with the classic handshake as a dual-compatible legacy server:
`initialize` echoes the client's requested version if it is in
`{2025-06-18, 2025-11-25, 2024-11-05}`, else answers `2025-06-18`; advertises
`capabilities: { tools: {} }` and `serverInfo: { name: "hrdr", version }`.
Claude Code (v2.1.323+) and opencode are documented to probe for `2026-07-28`
and fall back to the initialize handshake; Codex, Gemini and Antigravity
fallback is not documented on the pages read. `server/discover` is added only if
a client is found not to fall back; `2026-07-28` stateless mode is a later slice
that changes request envelopes, not tool semantics.

| Client      | Time limits (source, fetched 2026-12-26)                                                                                                                                                                                                                                            | Output limits (source)                                                                                                                                                                                                                              |
| ----------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Claude Code | Per-server `timeout` ms (min 1000) caps the whole call and overrides `MCP_TOOL_TIMEOUT`; idle default 30 min stdio / 5 min HTTP/SSE/WS (`CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT`); startup 30 s (`MCP_TIMEOUT`); calls past 2 min background (`docs.claude.com/en/docs/claude-code/mcp`) | 10,000-token warning, 25,000-token default cap (`MAX_MCP_OUTPUT_TOKENS`); text > 50,000 chars persisted to a file unless `_meta["anthropic/maxResultSizeChars"]`; error > ~11,000 chars keeps first/last 5,000; HTTP/SSE > 16 MiB fails (same page) |
| Codex       | `tool_timeout_sec` default 60 s; `startup_timeout_sec` 10 s (`learn.chatgpt.com/docs/config-file/config-reference.md`)                                                                                                                                                              | `output_token_limit`/`tool_output_token_limit` exist; numeric default not published                                                                                                                                                                 |
| opencode    | startup 30 s, catalog 30 s, execution 12 hours; per-server `timeout` overrides; probes `2026-07-28` then falls back (`opencode.ai/docs/mcp-servers`)                                                                                                                                | Not found                                                                                                                                                                                                                                           |
| Gemini CLI  | handshake 60,000 ms, discovery 10,000 ms, tool execution 600,000 ms (`raw.githubusercontent.com/google-gemini/gemini-cli/main/docs/tools/mcp-server.md`; Gemini CLI replaced by Antigravity CLI 2026-06-18 for unpaid/Google One users)                                             | Not found                                                                                                                                                                                                                                           |
| Antigravity | 5 min to connect/list, 180 s per tool call; `timeoutSeconds` replaces both (`antigravity.google/docs/mcp`)                                                                                                                                                                          | Not found                                                                                                                                                                                                                                           |

Consequences: every tool call returns within 20–30 s (below the shortest
documented 60 s default); no tool waits for a turn to end — `session_wait`
returns a bounded page; pages stay under ~16 KiB of text so Claude Code's
25k-token cap never spills to disk; progress heartbeats every ~10 s when
`_meta.progressToken` is supplied keep Claude Code's idle timer fed.

## Tools

Nine tools in the `session` family (no `hrdr_` prefix; clients namespace by
server as `mcp__hrdr__session_start`). Successful results are `tools/call` →
`content: [{ type: "text", text: "<JSON>" }]`, `isError: false`; tool errors are
`isError: true` with a short plain text message the calling model can act on.
JSON-RPC errors are for malformed requests and unknown methods only. JSON
schemas are documented in `docs/mcp-server.md`.

| Tool             | Parameters                                                                                                                                       | Result (JSON in text)                                                                                                                                                                                                                                                                       |
| ---------------- | ------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `session_start`  | `cwd` (absolute), `name?`, `model?` (any model configured in hrdr), `read_only?` (narrow-only), `agent?` (narrow-only profile, trusted cwd only) | `{ session_id, cwd, model: "provider://model", status: "idle", policy, trusted: true, max_cost_usd }`                                                                                                                                                                                       |
| `session_send`   | `session_id`, `text`                                                                                                                             | `{ accepted: true, turn: "started"\|"queued", queued }`                                                                                                                                                                                                                                     |
| `session_wait`   | `session_id`, `after_cursor?` (default current head), `timeout_ms?` (default 20000, cap 30000)                                                   | `{ events: [{ cursor, agent, record }] (records only), next_cursor, has_more, timed_out, turn_ended, snapshot }`; pages capped at ~16 KiB of text; returns as soon as one event exists, the turn ends, or the timeout fires                                                                 |
| `session_status` | `session_id`                                                                                                                                     | `SessionSnapshot` JSON as of hrdr-mcp slice 2: status, queued, last_turn, usage, `cost_usd`, `cost_partial`, `max_cost_usd`, `model`, `cwd`, `policy`; later fields arrive in their slices (`subagents` with [agent-seam](agent-seam.md) slice 4.3)                                         |
| `session_report` | `session_id`, `from_cursor?`                                                                                                                     | `SessionReport`: `{ final_text, from_cursor, turn_end, usage, cost_usd, cost_partial, error? }` — carries a failed tool or guardrail message so the client's model can ask its own user and send the answer with `session_send`                                                             |
| `session_cancel` | `session_id`                                                                                                                                     | `{ cancelled: bool, restored: [text…], status }`; idempotent; settles open tools and returns the queued texts it removed                                                                                                                                                                    |
| `session_list`   | `cwd?`, `include_saved?` (default true)                                                                                                          | `{ sessions: [{ session_id, cwd, name, live, status, updated_at_ms, model }] }`                                                                                                                                                                                                             |
| `session_resume` | `session_id`, `cwd`, `model?`, `read_only?` (adds only), `agent?` (narrow-only profile, trusted cwd only)                                        | `{ session_id, cwd, model, status, trusted, policy }`; loads from disk, re-applying the narrow-only profile it is given; a session saved `read_only` stays so, and the parameter may add it but never lift it (`false` does not); refuses untrusted cwd and a lock held by another frontend |
| `session_close`  | `session_id`                                                                                                                                     | `{ closed: true }`; cancels if running, saves, releases `SessionLock`, stops the owner                                                                                                                                                                                                      |

`agent` sets `SessionSpec.profile` to the profile's name; `read_only: true` sets
`Narrowing.read_only`. Both apply from hrdr-mcp slice 2, which persists
`read_only` in `SessionState` beside `profile`: a resume keeps it, and may add
it but never lift it.

`notifications/cancelled` cancels only the in-flight request — `session_wait`
returns its current state; it never stops the run (`session_cancel` does).
`AskPolicy::FailClosed` means the host never blocks an `Ask` waiting for a
reply; `session_send` is the channel for the client's answer. `ask` broadcast to
interactive clients does not apply here (`FailClosed`).

stdio transport: newline-delimited JSON-RPC 2.0 on stdin/stdout; stdout is
protocol only and tracing stays on stderr (`apps/hrdr/src/logging.rs`). Methods:
`initialize`, `notifications/initialized`, `ping`, `tools/list`, `tools/call`,
`notifications/cancelled`, and server→client `notifications/progress`. The
shared bounded line reader (limit `MAX_MCP_MESSAGE_BYTES`, UTF-8 validated,
`-32700`/`-32600`/`-32601`/`-32602`), and server-side argument validation via
`hrdr_tools::{check_arg_keys, tool_args}`; parameters only narrow policy; none
sets trust, sandbox, cost or keys.

## Client ownership of a run

Claude Code stops a stdio server on disconnect: `SIGINT`, then `SIGTERM` 100 ms
later, then `SIGKILL` after a further 400 ms on macOS/Linux; on Windows it
closes stdin, then ends the server's process tree 300 ms later (docs fetched
2026-12-26). Codex, opencode, Gemini and Antigravity close or kill stdio
children similarly (treat as process-tree kill; not individually documented).

The run continuing after its MCP client closes is decided (owner, 2026-12-26):
it keeps going until it is told to stop, in a detached process
([agent-seam](agent-seam.md), "Decided by the owner"). Slice 2's in-process
owner died with `hrdr mcp` and took the turn with it; slice 3 makes the owner
detached and reattachable, with an in-process fallback when Windows job
breakaway is refused.

`hrdr mcp` is the translator. On `session_start`/`session_resume` it spawns or
attaches to a hidden `hrdr __session serve --id <id>` (shaped like
`hrdr __peer mcp`) which runs one `SessionHost`, holds `SessionLock`, and
listens on a per-user owner-only local endpoint (Unix socket in
`$XDG_RUNTIME_DIR/hrdr/sessions/` on Linux, short `/tmp/hrdr-<uid>-s/` path on
macOS because of the 104-byte `sun_path` limit, named pipe on Windows) with a
token and constant-time check. Unix detaches with `setsid()`; Windows tries
`CREATE_BREAKAWAY_FROM_JOB | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP` and
falls back to an in-process host when the client's job forbids breakaway
(documented: the run then ends with the client but remains resumable from disk).
The owner exits after turn end plus a linger window with no attached client, or
on `session_close`; stale locks are reaped by the existing PID+lease logic. A
single per-user daemon is the later backend swap if a hard total cap or many
concurrent sessions require it; the tool contract and IPC frames do not change.

## Safety rules (rules of this design)

| Concern                      | Rule                                                                                                                                                                                                                                                                                                                                                                                                     |
| ---------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Trust per directory          | `hrdr_agent::trust::is_trusted`, exact paths only; the trust decision reaches the host as a value from the frontend ([agent-seam](agent-seam.md), Design), not the binary's `TrustGateMode`; `--trust`/`--trust-always` on `hrdr mcp` apply to its sessions. An untrusted cwd is refused with the command to trust it; a jailed launch opens confined. An MCP parameter never marks a directory trusted. |
| Sandbox and policy           | From hrdr config and launch flags only. `model` resolves in hrdr-configured providers; `read_only` and an `agent` profile narrow only. No trust, sandbox, key or cost fields in tool parameters; `Narrowing` is enforced in `hrdr-agent`'s tool gate. `read_only` sets the `Narrowing`'s `read_only`; an `agent` profile's own narrow modes apply through the profile.                                   |
| `ask` and guardrails         | `AskPolicy::FailClosed`: no interactive client to answer; `GuardrailAction::Ask` and the `ask` tool fail closed, `Block` stays a block. The report carries the failed tool call and its message. No `elicitation/create` in v1.                                                                                                                                                                          |
| Cost and session caps        | Per-session `AgentConfig.max_cost` from config/`--max-cost`, plus optional `mcp_max_cost_total` across sessions (decided, owner 2026-12-26) and `mcp_max_sessions`. Checked before each model call; total cap sums live owners on `session_start`/`session_send` (overshoot bounded by one in-flight call per session).                                                                                  |
| Two writers in one directory | A second write-capable session in the same cwd is refused with the list of live `SessionLock` holders and a `session_resume` hint (decided, owner 2026-12-26). Read-only sessions are allowed alongside a writer; same-id `session_resume` is always allowed. Only hrdr processes holding `SessionLock` are visible.                                                                                     |
| Recursion                    | `HRDR_MCP_SESSION=1` is inherited by agent descendants, shells and spawned MCP servers; `hrdr mcp` refuses to start when it is set, and `[[mcp]]` entries invoking hrdr with `mcp`/`__session serve` are filtered for MCP-started sessions. A shell running `hrdr run` is normal recursion bounded by sandbox/steps/cost.                                                                                |
| Peers and messaging          | `no_messaging` for MCP sessions: no peer discovery, outbox or cross-session messaging side door.                                                                                                                                                                                                                                                                                                         |
| Credentials and logs         | Results carry session id, `provider://model`, usage, cost, cwd, status, report/events only — never config dumps, env vars, headers, keys or provider resolution details. Provider errors are redacted; logs stay on stderr. Owner-only permissions on session files and the IPC endpoint.                                                                                                                |
| Persistence                  | Sessions are saved under the existing retention rules so they can be resumed; task text and tool output are on disk.                                                                                                                                                                                                                                                                                     |

## Reuse of existing MCP code

- Extract one shared `crates/hrdr-tools/src/mcp/protocol.rs` (public) with
  `SUPPORTED_PROTOCOL_VERSIONS`, `negotiate_protocol_version`,
  `MAX_MCP_MESSAGE_BYTES`, the bounded line reader (the caller passes the limit
  and handles "too long"), JSON-RPC envelopes/errors,
  `InitializeParams`/`Result`, `ToolDescriptor`, `CallToolParams`/`Result`,
  `Content`, `ProgressParams` and method names. Thin transport loops stay in
  `acp/mcp_bridge.rs` (loopback HTTP, `2024-11-05`, bearer auth,
  `BRIDGED_HRDR_TOOLS`, body/header caps) and `messaging/adapter.rs`
  (`run_mcp_stdio`, `2024-11-05`, `MCP_LINE_MAX_BYTES`); move both onto the
  shared types with byte-compatible output, and include `hrdr __peer mcp` in
  that move. Reuse the result envelope (`content` text + `isError`),
  `jsonrpc_result`/`jsonrpc_error`, 32-byte hex bearer generation and
  `constant_time_eq`/`is_authorized`, the `tools/list`/`tools/call` dispatch
  pattern, and `check_arg_keys`/`tool_args`.
- Do not reuse `AcpMcpBridge` itself (loopback TCP and ACP wiring),
  `BRIDGED_HRDR_TOOLS` (model tools, not session controls) or `ToolContext`
  execution. No new crate or external dependency.

## Slices in build order

Depends on [agent-seam](agent-seam.md) slices 1–2; its prerequisites are listed
in [agent-seam](agent-seam.md#prerequisites). The two-writer refusal, the total
cost cap and the detached owner are decided (owner, 2026-12-26); the slices
build them as decided, not as recommendations.

1. **Shared MCP protocol module.** — **done** (2026-12-29). New
   `crates/hrdr-tools/src/mcp/protocol.rs`; `mcp/{mod,client,transport}.rs`,
   `hrdr-tools/src/lib.rs`, `acp/mcp_bridge.rs`, `messaging/adapter.rs`
   (including `hrdr __peer mcp`). The module exports `MAX_MCP_MESSAGE_BYTES`
   (moved from `mcp/mod.rs`) and owns the one bounded line reader, replacing
   `read_stdio_line_capped` (`mcp/client.rs`) and `read_bounded_line`
   (`messaging/adapter.rs`, `acp/mod.rs`). It takes `max_bytes` and returns a
   line, end of input or "too long"; on "too long" the client skips the rest of
   the line, and the adapter and ACP abort. **Done:**
   `negotiate_protocol_version` echoes a supported client version and otherwise
   returns `2025-06-18` (the configured fallback version); both existing servers
   keep their fixed `2024-11-05` version and their wire tests stay green; each
   existing reader caller keeps its own limit and its behaviour on an oversized
   line.
2. **`hrdr mcp` stdio server and the nine tools (in-process owner).** — **done**
   (2026-12-29). `apps/hrdr/src/{cli,main,trust_gate,mcp_cli}.rs`,
   `crates/hrdr-agent/src/session/state.rs`,
   `crates/hrdr-agent/src/session_host/mod.rs`, the tool gate (`ToolContext` in
   `crates/hrdr-tools/src/lib.rs`), new `apps/hrdr/tests/mcp_server.rs`,
   `docs/mcp-server.md`. **Done:** `initialize` negotiates, `tools/list` lists
   nine tools, stdout is JSON-RPC only; untrusted cwd refused; `session_send` →
   `session_wait` pages with `next_cursor` and returns within the bound while
   the mock model stalls; `status`, `report`, `cancel` and `resume` work across
   a clean close and reopen in-process (until slice 3, killing `hrdr mcp` ends
   the running turn — the resumed session loads from disk with no replayed live
   turn); oversized events paginate; tool errors are `isError: true`;
   `--max-cost` caps a session; progress notification arrives with a token; an
   MCP session has no cross-session messaging (`no_messaging`); a session
   started `read_only` cannot write after `session_resume`, with the parameter
   left out or `false`, and `read_only: true` on resume confines one that was
   not. Real process tests use the mock provider and `with_test_env` (never the
   real profile). **Round 1 fixes:** live sessions keyed by `(cwd, session_id)`
   with ambiguous bare ids refused, main-agent-only `TurnEnded` wait pages,
   report errors scoped to the latest turn with durable-transcript fallback on
   resume, `Narrowing` enforced at `ToolRegistry::execute` (including `agent`
   under `no_background` and messaging tools under `no_messaging`), start-time
   profile `max_steps` capped, resume saved-cwd and trust validation, oversized
   JSON-RPC line resync, and process tests for all of these.
3. **Detached session owner and reattach.** — **done** (2026-12-29).
   `apps/hrdr/src/{session_cli,cli,main,trust_gate}.rs`,
   `session_host/{owner,ipc,detach}.rs`,
   `mcp_cli/{mod,sessions,wait,owners}.rs`. **Done:** kill `hrdr mcp` mid-turn,
   start a new one, `session_resume` reattaches to the live owner and
   `session_wait` sees the turn end; owner exits after linger;
   tokenless/wrong-token IPC refused; stale lock reaped. Windows/macOS detach
   paths compile only in CI — local verification was Linux (the gap is recorded
   here and in `docs/mcp-server.md`).
4. **Safety rules.** — **done** (2026-12-29). `session_host/writers.rs`, config
   tables (`mcp_max_cost_total`, `mcp_max_sessions`, `mcp_linger_secs`),
   `mcp_cli.rs`, `cli.rs`, `session_host/owner.rs`, `session_host/startup.rs`,
   `session/lock.rs`, `redact.rs`, `apps/hrdr/tests/mcp_server.rs`, docs.
   **Done:** second writer in the same cwd refused with live holder and
   `session_resume` hint, read-only allowed, same-id resume allowed, live
   read-only owners do not block writers; `HRDR_MCP_SESSION` refuses launch and
   is inherited by shells; `[[mcp]]` entries invoking `hrdr mcp` /
   `hrdr __session serve` are filtered out; total cap stops a new turn/session;
   `mcp_max_sessions` refuses a start past the cap; config validation, matcher
   and credential-redaction tests pass. Local verification was Linux; Windows
   compile checked with cross-target clippy.
5. **First-use proof across restart.** The first use (owner, 2026-12-26): a
   coder and a reviewer driven from Claude Code, resumed across a restart of
   `hrdr mcp`. `apps/hrdr/tests/mcp_workflow.rs`, `docs/mcp-server.md` "Driving
   a coder and a reviewer from Claude Code". **Done:** two sessions in one temp
   repo (coder write, reviewer read-only) on the mock provider; coder round 1,
   reviewer round 1, kill and restart `hrdr mcp`, `session_resume` coder, send
   review findings, and assert the next model request carries round 1's messages
   while the reviewer never wrote to the tree. Concretely:
   `claude mcp add hrdr -- hrdr mcp`, `session_start { cwd, name: "coder" }`,
   `session_send`, `session_wait`/`session_report`,
   `session_start { cwd, name: "reviewer", read_only: true }`, then
   `session_resume` after restart.
