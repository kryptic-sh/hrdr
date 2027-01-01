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

| Method                                        | Behaviour                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| --------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `initialize`                                  | Returns protocol version 1, `agentInfo`, the capabilities below, and `authMethods: []`.                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `session/new`                                 | Validates an absolute `cwd` and the trust gate, starts a saved session, and returns its opaque ACP session id. Refuses non-empty client `mcpServers` with `-32602`; ignores `systemPrompt` and `additionalDirectories`.                                                                                                                                                                                                                                                                                                                         |
| `session/load`                                | Re-opens a saved session in the given `cwd` and replays its history as `session/update` notifications (`agent_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update`), without re-running any tool or model call. A tool call the transcript left open is replayed as failed. Refuses an untrusted `cwd`, a `sessionId` that belongs to another directory, a session another process holds, and non-empty client `mcpServers` with `-32602`.                                                                                    |
| `session/resume`                              | Re-opens a saved session exactly as `session/load` does, and sends no replay updates.                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `session/list`                                | Lists the sessions hrdr can see (live and saved), newest first, optionally filtered by an absolute `cwd`. Pages carry an opaque `cursor` / `nextCursor`; a listing is not a session start, so an untrusted `cwd` is listed like any other directory. A relative or unresolvable `cwd` filter, and a malformed cursor, are refused with `-32602`.                                                                                                                                                                                                |
| `session/close`                               | Cancels an active turn, saves, releases the session's lock and returns `{}`. Idempotent: closing an id this process holds no session for also returns `{}`. A missing `sessionId` is refused with `-32602`.                                                                                                                                                                                                                                                                                                                                     |
| `session/prompt`                              | Converts `text`, `resource_link` and `image` content blocks into the submitted prompt, streams `session/update` (`agent_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update`, `plan`, `usage_update`) incrementally with display-clean text, waits for delegated sub-agent report turns, and returns `stopReason`: `end_turn`, `cancelled`, or `max_turn_requests` (`max_steps`). A failed turn returns JSON-RPC error `-32603`; a turn that hits `max_cost` returns `-32900` with `spent_usd` and `cap_usd` in `error.data`. |
| `session/cancel`                              | Cancels the main turn and settles the in-flight prompt response with `stopReason: "cancelled"`. Detached sub-agents are not cancelled and may still finish and deliver their reports.                                                                                                                                                                                                                                                                                                                                                           |
| `$/cancel_request`                            | Cancels the pending `session/prompt` request named by `requestId`. Unknown ids are ignored.                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `session/request_permission` (agent → client) | Sent for a guardrail `Ask` on a shell command: options `reject_once` (`Deny`) and `allow_once` (`Allow once`), never `allow_always`. A selected `allow_once` approves that one command; `reject_once`, a cancelled outcome, an error reply or no reply leaves the command blocked. An ask of any other kind fails closed without a request (a queued question goes through `elicitation/create`).                                                                                                                                               |
| `elicitation/create` (agent → client)         | Sent for a queued `ask` question, and only when the client advertised `elicitation.form`: a `form` elicitation whose one required single-select field (`answer`) offers the question's options. An accepted option answers the question with that option; any other reply — decline, cancel, an error, a value outside the options — leaves it dismissed. A client without the capability is sent no request and the question is dismissed.                                                                                                     |

Streamed assistant text and reasoning have hrdr's model-facing wrapper framing
(`<untrusted-content-…>`, `<verified-agent-message-…>`, `<session_lists>`)
removed before they reach ACP; the persisted transcript keeps the raw records.
`ContentBlock::Unknown` (audio, embedded resources and other unsupported blocks)
is refused with `-32602`.

## Session ids

An ACP session id is opaque, stable across reconnects and processes, and bound
to both the session's working directory and its hrdr session id, since hrdr
session ids are unique only within their directory. `session/new`,
`session/list` and `session/load` therefore hand a client an id a later
`hrdr acp` process resolves back to the same saved session. The id is a
deterministic encoding, not a token the server authenticates: `session/load` and
`session/resume` decode it and require the directory it is bound to to equal the
request's `cwd`, and a well-formed id naming a session the store does not hold
is refused as an unknown session.

A client-driven session is a `Persistence::Save` session, so it can be resumed
later from a process of hrdr's own (`hrdr mcp`, another `hrdr acp`, the TUI)
with its model, agent profile, sandbox mode and working directory, and a session
started by `hrdr mcp` loads here and replays its history.

## Streamed updates

- `tool_call` is sent for each started hrdr tool call, keyed by the hrdr tool
  call id: `title` is the shell description (or `shell: <command>`), otherwise
  the tool name and its display headline; `kind` maps hrdr tool names onto ACP
  kinds (`read`, `edit`, `execute`, `search`, `fetch`, `other`); `status` starts
  `in_progress`; `rawInput` is the recorded arguments (parsed JSON, or the raw
  string when it is not JSON); `locations` are the absolute file paths the read,
  edit and search tools name.
- `tool_call_update` carries a tool call's output chunks as accumulated,
  display-clean text in `content` (the collection is replaced, never appended),
  and its end as status `completed` or `failed` with the display-clean result
  text. A tool call still open when a turn ends is settled as `failed`.
- `plan` replaces the plan from the main agent's todo list on every
  `TodoUpdated` event; entries keep the todo's content and status with priority
  `medium`, using only ACP's `pending`, `in_progress` and `completed` statuses.
  A `cancelled` todo is left out of the plan: ACP has no cancelled status and
  neither `pending` nor `completed` would be true of it.
- `usage_update` follows each main-agent model call: `used` is that call's
  prompt tokens, `size` the model's configured context window (sent only once it
  is known), and `cost` the session's spend in USD when it is a complete,
  non-zero figure (a partial cost is a floor, so it is omitted).
- `notice` carries hrdr's typed notice records and nothing else, and reaches
  only a client that advertised `session.notices`. An error notice (hrdr's
  shared `[error] ` prefix) is severity `error` with the marker removed; any
  other is `info`; a retry the agent is waiting out is `warning`. The notice's
  first line is the title and any following text its description, since ACP
  requires a non-empty title. Nothing is fabricated from assistant text, and
  `session/load` replays no notices: ACP notices are live events, not history.
- Each delegated sub-agent becomes an ACP child session for a client that
  advertised `subagents`, announced on the parent by a `subagent_update` before
  any update on the child. The child's session id is its parent's ACP session id
  and hrdr's durable sub-agent id (`<parent>.<NNN-slug>`, never the ephemeral
  `task#N`): a sub-agent id is unique only within its parent session, and one
  connection can hold several sessions. Its title is that id's slug read as
  words, and its state is `running`. hrdr grants the client no child mutations,
  so no `capabilities` are advertised, and the seam carries neither the child's
  description nor its own working directory, so both are left unset (the child
  inherits the parent's `cwd`). The child's own records stream as
  `session/update`s on the child session id: text, thoughts, tool calls, plans
  and notices. A child turn the host ends mid-tool (a refused launch or an
  abandoned run) has its open tool calls settled as `failed` and its held text
  flushed, as a main turn's are. Updates stream only while a `session/prompt` is
  in flight: the prompt loop starts reading at the session's event head when it
  begins, so a detached child's records stream only during a prompt that is in
  flight, and what it emitted between prompts is skipped. Without the capability
  no child is announced and the parent's `task` tool call carries progress and
  result only.
- No `compaction_update` is ever sent: hrdr's seam carries no typed compaction
  data, only free-form notice text, which is never turned into a typed
  compaction. The `session.compaction` capability therefore has nothing to gate
  yet, and compaction's own notices reach a client as `notice` updates like any
  other notice.

## Permissions and refusals

Guardrail `Ask` rules (the destructive-git approvals) reach the client as
`session/request_permission` requests tied to the running tool call, carrying
only `reject_once` and `allow_once` options. Nothing is ever offered as
`allow_always`: each approval covers the one command, and the host's guardrail
policy is never relaxed. A hard `Block` guardrail fails with no permission
request at all, and an ask of any other kind fails closed.

A queued `ask` question reaches a client that advertised `elicitation.form` as
an `elicitation/create` form: one required single-select field (`answer`)
listing the question's options. Accepting one of them delivers that option to
the asking agent as the answer to `question#N`. A decline, a cancel, an error
reply and an answer that is not one of the offered options all leave the
question dismissed, so the agent is never told the user chose something they did
not; a client that never answers leaves the question unanswered until the
session closes. A client that did not advertise form elicitation is sent no
request at all; the question is dismissed at once. Unlike a permission offer, a
question's elicitation is not tied to the prompt turn that raised it: the
question stays pending past the turn, so the answer arrives whenever the user
gives it, often after that turn has ended, and still reaches the asking agent as
a message.

A sub-agent's guardrail ask names itself (`Approve sub-agent shell command`) and
uses its own ask id for `toolCallId`, never the parent's open tool call. An ask
raised while no `session/prompt` is in flight — a detached sub-agent still
running after its prompt was cancelled or failed — is answered cancelled with no
permission request, so the tool never waits on a client that is not listening. A
blocking ask still pending when a `session/prompt` starts is answered cancelled
the same way: it belongs to no turn of that prompt, and the prompt loop reads
only the events that follow its start. A queued question is left pending and
stays answerable.

The tool gate refuses detached background shell commands and recurring watches
with a clear tool error, and cross-session messaging tools are not registered in
an ACP session at all. The client cannot set policy, model, credentials or cost:
those come from hrdr's config and launch flags.

## Capabilities

`initialize` advertises only the implemented capabilities:

- `loadSession: true`
- `promptCapabilities`: `image: true`, `audio: false`, `embeddedContext: false`
- `mcpCapabilities`: `http: false`, `sse: false` (hrdr-configured MCP servers
  still connect internally)
- `sessionCapabilities`: `list`, `close`, `resume` (ACP v1 marker objects);
  `delete`, `options`, `title`, `additionalDirectories` and `systemPrompt` stay
  unadvertised
- `authMethods: []`

Image prompt blocks are decoded into attachments on the submitted prompt; audio,
embedded resources and `ContentBlock::Unknown` are refused with `-32602`. A
client's `_meta` and `configId` fields are ignored: they change no session
policy, model or configuration.

The client's own `clientCapabilities` from `initialize` decide what the server
sends it; nothing unadvertised is sent. Each flag is read leniently: `true`, a
string reading `true` (any case), and any object or array (ACP v1's marker form)
advertise the capability, while `false`, a number, `null` and an absent field
read as not advertised. A nested capabilities object that is absent, `null` or
unparseable contributes none of its fields:

- `subagents`: child sessions, `subagent_update` and child `session/update`s
- `session.notices`: `notice` updates
- `elicitation.form`: `elicitation/create` for a queued question

## Trust, sandbox and refusals

- `session/new`, `session/load`, `session/resume` and `session/list` require an
  absolute, existing directory. A relative, missing or non-directory `cwd` is
  refused with `-32602`.
- Directory trust is hrdr's exact-path trust store plus the launch's `--trust` /
  `--trust-always`. An untrusted `cwd` is refused with `-32602` and a message
  naming how to trust it (`cd <dir> && hrdr --trust-always`, or
  `hrdr acp --trust-always` / `--trust` launched there, or
  `hrdr acp --sandbox jail` to open untrusted directories confined). A
  `session/list` filter opens no session, so it lists an untrusted directory
  like any other.
- A launch that is explicitly jailed or read-only opens an untrusted `cwd`
  confined (`TrustMode::Untrusted`) instead of refusing.
- Client-provided `mcpServers` are refused with `-32602`; MCP servers come from
  hrdr's own configuration, never from the client.
- `session/load` and `session/resume` re-check trust and re-apply a saved agent
  profile and read-only posture only where they narrow the launching config, so
  no load can widen what another frontend started a session with.
- ACP sessions narrow hrdr's tools to disallow detached background shell
  commands, recurring watches and cross-session messaging; sub-agent delegation
  remains available and its report turns are awaited. Sandbox policy, `max_cost`
  and credentials come from hrdr's config and flags; ACP never accepts client
  API keys or policy widening.

## Logging

All diagnostics go to stderr, including startup warnings and session-close hook
notes. Stdout is reserved for JSON-RPC frames, so an ACP client can parse every
line it receives.
