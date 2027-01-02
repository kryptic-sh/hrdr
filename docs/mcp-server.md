# `hrdr mcp` MCP server

`hrdr mcp` is a stdio [Model Context Protocol](https://modelcontextprotocol.io)
server that exposes hrdr sessions as nine tools. It is a translator over the
session seam (`SessionService` / `SessionHandle`) and owns no agent, queue,
event log or save writer of its own: a session is saved (`Persistence::Save`) so
a coder and a reviewer can return to it across client restarts.

For connecting hrdr **to** MCP servers as a client, see [mcp.md](mcp.md).

## Running

```bash
hrdr mcp [--max-cost USD] [--mcp-max-cost-total USD] [--mcp-max-sessions N] [--mcp-linger-secs SECS]
```

`hrdr mcp` speaks newline-delimited JSON-RPC 2.0 on stdin/stdout. Stdout is
protocol only; every warning, tracing line and diagnostic stays on stderr. The
usual global flags apply (`--model`, `--sandbox`, `--agent`, `--trust`,
`--trust-always`, configuration options).

- `--max-cost USD` sets the per-session cost cap applied to every session the
  server starts (checked before each model call). The cap is also visible as
  `max_cost_usd` in `session_start` and `session_status`.
- `--mcp-max-cost-total USD` caps the total spend across all live sessions
  (`mcp_max_cost_total`, `$HRDR_MCP_MAX_COST_TOTAL`). A new session or turn is
  refused once the live total reaches it.
- `--mcp-max-sessions N` caps live sessions across detached owners and
  in-process hosts (`mcp_max_sessions`, `$HRDR_MCP_MAX_SESSIONS`). `0` is
  refused.
- `--mcp-linger-secs SECS` sets how long a detached owner stays alive after its
  turn ends with no attached client (`mcp_linger_secs`, `$HRDR_MCP_LINGER_SECS`;
  default 60, `0` allowed, maximum 86400).
- `--sandbox jail` opens untrusted working directories confined instead of
  refusing them (see Trust below). `--sandbox` overrides config/profile modes as
  for other commands.
- `--trust` trusts the process working directory for this process only;
  `--trust-always` trusts and records it. Neither prompts.

The server never asks the user a question interactively. `AskPolicy::FailClosed`
is installed on every host, so the `ask` tool fails immediately with a "no
interactive user" error and a blocked guardrail (`GuardrailAction::Ask`) fails
closed. `session_report` carries the failed tool or turn error so the calling
model can ask its own user and send the answer with `session_send`.

On stdin EOF the server disconnects from live detached owners without stopping
them: each owner keeps its turn running (or lingers briefly) so a later
`hrdr mcp` can reattach with `session_resume`. Any in-process fallback session
(cancelling a running turn, saving, releasing the open lock) still shuts down
cleanly.

MCP clients stop stdio servers on disconnect: Claude Code sends `SIGINT`, then
`SIGTERM` 100 ms later, then `SIGKILL` after a further 400 ms on macOS/Linux; on
Windows it closes stdin, then ends the server's process tree 300 ms later.
Codex, opencode, Gemini and Antigravity close or kill stdio children similarly
(treat as a process-tree kill; not individually documented).

## Driving a coder and a reviewer from Claude Code

Register the server once:

```bash
claude mcp add hrdr -- hrdr mcp
```

Claude Code namespaces the tools as `mcp__hrdr__session_start` and so on. Start
a write-capable coder in the repository:

```json
{
  "name": "session_start",
  "arguments": { "cwd": "/abs/path/to/repo", "name": "coder" }
}
```

Keep the returned `session_id`, send the task, then page `session_wait` with the
returned `next_cursor` until `turn_ended` and read `session_report`:

```json
{ "name": "session_send", "arguments": { "session_id": "<coder-id>", "text": "Edit src/lib.rs so answer returns 42." } }
{ "name": "session_wait", "arguments": { "session_id": "<coder-id>", "after_cursor": 0, "timeout_ms": 20000 } }
{ "name": "session_report", "arguments": { "session_id": "<coder-id>" } }
```

For a later turn on the same live session, start the wait from the `event_head`
returned by `session_status` before `session_send` (or from the last
`next_cursor` of the previous turn), so a fast turn cannot finish before the
wait starts.

Start a read-only reviewer in the same `cwd` alongside the live writer; its tool
set excludes `write`, `edit` and `replace`, so an attempted write fails closed
and leaves the tree unchanged:

```json
{
  "name": "session_start",
  "arguments": {
    "cwd": "/abs/path/to/repo",
    "name": "reviewer",
    "read_only": true
  }
}
```

Send the reviewer the review task, wait for its turn and read its report, then
send the findings back to the coder with `session_send`. If Claude Code restarts
`hrdr mcp` (or a later session wants the same conversation), call
`session_resume` with the `session_id` and `cwd`: a live detached owner is
reattached, or the saved session resumes from disk, and the next turn carries
the earlier conversation history. Close both sessions with `session_close` when
done.

Other MCP clients use the same stdio command (`hrdr`, argument `mcp`). For
example, Antigravity reads `mcpServers` from `~/.gemini/config/mcp_config.json`:

```json
{
  "mcpServers": {
    "hrdr": {
      "command": "hrdr",
      "args": ["mcp"]
    }
  }
}
```

The `cwd` must already be trusted (or pass `--trust`/`--trust-always` to
`hrdr mcp`); client time and output limits are covered under [Limits](#limits).

## Detached owner lifecycle

Each session lives in its own detached `hrdr __session serve` owner process,
holding the session's open `SessionLock` and serving one `SessionHost` over a
per-user, owner-only local IPC endpoint:

- Linux: a Unix socket under `$XDG_RUNTIME_DIR/hrdr/sessions/` (falling back to
  a per-user temp directory when `XDG_RUNTIME_DIR` is unset).
- macOS: a short `/tmp/hrdr-<uid>-s/` parent so the socket path (including the
  per-user `hrdr-ipc-<uid>` directory and longest endpoint name) stays under the
  104-byte `sun_path` limit.
- Windows: a per-user named pipe with a private DACL.
- `HRDR_IPC_DIR` overrides the parent directory for tests, so no test touches
  the real runtime directory.

`hrdr mcp` spawns `hrdr __session serve` with the request (session spec or
resume options, trust decision, narrowing, cost cap) written as one bounded JSON
frame on the owner's stdin pipe; provider keys and headers are never put in
argv. Non-secret config flags are forwarded to rebuild the same base config. The
owner redirects stdout and stderr to null, so it never writes into `hrdr mcp`'s
stdio pipes. On Unix it detaches with `setsid()`. On Windows it uses
`CREATE_BREAKAWAY_FROM_JOB | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`; if
the caller's job forbids breakaway (access denied), `hrdr mcp` falls back to an
in-process `SessionHost` for that session, which then lives and ends with the
MCP process but remains resumable from disk. The macOS and Windows detach paths
are compiled and exercised by CI; local verification ran on Linux.

The owner publishes an owner-metadata record atomically with owner-only (0600)
permissions, keyed by the session's normalized working directory and session id,
carrying its endpoint, PID, start time and a fresh random 32-byte hex bearer
token. Every IPC request must carry that token; it is checked in constant time
before deserializing into a command or acting on it, and tokenless or
wrong-token requests are refused. Local transport also authenticates the
same-user peer. Frames are bounded by `MAX_MCP_MESSAGE_BYTES`.

`session_resume` checks the owner record for `(canonical cwd, session_id)` and
pings/attaches over IPC. A live owner is reattached and its current snapshot
returned when compatible; `read_only: true` on a writable live owner, a
different `model`, or a different `agent` profile is refused cleanly rather than
widening or mutating a running session. A dead PID or dead endpoint is reaped
(stale metadata removed; the fresh owner's bind reclaims the stale socket
generation) and a fresh owner resumes the saved session from disk, which also
reaps a stale `SessionLock` through the existing PID+lease staleness logic. A
live lock held by another frontend with no owner record still refuses with the
existing `Busy` error. `session_list` includes live detached owners marked
`live: true` with their current status alongside saved sessions.

The owner stays alive while a turn runs or the session has background work, even
with no attached client. When no client is attached and the session is idle, the
linger window starts (default 60 seconds); it is configured by `mcp_linger_secs`
/ `HRDR_MCP_LINGER_SECS` / `--mcp-linger-secs` and passed to the owner as
`--linger-secs`. On `hrdr __session serve`, `--linger-secs` and
`HRDR_SESSION_LINGER_SECS` still work as the low-level fallback (tests use a
short value). A new attachment cancels it. When it expires the owner saves,
releases `SessionLock`, removes its owner metadata and closes its IPC endpoint,
then exits. `session_close` cancels any running turn, saves, releases the lock,
cleans up and exits immediately.

## Protocol

- Transport: newline-delimited JSON-RPC 2.0, UTF-8, bounded by
  `MAX_MCP_MESSAGE_BYTES`. An oversized line is skipped and answered with a
  parse error; an over-long message never aborts the connection.
- Handshake: the classic `initialize` handshake. The requested `protocolVersion`
  is echoed when it is one of `2025-06-18`, `2025-11-25` or `2024-11-05`; any
  other value answers `2025-06-18`. The server advertises
  `capabilities: { tools: {} }` and
  `serverInfo: { name: "hrdr", version: <crate version> }`.
- `notifications/initialized` is accepted and ignored (no reply).
- `ping` answers `{}`; `ping` and `tools/list` answer `-32602` when `params` is
  present and neither an object nor `null`.
- `tools/list` lists the nine tools with their JSON Schemas.
- `tools/call` runs one tool. A successful call returns
  `content: [{ type: "text", text: "<JSON>" }]`, `isError: false`. An actionable
  tool error returns `isError: true` with a short plain text message the calling
  model can act on.
- JSON-RPC errors are reserved for malformed requests and unknown methods:
  `-32700` parse error, `-32600` invalid request, `-32601` method not found,
  `-32602` invalid params.
- `notifications/cancelled` with `params.requestId` cancels only an in-flight
  `session_wait`: that request returns its current state (usually an empty page
  with the snapshot) and never stops the turn; `session_cancel` stops the turn.
  Requests run concurrently with stdin reading, so `ping`, `session_status` and
  `session_cancel` are answered while a `session_wait` is pending. Stdout writes
  are serialized.
- `notifications/progress`: when a `tools/call` for `session_wait` carries
  `_meta.progressToken`, the server emits a `notifications/progress`
  notification when the wait starts and then about every 10 seconds while it
  stays pending. This keeps client idle timers fed on long waits.

All tool argument objects are validated against the advertised schema with
`hrdr_tools::check_arg_keys` (unknown keys are refused with a suggestion and the
valid key list) and deserialized with `hrdr_tools::tool_args` (typed errors name
the offending field).

Protocol roadmap: `hrdr mcp` is a dual-compatible legacy server on the classic
`initialize` handshake while the latest MCP revision (`2026-07-28`) is a
stateless major version that removes `initialize` and puts `protocolVersion` in
`_meta`. Claude Code (v2.1.323+) and opencode probe for `2026-07-28` and fall
back to the initialize handshake; Codex, Gemini and Antigravity fallback is not
documented on the pages read. `server/discover` is added only if a client is
found not to fall back; `2026-07-28` stateless mode is a later change that
alters request envelopes, not tool semantics.

## Tools

Nine tools in the `session` family (clients namespace by server, e.g.
`mcp__hrdr__session_start`). No parameter can set trust, sandbox, credentials or
cost; `model` must resolve in hrdr-configured providers, and `read_only` and
`agent` only narrow policy.

### `session_start`

Start a new saved session in an existing, trusted working directory.

```json
{
  "type": "object",
  "properties": {
    "cwd": {
      "type": "string",
      "description": "Absolute path of the existing working directory; must be a trusted directory."
    },
    "name": {
      "type": "string",
      "description": "Optional display name for the session."
    },
    "model": {
      "type": "string",
      "description": "Optional model configured in hrdr, as `provider://model` or a bare model id on the launch provider."
    },
    "read_only": {
      "type": "boolean",
      "description": "Narrow the session to read-only (it cannot write files). Omit or false keeps the configured posture."
    },
    "agent": {
      "type": "string",
      "description": "Optional narrow-only agent profile name; allowed only for a trusted working directory."
    }
  },
  "required": ["cwd"],
  "additionalProperties": false
}
```

Result:

```json
{
  "session_id": "…",
  "cwd": "/abs/path",
  "model": "provider://model",
  "status": "idle",
  "policy": {
    "sandbox": "write",
    "read_only": false,
    "no_background": false,
    "no_watches": false,
    "no_messaging": true,
    "profile": null
  },
  "trusted": true,
  "max_cost_usd": null
}
```

### `session_send`

Send a message to a session's main agent. Starts a turn when idle or queues the
message behind a running turn.

```json
{
  "type": "object",
  "properties": {
    "session_id": {
      "type": "string",
      "description": "Session id from session_start, session_list or session_resume."
    },
    "text": {
      "type": "string",
      "description": "Message text to deliver to the session's main agent."
    }
  },
  "required": ["session_id", "text"],
  "additionalProperties": false
}
```

Result: `{ "accepted": true, "turn": "started" | "queued", "queued": 0 }`.

### `session_wait`

Wait for transcript records from a session and return a bounded page.

```json
{
  "type": "object",
  "properties": {
    "session_id": { "type": "string", "description": "Session id to watch." },
    "after_cursor": {
      "type": "integer",
      "minimum": 0,
      "description": "Only return events after this host event cursor. Defaults to the session's current event head."
    },
    "timeout_ms": {
      "type": "integer",
      "minimum": 0,
      "description": "Maximum time to wait, in milliseconds. Default 20000; capped at 30000."
    }
  },
  "required": ["session_id"],
  "additionalProperties": false
}
```

The wait returns as soon as an event exists, the main turn ends, or the timeout
fires. Default timeout is 20,000 ms; a larger value is capped at 30,000 ms. The
page is capped at about 16 KiB of JSON text (a single record larger than the cap
is returned alone rather than split). Only canonical `Record` events appear in
`events`; live bookkeeping events advance the cursor without appearing. When a
page is truncated by the cap, `has_more` is true and `turn_ended` stays null
until the page that reaches the end of the turn. A sub-agent's `TurnEnded` never
sets `turn_ended` or ends the page while the main turn is still running. If the
session closes while the wait is pending, the wait returns a clean final page
with an empty `events` list, `timed_out: false`, `has_more: false` and the
closing `snapshot`.

The host keeps a bounded event log ([Limits](#limits)). A call whose cursor is
older than what the log still holds returns `missed_events`, the number of
events it skipped, beside the events that are left; cursors stay what they were,
so `next_cursor` goes on as usual. The field is absent when nothing was dropped.
Turn ends are kept apart from streamed output, so no amount of output drops one.

```json
{
  "events": [
    {
      "cursor": 3,
      "agent": "main",
      "record": {
        "seq": 2,
        "at_ms": 1700000000000,
        "body": { "text": "hello" }
      }
    }
  ],
  "next_cursor": 5,
  "has_more": false,
  "timed_out": false,
  "turn_ended": { "status": "ended", "reason": "completed" },
  "snapshot": { "…": "SessionSnapshot" }
}
```

`turn_ended` (and `snapshot.last_turn`) is
`{ "status": "ended", "reason": "completed" | "max_steps" }`,
`{ "status": "cancelled" }` or
`{ "status": "failed", "kind": "max_cost" | "config" | "provider" | "hook", "message": "…" }`.

### `session_status`

Return the session's current snapshot.

```json
{
  "type": "object",
  "properties": {
    "session_id": { "type": "string", "description": "Session id to inspect." }
  },
  "required": ["session_id"],
  "additionalProperties": false
}
```

Result (a `SessionSnapshot`):

```json
{
  "session_id": "…",
  "cwd": "/abs/path",
  "model": "provider://model",
  "status": "idle",
  "queued": 0,
  "last_turn": null,
  "event_head": 5,
  "updated_at_ms": 1700000000000,
  "usage": { "…": "AgentUsage" },
  "cost_usd": 0.0,
  "cost_partial": false,
  "max_cost_usd": null,
  "policy": { "…": "SessionPolicy" },
  "trusted": true
}
```

`status` is one of `idle`, `running`, `waiting`, `compacting`, `cancelling`.
`usage` carries the main agent's token and cost counters with the session's
shared spend (including delegated agents) folded in; `cost_partial` lags true
when an unpriced model call made `cost_usd` only a floor.

### `session_report`

Return a concise report since a cursor: final assistant text, the turn outcome,
usage/cost and any error.

```json
{
  "type": "object",
  "properties": {
    "session_id": {
      "type": "string",
      "description": "Session id to report on."
    },
    "from_cursor": {
      "type": "integer",
      "minimum": 0,
      "description": "Return only text, turn outcomes and errors after this host event cursor. Defaults to 0."
    }
  },
  "required": ["session_id"],
  "additionalProperties": false
}
```

Result:

```json
{
  "final_text": "the assistant's final text",
  "from_cursor": 0,
  "turn_end": { "status": "ended", "reason": "completed" },
  "usage": { "…": "AgentUsage" },
  "cost_usd": 0.0,
  "cost_partial": false,
  "error": "tool `shell` failed: …"
}
```

`missed_events` is present when the host log had already dropped events after
`from_cursor`. `final_text`, `turn_end` and `error` still cover them: the host
folds the main agent's as events arrive, so sub-agent output cannot push them
out. A `final_text` over 1 MiB keeps its end and says that its beginning was
dropped.

`error` is omitted when nothing failed. A failed tool (including a guardrail or
`ask` refusal) or a failed turn becomes `error` so the calling model can act on
or relay it; a turn that completed normally with a failed tool still reports
that tool's error. `error` reflects the latest main turn in the window: it is
cleared when a later turn starts and when that turn ends cleanly without a
failed tool. Out-of-band `Notice` records do not clear `final_text`. A failed
tool's message over 16 KiB is cut there and says so.

`from_cursor` is per live host process, not a durable transcript cursor: the
host event log starts fresh when `hrdr mcp` restarts and resumes a session. On a
freshly resumed session with `from_cursor` 0 and no host events yet,
`session_report` falls back to the durable transcript for `final_text`;
`turn_end` and `error` describe only events recorded by the current host
process.

### `session_cancel`

Cancel a session's running turn, settling open tools and removing queued user
input. Special deliveries (peer messages, tool reports, harness notes,
orchestrator instructions) stay queued.

```json
{
  "type": "object",
  "properties": {
    "session_id": {
      "type": "string",
      "description": "Session id whose running turn to cancel."
    }
  },
  "required": ["session_id"],
  "additionalProperties": false
}
```

Result: `{ "cancelled": true, "restored": ["queued text"], "status": "idle" }`.
Idempotent: cancelling an idle session answers `cancelled: false` and an empty
`restored` list. `restored` holds the queued user message texts the cancel
removed (the queue may merge consecutive user messages into one entry); special
deliveries stay queued.

### `session_list`

List live and optionally saved sessions.

```json
{
  "type": "object",
  "properties": {
    "cwd": {
      "type": "string",
      "description": "Optional working directory path to filter by."
    },
    "include_saved": {
      "type": "boolean",
      "description": "Include sessions saved on disk but not live in this server. Default true."
    }
  },
  "required": [],
  "additionalProperties": false
}
```

Result:
`{ "sessions": [{ "session_id", "cwd", "name", "live", "status", "updated_at_ms", "model" }] }`.
A saved-only session has `live: false` and `status: null`.

### `session_resume`

Resume a saved session from disk.

```json
{
  "type": "object",
  "properties": {
    "session_id": {
      "type": "string",
      "description": "Saved session id to resume."
    },
    "cwd": {
      "type": "string",
      "description": "Absolute path of the session's trusted working directory."
    },
    "model": {
      "type": "string",
      "description": "Optional model configured in hrdr, as `provider://model` or a bare model id on the launch provider."
    },
    "read_only": {
      "type": "boolean",
      "description": "Adds read-only narrowing when true; false never lifts a saved read-only posture."
    },
    "agent": {
      "type": "string",
      "description": "Optional narrow-only agent profile name; allowed only for a trusted working directory."
    }
  },
  "required": ["session_id", "cwd"],
  "additionalProperties": false
}
```

Result: `{ "session_id", "cwd", "model", "status", "trusted", "policy" }`.

Resume loads the saved session, re-applies its persisted profile narrow-only and
re-applies the `agent` profile narrow-only when given. A session saved
`read_only` stays read-only when the parameter is omitted or `false`; passing
`read_only: true` confines a previously writable session and persists that
confinement. If a live detached owner already serves the session, the call
reattaches to it and returns its snapshot; it refuses `read_only: true` against
a writable live owner and different `model` or `agent` values while the owner is
live. An untrusted `cwd`, a lock held by another frontend, and an `agent`
profile on an untrusted directory are refused.

### `session_close`

Close a live session: cancel a running turn if needed, save, release its open
lock and stop its owner.

```json
{
  "type": "object",
  "properties": {
    "session_id": { "type": "string", "description": "Session id to close." }
  },
  "required": ["session_id"],
  "additionalProperties": false
}
```

Result: `{ "closed": true }`. A closed session stays on disk and can be reopened
with `session_resume`.

## Safety

- **Trust per directory.** The server checks trust for each `session_start` and
  `session_resume` working directory (exact canonical path; no ancestor
  inheritance). `session_resume` also refuses a saved session whose `state.cwd`
  does not match the requested canonical working directory, and re-checks trust
  for the saved directory, so a tampered or moved session file cannot start an
  agent in another untrusted directory. An untrusted directory is refused with
  an actionable message naming `cd <cwd> && hrdr --trust-always`, `--trust`, and
  `--sandbox jail`. A launch with `--sandbox jail` opens untrusted directories
  confined. No tool parameter marks a directory trusted.
- **Policy only narrows.** `read_only` and `agent` can remove capability and
  never add it; an `agent` profile's `max_steps` is capped by the service's
  configured limit. An `agent` profile requires a trusted directory. `Sandbox`,
  credentials, provider endpoints and cost caps come from hrdr config and launch
  flags only.
- **Two writers in one directory.** Only hrdr processes holding a `SessionLock`
  and live detached owners are visible. A second write-capable session in the
  same canonical `cwd` is refused with the live holder's session id (and PID
  where known) and a `session_resume` hint; a live read-only session whose saved
  snapshot records `read_only: true` does not block a writer (a missing or
  unreadable snapshot is treated as writable), read-only sessions may share a
  directory with a writer, and a same-id `session_resume` never refuses itself.
  Stale locks with a known dead owner PID are reaped by the existing PID/lease
  rule and dead PIDs are ignored; an unparseable stale lock cannot be
  ownership-checked, so it is left alone and not counted as a live holder.
- **Recursion.** `HRDR_MCP_SESSION=1` is set for every MCP session and inherited
  by detached owners, agent descendants, shells and spawned MCP servers.
  `hrdr mcp` refuses to start (non-zero exit, stderr message) when the variable
  is set to any non-empty, non-`"0"` value after trimming whitespace (empty,
  whitespace-only or `0` allows launch), and `[[mcp]]` entries whose
  command/args invoke `hrdr mcp` or `hrdr __session serve` are filtered out for
  MCP-started sessions with a startup notice.
- **No messaging side door.** MCP sessions run with `no_messaging`: the
  `session_list`/`session_message` model tools, `agent_peer_access`, sub-agent
  peer messaging and any cross-session messaging view are absent, and
  `ToolRegistry::execute` refuses any messaging tool call under the narrowing.
  The `model` is also not given a cross-session transport.
- **Background and watches.** `Narrowing.no_background` and `no_watches` are
  enforced at the `ToolRegistry::execute` gate as well as by the shell tool (and
  inherited by delegated agents): a narrowed session refuses `shell` with
  `background: true`, a watch-typed call or `repeat: true`, and refuses `agent`
  delegation entirely when `no_background` is set.
- **Fail closed asks and guardrails.** `AskPolicy::FailClosed`; a blocked
  guardrail stays a block, and an `Ask` guardrail fails closed. `session_report`
  carries the failed call's message.
- **Cost and session caps.** Per-session `--max-cost` / `max_cost` is checked
  before each model call; a capped session stops with a `max_cost` failure and
  `session_report` reports it. `mcp_max_cost_total` sums live detached owners
  and in-process sessions on `session_start`, `session_resume` (new live owner)
  and `session_send`, refusing once the total reaches the cap.
  `mcp_max_sessions` counts the same live set and refuses `session_start`/new
  live resume past the cap with a `session_close` hint; reattaching to an
  already-live owner is allowed. Both caps name the cap and current value in the
  error.
- **Credentials and logs.** Results carry session id, `provider://model`, usage,
  cost, cwd, status, report/events and policy only — never config dumps,
  environment variables, headers, keys or provider resolution details. Provider
  errors are redacted with the session's configured credentials before they
  enter the event log, `session_wait`, `session_report` or turn outcomes, and
  the MCP layer redacts configured credentials from every tool result and error
  as a second pass. All logs stay on stderr.
- **Persistence and locks.** Sessions are saved like any other hrdr session
  under the existing retention rules; task text and tool output live on disk.
  `session_close` releases the open lock, and a second live process holding the
  lock makes `session_resume` fail with the holder's identity. Detached owner
  metadata lives in the same per-user private runtime directory with owner-only
  permissions and carries the bearer token never exposed in command arguments or
  results.
- **Local IPC.** The owner endpoint only accepts the same OS user (kernel peer
  credentials on Unix, named-pipe DACL and client PID/SID check on Windows), and
  every request must carry the owner's 32-byte hex token, checked in constant
  time before deserializing into a command or acting on it. Missing or wrong
  tokens receive an authorization refusal; malformed or oversized frames fail
  closed.

## Limits

| Limit                    | Value                                                                                                                                        |
| ------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------- |
| JSON-RPC line size       | `MAX_MCP_MESSAGE_BYTES` (10 MiB)                                                                                                             |
| `session_wait` timeout   | 20,000 ms default, capped at 30,000 ms                                                                                                       |
| `session_wait` page text | about 16 KiB of JSON                                                                                                                         |
| Host event log           | per session: 32,768 streamed events or 16 MiB (`STREAMED_EVENT_CAPACITY`, `STREAMED_EVENT_MAX_BYTES`), and 1,024 turn and ask events         |
| Progress heartbeats      | on wait start, then about every 10 s                                                                                                         |
| `session_list` scope     | live detached owners and in-process sessions, plus saved sessions                                                                            |
| Owner linger window      | 60 s default (`mcp_linger_secs` / `HRDR_MCP_LINGER_SECS` / `--mcp-linger-secs`); owner fallback `--linger-secs` / `HRDR_SESSION_LINGER_SECS` |
| Live session cap         | unset by default; `mcp_max_sessions` / `HRDR_MCP_MAX_SESSIONS` / `--mcp-max-sessions` (≥ 1)                                                  |
| Live total cost cap      | unset by default; `mcp_max_cost_total` / `HRDR_MCP_MAX_COST_TOTAL` / `--mcp-max-cost-total` (finite ≥ 0)                                     |

### Client time and output limits

Fetched 2026-12-26:

| Client      | Time limits (source)                                                                                                                                                                                                                                                                | Output limits (source)                                                                                                                                                                                                                              |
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

Session ids are unique per working directory, not globally. `session_status`,
`session_send`, `session_wait`, `session_report`, `session_cancel` and
`session_close` resolve a live session by `session_id`; if two live sessions in
different working directories share the id, the call is refused with an
actionable message listing the conflicting `cwd`s rather than silently routing
to one directory.

The `session_wait` bound keeps every tool call well under the shortest
documented MCP client timeout (60 s) and under Claude Code's 25k-token output
cap, so pages do not spill to disk. A single record larger than the 16 KiB page
target is returned alone; the next cursor still advances past it.
