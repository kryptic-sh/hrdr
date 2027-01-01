# `hrdr acp` (ACP server)

Status: **in progress** (owner, 2026-12-26). `hrdr acp` is an ACP v1 stable
agent over stdio, a thin translator over [agent-seam](agent-seam.md)'s
`SessionService` / `SessionHandle`. It does not create a second session host;
`acp/server/*` only maps ACP methods, updates and permissions onto the seam. ACP
v2 preview is out of scope. Sessions are saved (`Persistence::Save`) so they can
be resumed, including from a session started through `hrdr mcp`.

Prerequisites and decisions are stated in [agent-seam](agent-seam.md)
(Prerequisites, Direction, Design rules and decided calls); this plan owns only
the ACP translator. The build order is in the
[plan index](README.md#build-order).

Protocol basis: `agentclientprotocol.com/protocol/v1/` and
`agentclientprotocol/agent-client-protocol` `schema/v1/schema.json`, read
2026-12-26. Existing `ACP_PROTOCOL_VERSION = 1` in
`crates/hrdr-agent/src/acp/protocol.rs` is client-side only.

## Methods, notifications and what they map to

| ACP message                                                          | Maps to                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| -------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `initialize`                                                         | Returns `protocolVersion: 1`, `agentInfo` (`hrdr` + version), capabilities, `authMethods: []`. Shared `acp/protocol.rs` types gain server envelopes; `ACP_LINE_MAX_BYTES` and `write_json_line_shared` move to `acp/stdio.rs`, which reads with the shared MCP bounded line reader (`crates/hrdr-tools/src/mcp/protocol.rs`; see [mcp-server.md](../mcp-server.md)).                                                                                                                                                                                                                                                                                                                                                                                |
| `session/new`                                                        | `SessionService::start(SessionSpec { persistence: Save, .. })` after validating absolute `cwd` and applying hrdr's trust/sandbox gate; connects hrdr-configured MCP. Refuses non-empty client `mcpServers`; ignores `systemPrompt` and `additionalDirectories` (capabilities not advertised).                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `session/prompt`                                                     | Converts `ContentBlock[]` (text and `resource_link` in the baseline, `image` once `promptCapabilities.image` is enabled) to `Steer` and `SessionCommand::Submit`, streams `session/update` from `SessionHandle::wait`, and returns ACP `stopReason` (`end_turn`, `cancelled`, `max_turn_requests`). `agent_message_chunk`/`agent_thought_chunk` carry display-clean text; raw records stay in persisted data. The turn waits for delegated sub-agent reports the model is awaiting.                                                                                                                                                                                                                                                                 |
| `session/cancel`                                                     | `SessionCommand::Cancel`; settles open tool calls, sends final updates, returns `stopReason: "cancelled"`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `session/load`, `session/resume`                                     | `SessionService::resume` plus `SessionHandle::history` replay as `session/update` without re-running tools; `resume` restores without replay. `loadSession` and `sessionCapabilities.resume` advertised only once implemented; ACP session ids are opaque and stable across reconnects (bound to cwd and session id).                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `session/list`, `session/close`, `session/delete`, `session/options` | `SessionService::list` filtered by absolute cwd with opaque cursor pagination; `close` cancels, saves, releases the lock and returns `{}` idempotently. `delete`, `options`, `set_title` and `set_mode` are not advertised in this design (ACP v1 treats modes as legacy; hrdr has no client-controlled permission mode).                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `session/set_config_option`                                          | Typed `SwitchModel`/`SetEffort`/`SetMode` `SessionCommand` from an hrdr-owned allow-list only, in the later capability slice. Never exposes sandbox, trust, guardrails, `max_cost` or credentials.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `authenticate`, `logout`, `auth/status`                              | Not advertised (`authMethods: []`); hrdr credentials come from its normal config/keychain/OAuth. No client API keys.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `session/update` (client-facing)                                     | `agent_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update`, `plan`, `usage_update`, `notice`, `subagent_update`, `session_message`/`session_message_chunk`, `compaction_update`/`compaction_summary_chunk`, `plan_update`/`plan_removed`, `available_commands_update`, `config_option_update`, `session_info_update`. Each is capability-gated: `plan` from `TodoUpdated`, `usage_update` from `Usage` once context accounting is valid, `notice` and compaction updates only with `session.notices`/`session.compaction` (no fabricated compaction from free-form notice text), child updates only with `subagents`. `tool_call_update.content` replaces the collection, so accumulated display text is maintained server-side. |
| `session/request_permission` (agent→client)                          | `AskKind::Guardrail` from the host's one `AskQueue` maps to `allow_once`/`reject_once`; no `allow_always`. `AskKind::Question` uses `elicitation/create` only when the client advertises `elicitation.form`; otherwise it fails closed.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `$/cancel_request`                                                   | Cancels a pending JSON-RPC request cleanly; `session/cancel` remains the prompt-turn mechanism.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |

Agent capabilities: `loadSession` only with the persistence slice;
`promptCapabilities.image` only with image attachment conversion
(`audio: false`, `embeddedContext: false`); `mcpCapabilities` `http: false`,
`sse: false` (hrdr-configured MCP servers still connect internally);
`sessionCapabilities` `list`, `close`, `resume` when implemented, `delete`,
`options`, `title`, `additionalDirectories`, `systemPrompt` false.

## Permissions and refusal policy

hrdr decides every security boundary; a client can only narrow policy through
`Narrowing`, never widen it.

| Decision                   | Rule                                                                                                                                                                                                                                                                                                                                                                                                                          |
| -------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Directory trust            | `hrdr_agent::trust` exact paths plus launch `--trust`/`--trust-always`. An untrusted absolute `cwd` is refused at `session/new`/`load`/`resume` with `-32602` and a message naming how to trust it; a jailed or read-only launch opens confined. No ACP method marks trust.                                                                                                                                                   |
| Sandbox, cost, credentials | `AgentConfig`/`SandboxPolicy` and `max_cost` come from hrdr config/CLI and are enforced in `hrdr-agent`'s tool gate (`no_background`, `no_watches`, `no_messaging` for ACP). Budget cap returns `-32900` with `spent_usd`/`cap_usd` in `data` after partial streamed output; `max_steps` maps to `max_turn_requests`. No client keys or `mcpServers` (`-32602`); no secrets in responses or `_meta`.                          |
| Guardrail `Block` / `Ask`  | `Block` fails with no permission request; `Ask` maps to `session/request_permission` `allow_once`/`reject_once` only, and reject/cancel/channel close fails closed.                                                                                                                                                                                                                                                           |
| File access                | hrdr's own `read`/`write`/`edit`/`shell` under `SandboxPolicy`. Client `fs/*` and `terminal/*` capabilities are ignored in this design; a later opt-in `fs/*` must still pass `resolve_read`/`resolve_write`.                                                                                                                                                                                                                 |
| Refused work               | Background `shell` commands and one-shot or repeating watches return a clear tool error (ACP v1 has no background-work list or lifecycle; a pending prompt would look hung). Cross-session peer messaging, discovery and outbox are disabled (`no_messaging`); same-session sub-agent messages are allowed only through the child-session mapping below. Child prompt/cancel control is deferred to the seam's command scope. |

Sub-agent children: when the client advertises `subagents`, each hrdr sub-agent
becomes an ACP child session named `<parent-acp-session-id>.<SubagentId>` (the
durable id, never the ephemeral `task#N`; a subagent id is unique only within
its parent session), announced by `subagent_update` carrying its session id,
title and `running` state before any child `session/update`. Without the
capability, the parent `task` tool call carries progress and result only.
`session_message`/`session_message_chunk` updates are not emitted: every ACP
session runs with `no_messaging`, so the messaging tools are not registered;
wiring those updates needs a slice that gives an ACP session a messaging scope.

## Slices in build order

Depends on [agent-seam](agent-seam.md) slice 2, the shared MCP protocol module
from `hrdr mcp` ([mcp-server.md](../mcp-server.md)) and
[transcript-core](transcript-core.md)'s display Slice B — all landed (2026-12-29
and 2026-12-30) — so slices 3–6 are ready to start; its other prerequisites are
listed in [agent-seam](agent-seam.md#prerequisites). It may run beside
[agent-seam](agent-seam.md)'s slices 4 and 5 now that slice 2 has landed; only
its cross-load test (slice 4) waits for `hrdr mcp`'s saved sessions. Its
tool-policy gate in `hrdr-agent` should land before or with slice 4.4. A session
started by `hrdr mcp` (with its narrow-only `agent` profile) is closed before
`hrdr acp` loads it: `SessionSpec.profile` is persisted in `SessionState`
([agent-seam](agent-seam.md) slice 2 adds the field, `hrdr mcp` writes it; see
[mcp-server.md](../mcp-server.md)), and `SessionService::resume` re-applies a
persisted profile only when narrower and keeps a persisted `read_only`, so no
load can widen what `hrdr mcp` started.

1. **Shared ACP v1 wire and transport (refactor, no behaviour change).** —
   **done** (2026-12-30). `crates/hrdr-agent/src/acp/protocol.rs` (split into
   `acp/protocol/` if needed), new `acp/stdio.rs`, `acp/mod.rs`. Add missing v1
   server request/response/update/capability types and golden serde tests
   against the schema shapes. **Done:** the golden serde tests pass and the
   existing client tests stay green. **Depends:** nothing from
   [agent-seam](agent-seam.md) beyond slice 1's types (wire only); the shared
   MCP bounded line reader (`crates/hrdr-tools/src/mcp/protocol.rs`; see
   [mcp-server.md](../mcp-server.md)).
2. **Minimal `hrdr acp` server on the seam.** — **done** (2026-12-30).
   `apps/hrdr/src/{cli,main,acp_cli}.rs`,
   `acp/server/{mod,rpc,capabilities,session,translate}.rs`,
   `apps/hrdr/tests/acp_server.rs`, `docs/acp-agent.md`. `initialize`,
   `session/new`, `session/prompt` (text and `resource_link`), `session/cancel`,
   `stopReason`, stderr-only logging. **Done:** real `AcpClient` (extended with
   client capabilities and no-op cwd isolation; no fake JSON-RPC responder)
   against a mock provider and `with_test_env` asserts version, capabilities,
   streamed text/thought, clean display text, cancel, bad/untrusted cwd refusal,
   and stdout containing only JSON-RPC. **Depends:** slice 1,
   [agent-seam](agent-seam.md) slice 2 and
   [transcript-core](transcript-core.md)'s display Slice B.
3. **Tools, plans, usage, guardrail permissions, budget and policy gate.** —
   **done** (2027-01-01). `acp/server/{translate,permission}.rs`, the ACP
   `Narrowing` policy gate in `hrdr-agent`'s `ToolContext`, `AskQueue` bridge.
   **Done:** `tool_call`/`tool_call_update` id and state transitions, `plan`,
   `usage_update`, `allow_once`/`reject_once` (no `allow_always`, no permission
   on a hard block), `max_turn_requests` and `-32900` budget cap, image prompt
   conversion, client `_meta`/`configId` changes nothing, background shell and
   watches fail closed, cross-session messaging absent, and an ask raised
   outside a prompt or still pending when one starts is answered cancelled.
   **Depends:** slice 2. `Ask`, `AskClosed`, `Answer` and
   `AskPolicy::Interactive` are added by this slice or
   [agent-seam](agent-seam.md) slice 4.1, whichever lands first.
4. **Persisted sessions, load/list/close/resume and replay.** — **done**
   (2027-01-02). `acp/server/{session,list,replay}.rs` on
   `SessionHandle::history` and `SessionService::resume`. **Done:** a session
   started by `hrdr mcp` (closed first, per the header above) loads in
   `hrdr acp` and replays history without re-running tools; two `hrdr acp`
   processes share an isolated data dir; create/prompt/close, then second
   process `session/list` and `load` replays history without re-running tools;
   `resume` sends no updates; close cancels an active turn; corrupt transcript
   handled. Advertise `loadSession`, `list`, `close`, `resume` only here.
   **Depends:** slice 2; the cross-load test also needs `hrdr mcp`'s saved
   sessions ([mcp-server.md](../mcp-server.md)).
5. **Capability-gated child sessions, notices and typed compaction.** — **done**
   (2027-01-02). `acp/server/translate.rs`, `AskKind::Question` elicitation.
   **Done:** `subagent_update` before child updates with the parent-scoped
   durable `SubagentId` when `subagents` is advertised, absent otherwise;
   `notice` updates only with `session.notices`; no `compaction_update` is sent,
   since the seam carries no typed compaction data; `ask` via
   `elicitation/create` only when `elicitation.form` is advertised, else fails
   closed. **Depends:** slice 3 and slice 4.
6. **Optional later capabilities (owner call).** Config options via typed
   `SwitchModel`/`SetEffort`/`SetMode`, `session/options`, `session/set_title`,
   `session/delete`, slash-command advertisement, opt-in client `fs/*` with
   sandbox re-check, auth status if hrdr gains a login CLI. Files:
   `acp/server/{translate,capabilities}.rs`, `docs/acp-agent.md`. **Done:** each
   capability is advertised only after its own tests pass. **Depends:** slice 3;
   `SwitchModel`/`SetEffort`/`SetMode` are added here or by
   [agent-seam](agent-seam.md) slice 4.4, whichever lands first.
