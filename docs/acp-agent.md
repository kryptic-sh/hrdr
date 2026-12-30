# `hrdr acp` (ACP agent server)

`hrdr acp` is an Agent Client Protocol (ACP) v1 agent over stdio. It is a thin
translator over the session seam (`SessionService` / `SessionHandle`), so every
ACP session is a saved hrdr session (`Persistence::Save`) with the same agent
loop, tools, sandbox and trust rules as the rest of hrdr. Stdout carries
newline-delimited JSON-RPC 2.0 and nothing else; diagnostics stay on stderr.

The protocol basis is ACP v1 (`agentclientprotocol.com/protocol/v1/`). The
server reports `protocolVersion: 1` and `agentInfo` `{ name: "hrdr", version }`.

## Methods

Current server scope:

| Method             | Behaviour                                                                                                                                                                                                                                                                                                                                                                        |
| ------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `initialize`       | Returns protocol version 1, `agentInfo`, the capabilities below, and `authMethods: []`.                                                                                                                                                                                                                                                                                          |
| `session/new`      | Validates an absolute `cwd` and the trust gate, starts a saved session with a fresh opaque ACP session id, and returns it. Refuses non-empty client `mcpServers` with `-32602`; ignores `systemPrompt` and `additionalDirectories`.                                                                                                                                              |
| `session/prompt`   | Converts `text` and `resource_link` content blocks into the submitted prompt, streams `session/update` (`agent_message_chunk`, `agent_thought_chunk`) incrementally with display-clean text, waits for delegated sub-agent report turns, and returns `stopReason`: `end_turn`, `cancelled`, or `max_turn_requests` (`max_steps`). A failed turn returns JSON-RPC error `-32603`. |
| `session/cancel`   | Cancels the main turn and settles the in-flight prompt response with `stopReason: "cancelled"`. Detached sub-agents are not cancelled and may still finish and deliver their reports.                                                                                                                                                                                            |
| `$/cancel_request` | Cancels the pending `session/prompt` request named by `requestId`. Unknown ids are ignored.                                                                                                                                                                                                                                                                                      |

Streamed assistant text and reasoning have hrdr's model-facing wrapper framing
(`<untrusted-content-…>`, `<verified-agent-message-…>`, `<session_lists>`)
removed before they reach ACP; the persisted transcript keeps the raw records.
`ContentBlock::Unknown` (audio, embedded resources and other unsupported blocks)
is refused with `-32602`.

## Capabilities

`initialize` advertises only the implemented capabilities:

- `loadSession: false`
- `promptCapabilities`: `image: false`, `audio: false`, `embeddedContext: false`
- `mcpCapabilities`: `http: false`, `sse: false` (hrdr-configured MCP servers
  still connect internally)
- `sessionCapabilities: {}` (ACP v1 marker objects; no session-lifecycle methods
  are advertised)
- `authMethods: []`

Image and unknown prompt blocks are refused with `-32602` while
`promptCapabilities.image` is false. `session/load`, `session/list`,
`session/close` and `session/resume` are not implemented yet.

## Trust, sandbox and refusals

- `session/new` requires an absolute, existing directory. A relative, missing or
  non-directory `cwd` is refused with `-32602`.
- Directory trust is hrdr's exact-path trust store plus the launch's `--trust` /
  `--trust-always`. An untrusted `cwd` is refused with `-32602` and a message
  naming how to trust it (`cd <dir> && hrdr --trust-always`, or
  `hrdr acp --trust-always` / `--trust` launched there, or
  `hrdr acp --sandbox jail` to open untrusted directories confined).
- A launch that is explicitly jailed or read-only opens an untrusted `cwd`
  confined (`TrustMode::Untrusted`) instead of refusing.
- Client-provided `mcpServers` are refused with `-32602`; MCP servers come from
  hrdr's own configuration, never from the client.
- ACP sessions narrow hrdr's tools to disallow detached background shell
  commands, recurring watches and cross-session messaging; sub-agent delegation
  remains available and its report turns are awaited. Sandbox policy, `max_cost`
  and credentials come from hrdr's config and flags; ACP never accepts client
  API keys or policy widening.

## Logging

All diagnostics go to stderr, including startup warnings and session-close hook
notes. Stdout is reserved for JSON-RPC frames, so an ACP client can parse every
line it receives.
