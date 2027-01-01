# Remote control and the hub

Using and deploying hrdr hub for browser remote control.

## Remote control (`hrdr hub`)

Run `hrdr hub` on an always-on machine to view and control live `hrdr` sessions
across all of your machines from a single desktop or mobile browser. `hrdr hub`
serves both the HTTP/1.1 + SSE API (`/api/sessions`,
`/api/sessions/:hub_session_id/stream`, `prompt`, `cancel`, `ask`) and an
embedded, zero-CDN Web / Mobile PWA at `/` and `/manifest.webmanifest`. Each
`/api/sessions` entry carries a collision-free `hub_session_id` (`hs_<64 hex>`)
derived from the node's authenticated Noise fingerprint and its local session
slug, alongside the node-local `session_id` and the node's `node_fingerprint`;
callers address every route by `hub_session_id` (read it from `/api/sessions`),
and node-local `session_id` values are not accepted as route identifiers.

Each `hrdr` session connects **outbound** to the hub over TCP + mutual Noise IK
with a pinned hub `InstallKey` configured under `[hub]` in `config.toml`. On
startup `hrdr hub` prints a `[hub]` block with `addr` set to the advertised
address (a concrete `host:port`, or the `<hub-host-or-ip>:<port>` placeholder on
an unspecified bind with no advertise address), `public_key`,
`noise_public_key`, and `fingerprint`; paste it into `config.toml` on each node,
filling in the placeholder if one is printed. The node verifies Ed25519
signatures on every inbound `Origin::User` command. Enable per session with
`/remote-control [on|off|status]` or `--remote-control` (or
`auto_connect = true` under `[hub]`).

The advertised node address comes from `--advertise-addr <HOST[:PORT]>` (or
`$HRDR_HUB_ADVERTISE_ADDR`, or `[hub] advertise_addr` in `config.toml`), where
the port defaults to the bound node listener port (handy with
`--node-listen-addr ...:0`). When `--advertise-addr` is omitted, a concrete
bound address is advertised as-is, a loopback bind prints a note that only local
nodes can reach it, and an unspecified bind (`0.0.0.0` or `::`) prints a
`<hub-host-or-ip>:<port>` placeholder plus a warning to pass
`--advertise-addr <HOST[:PORT]>`, set `$HRDR_HUB_ADVERTISE_ADDR` or set
`[hub] advertise_addr` (for example a Tailscale MagicDNS name). The startup
summary lists the bound node and HTTP/SSE addresses, the advertised address, the
HTTP auth mode, and the pinned allowed-node count. Flags outrank `HRDR_HUB_*`
environment variables, which outrank the `[hub]` table, which outranks the
built-in defaults
([configuration.md](configuration.md#hub-server-configuration)).

Node authentication is **fail-closed**: the hub refuses every Noise IK node
handshake unless the node's Noise static-key fingerprint is allowed. On each
node run `hrdr hub --print-node` to print its install public key, Noise public
key, Noise fingerprint, and an example `hrdr hub --allow-node <fingerprint>`
command (only public keys are printed). Pass `--allow-node <KEY|FINGERPRINT>`
(repeatable; base64 Noise key or `sha256:<hex>`) to make it the complete
allowlist, or omit it to allow paired `[[peers]]` entries whose Ed25519 and
Noise public keys both decode. The `hrdr hub` CLI refuses to start when the
final allowlist is empty (the library `HubServer` may still start for HTTP-only
use, rejecting every node handshake).

Bearer HTTP auth is loopback-only by default: a bearer-mode `hrdr hub` with a
non-loopback `--http-listen-addr` (alias `--http-listen`) address is refused
unless you explicitly pass `--allow-insecure-http` (or set
`[hub] allow_insecure_http = true`). Prefer a loopback listener behind a TLS
reverse proxy. If you do pass `--allow-insecure-http`, the server prints a
warning because the bearer token and API travel in cleartext; the token is
shell-equivalent local control of connected sessions (it can drive prompts and
shell escapes), and configured tokens must not be leaked or committed. Without
Tailscale auth, the bearer token comes from `--token` or `--token-file <PATH>`
(mutually exclusive), else `$HRDR_HUB_TOKEN`, else the file named by
`[hub] token_file` (overridden by the flag `--token-file`), otherwise a random
32-byte hex token is generated for the run and printed once at startup (it is
never persisted; set `HRDR_HUB_TOKEN`, name a `token_file`, or supply `--token`
to keep it across restarts). A bearer token is never a config key. `--token`
trims outer whitespace, rejects empty values and internal whitespace or control
characters, and prints a warning because the value is exposed in process
listings and shell history; prefer `--token-file` or `HRDR_HUB_TOKEN`. An
explicit empty or whitespace-only `--token` is an error rather than falling back
to `$HRDR_HUB_TOKEN` or a generated token. `--token-file` trims outer
whitespace, rejects an empty path or empty file and internal whitespace or
control characters, conflicts with `--token` and `--tailscale-auth`, and warns
on Unix when group or other permission bits are set so other users could read
the token; keep it owner-only (mode `0600`). `[hub] token_file` is read the same
way, is overridden by `--token`/`--token-file`/`$HRDR_HUB_TOKEN`, and conflicts
with tailscale auth. `$HRDR_HUB_TOKEN` trims outer whitespace, treats an empty
value as unset, and rejects internal whitespace or control characters. Startup
summaries and warnings name only the token source, never the configured token
value.

Tailscale header auth is loopback-only and requires an explicit user policy:
`--tailscale-auth` (or `[hub] tailscale_auth = true`) must be paired with
`--tailscale-user <LOGIN>` (or `[hub] tailscale_user`; exact login match) or
`--allow-any-tailscale-user` (or `[hub] allow_any_tailscale_user = true`).
`--no-tailscale-auth` turns the mode off for one run and makes a configured
login or any-user setting inert. Place it behind trusted `tailscale serve` or a
local proxy bound to loopback: local processes can forge `Tailscale-User-Login`,
and `--allow-any-tailscale-user` lets every login on your tailnet control
sessions. The hub prints a warning explaining this at startup.

All HTTP/SSE and API auth uses the `Authorization: Bearer <token>` header (or
`Tailscale-User-Login` in Tailscale mode). Query-string token auth (`?token=`)
is refused with `400 Bad Request` on `/api/...` routes and must not be used; the
embedded PWA streams SSE with a header-authenticated `fetch` request so the
token stays out of URLs.

Every hub HTTP response — API JSON, static and PWA assets, errors and the SSE
stream head — carries `X-Hrdr-Version` with the hub's build identity (crate
version plus build commit, e.g. `0.39.0+4f2a1c9`); the PWA compares it against
the first build the hub reported to the tab and shows a reload banner when it
changes (`Noticing a new hub build` in [docs/hub.md](hub.md#pwa-stack)).

`GET /api/auth` is public, unauthenticated mode metadata: it returns only
`{"mode":"bearer"}` or `{"mode":"tailscale"}` with `Cache-Control: no-store` and
`X-Content-Type-Options: nosniff`, and never exposes the bearer token or allowed
Tailscale user. The PWA fetches it before loading sessions: bearer mode shows
the token form and a local Sign out button (which clears the `hrdr_hub_token`
cookie and the legacy `sessionStorage` key — it cannot revoke hub-side or
Tailscale identity), while Tailscale mode on a 401 shows no bearer form or fake
sign-out and offers Retry with instructions to use `tailscale serve` or a
trusted local proxy and sign out through Tailscale. Session headers are built by
a pure helper that only sends `Authorization: Bearer` in bearer mode with a
non-empty token.

The web manifest advertises `/icon-192.png` and `/icon-512.png` (`any maskable`
PNG icons served unauthenticated with `Cache-Control: no-cache` and `nosniff`),
and the built Svelte 5 PWA shell links `/icon-192.png` as favicon and
`/icon-180.png` (`sizes="180x180"`) as apple-touch-icon; `hrdr-agent` serves
that third icon the same way. The PWA source and build tooling live under
`crates/hrdr-agent/web/hub/` (Vite + Svelte 5 + npm); its deterministic `dist/`
output is checked in and embedded at compile time by `hrdr-agent`'s
`build.rs`/`server/pwa.rs` (no runtime filesystem reads, no CDN). The built
hashed JS/CSS/WASM bundles are served under `/assets/*` with
`Cache-Control: public, max-age=31536000, immutable` and `nosniff`, while `/`,
`/index.html`, `/manifest.webmanifest`, the icons and `/sw.js` stay `no-cache`.
The embedded `/sw.js` service worker is served unauthenticated as
`text/javascript; charset=utf-8` with `Cache-Control: no-cache`, `nosniff`, and
`Service-Worker-Allowed: /`; the PWA registers it with scope `/` and
`updateViaCache: "none"` on secure contexts (HTTPS or localhost), and a failed
registration is logged without blocking boot. The worker precaches the versioned
static shell (`/`, `/index.html`, `/manifest.webmanifest`, the three icons, and
every hashed `/assets/*` JS/CSS/WASM file) in `hrdr-hub-shell-v3`, cleans up old
`hrdr-hub-shell-*` caches, and serves allowed shell requests network-first with
an offline cache fallback. It strips query strings from cache keys, caches only
successful same-origin basic non-opaque responses (never 401/404/5xx/opaque),
and bypasses `/api/*`, `/sw.js`, SSE, POST, cross-origin, and any request
carrying `Authorization` or `Tailscale-User-Login` headers. The PWA CSP is
`default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; connect-src 'self'; img-src 'self'; manifest-src 'self'; worker-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'`
(no inline script/style, zero external origins; `'wasm-unsafe-eval'` allows only
WebAssembly compilation, for the shared transcript core).

Hub protocol v7: nodes and hubs speak `HUB_PROTOCOL_VERSION = 7`, the Noise IK
prologue `hrdr-hub-v7`, and the Ed25519 command signing domain
`hrdr-hub-command-v7`; nodes and hubs of every older version, v6 builds from
main included, are incompatible and are refused at the handshake. v7 differs
from v6 in one event: `HubEvent::AskQueue` states the session's open ask queue
(`asks: Vec<HubOpenAsk>`) — each open question's `request_id`, its `question`
(bounded by `HUB_EVENT_OPEN_ASK_QUESTION_MAX_BYTES`) and its `options` (at most
`HUB_EVENT_OPTIONS_MAX` of `HUB_EVENT_OPEN_ASK_OPTION_MAX_BYTES` each), with at
most `HUB_EVENT_OPEN_ASKS_MAX` of them, bounded like every other event field
(`bound_hub_event`) so the widest queue stays under `HUB_EVENT_MAX_BYTES`. It is
a whole-queue snapshot, sent when the queue changes and when the link comes up,
and omitted from the JSON when empty, which drains the page's queue view. A
`HubCommand::AskReply` now names any open ask by that `request_id` rather than
only the page's front. A field cannot be added within a version:
`deny_unknown_fields` makes an unread field a decode error, and the node's
reader would drop the whole link over it, so a bump makes a mismatched pair
refuse each other at the handshake instead. What the page draws from the queue
is [hub.md](hub.md#pwa-stack).

v6 added the queued prompts: `HubEvent::StatusUpdate` also states what is queued
behind the session's running turn (`queued: Vec<HubQueuedPrompt>`) — each
prompt's display `text`, bounded by `HUB_EVENT_QUEUED_PROMPT_MAX_BYTES`, and its
`origin` (`user`, `orchestrator`, `peer`, `tool` or `system`), with at most
`HUB_EVENT_QUEUED_PROMPTS_MAX` of them. It is a whole-queue snapshot carried
beside `detail` and omitted from the JSON when empty.

Each node handle uploads events with a random `producer_epoch` and a `seq`
starting at `1`, and the hub deduplicates replayed `(producer_epoch, seq)`
uploads, detects producer gaps (inserting a hub `Notice`
`"N event(s) did not reach the hub"` before the accepted event), and assigns
each accepted event its own contiguous per-session log `seq` (starting at `1`)
and random 32-hex `stream_epoch`. The hub keeps bounded producer epoch cursors
per session so a reconnecting node reusing an old epoch/seq cannot reset the
stream. v5's commands are unchanged in v7: `prompt`, `cancel` and `ask_reply`,
with no `steer`.

Protocol v4 adds minimal view-only child (sub-agent) sessions. Nodes send
`HubFrame::ChildRegister(HubChildRegistration)` (`child_id`, `label`,
`provider`, `model`, `run_state`; a child whose run has finished reports
`run_state: "finished"`), `HubFrame::ChildRetire { child_id }`, and
`HubFrame::ChildSyncComplete` after a connection's first child retire/register
sync pass (even when empty); child ids are bounded ASCII tokens (`1..=128`
bytes, alphanumeric/`-`/`_`, never a path), labels up to `1 KiB`, provider/model
up to `256` bytes each, and at most `32` children per parent
(`HUB_MAX_CHILDREN_PER_SESSION`). Invalid or over-cap registrations are ignored
with a warning, re-registering an existing child id under the same parent
updates it idempotently, and child IDs are derived
(`derive_child_hub_session_id`, `hc_<64 lowercase hex>`) from the node
fingerprint, parent local session id and child id. Child records inherit the
parent's `session_name`, `machine` and `cwd` (never exposing a child path) and
advertise `capabilities: { live_stream: true, interrupt: false, ask: false }`
with no command channel. Child summaries in `/api/sessions` add optional
`parent_hub_session_id` and `child_label` fields (parent summaries omit them); a
child detached from its parent connection reports `run_state: "offline"`,
finished or not, until the parent re-registers it. Each child record has its own
random `stream_epoch`, contiguous `seq`, replay ring (capped at
`HUB_CHILD_REPLAY_CAPACITY = 200` events and
`HUB_CHILD_REPLAY_MAX_BYTES = 1 MiB`, or the hub config if smaller) and SSE
stream at `/api/sessions/:hub_session_id/stream`; child and parent/sibling
transcripts and streams stay isolated.

Child events use `HubEventUpload.child_id = Some(child_id)` while carrying the
parent's `session_id`, producer epoch and sequence stream: parent and child
uploads share the parent record's producer cursor for dedupe, gap detection and
reconnect replay. `HubEventEnvelope.session_id` is the child id for child
records. `HubEvent` also gains bounded `UserMessage { text }`. A parent
heartbeat propagates `last_seen_ts` to its children. Parent takeover or
reconnect preserves prior child records detached/offline until `register_child`
reattaches them, keeping each child's `stream_epoch`, replay ring, `next_seq`
and `events_tx` so a resumed SSE cursor continues without a Reset; detached
children are protected from reclaim until the client sends `ChildSyncComplete`
after its first child sync pass on the connection (even with no children), after
which unattached children are cleaned up (any remaining unclaimed detached
children are reclaimed before rejecting a new child over
`HUB_MAX_CHILDREN_PER_SESSION` and dropped when the parent goes offline).
Same-connection switch-away/reactivation still drops prior children, parent
metadata updates propagate inherited `session_name`/`machine`/`cwd` to live
children, and parent disconnect/session switch mark attached children offline;
offline eviction removes children with their parent and counts only parent
records. A skipped-sequence `Notice` lands in the target record's stream;
unknown, retired or stale-connection child uploads are validated uploads that
consume the shared parent producer sequence without storing an event or creating
a false gap notice, while their skipped sequences still put their `Notice` on
the parent stream. `/api/sessions` updates accordingly. HTTP command routes
(`prompt`, `cancel`, `ask`) reject child hub ids with `403 Forbidden`
`"child sessions are view-only"` before capability/offline checks, and parent
routes are unchanged. Clients expose `HubClient::start_with_children` to
atomically preload initial child sessions before the client task spawns (so
retained children join the first sync batch before `ChildSyncComplete`; a
post-start `HubClientHandle::register_child` is a live update), plus
`HubClientHandle::retire_child` and `send_child_event`; registrations/retires
are ordered around `Register` and before replayed events on every reconnect,
cleared on session switch, child events require a currently registered child,
and child events share the bounded outbox.

Hub events are bounded and truncated client-side before enqueue and again by the
hub: primary text fields (`text`, `args`, `chunk`, `result`, `message`,
`question`, `detail`, `error`) cap at `16 KiB`, short fields (tool `id`/`name`,
ask `request_id`) at `128 bytes`, ask `options` at `8` entries of `1 KiB` each,
an `AskQueue` at `8` open asks (`HUB_EVENT_OPEN_ASKS_MAX`) whose questions cap
at `2 KiB` and options at `8` of `256 bytes` each so a full queue fits one
event, and a serialized event stays under `256 KiB` even with JSON
control-character escaping. Truncated strings end with the visible marker
`…[truncated]`, counted inside the field's byte cap, and the event carries
`truncated: true`. Registration and upload metadata are also bounded and
validated: `session_id` 256 bytes, `session_name`/`machine` 1 KiB, `cwd` 4 KiB,
`provider`/`model` 256 bytes, `producer_epoch` a bounded token up to 128 bytes
(generated as 32 lowercase hex), and producer `seq` in
`1..=HUB_PRODUCER_SEQ_MAX`. Invalid or over-cap registrations are rejected with
a hub `RegisterRejected { reason }` frame (drained before closing the link) so
the client reconnects with normal backoff and surfaces the reason in
`Reconnecting` instead of overwriting a record; the initial successful
registration receives `RegisterAccepted` under the session-registration lock
before the session becomes command-dispatchable, and the client reports
`Connected` and resets its reconnect attempt and backoff only after that
acknowledgement (consecutive rejections keep growing the delay). The client
reader runs before any retained outbox flush, so a rejection is still reported
when the outbox is non-empty. Connected session records are never evicted to
admit another session. Invalid uploads are ignored without touching producer
cursors.

Each node handle keeps a bounded outbox of recent uploads (up to `256` events
and `4 MiB` of serialized events) that also serves as its reconnect replay
window: the oldest events are evicted first and counted in `HubClientMetrics`,
live events are flushed while connected, and every retained event is replayed on
reconnect where the hub deduplicates by `(producer_epoch, seq)`. Events queued
during reconnect backoff remain in the bounded outbox and are delivered after
the next connection. A local serialization or frame-size error skips and removes
only that poison event (`poison_skipped`) so later events still arrive, while
I/O and timeout errors reconnect. Inbound verified commands use a `32`-slot
bounded channel; a full queue sends `"session command queue is full"` instead of
buffering without bound. Command acknowledgements, including that queue-full
failure, go through a `64`-slot bounded ack queue; if it is full the ack is
dropped and the hub's command-ack timeout applies. `HubClientHandle::metrics()`
exposes queued/dropped/truncated/poison-skipped/reconnect counters and current
outbox events/bytes.

Node liveness uses application heartbeats every `15` seconds
(`HUB_HEARTBEAT_INTERVAL`) and a per-frame read idle timeout on the hub that
defaults to `45` seconds (`DEFAULT_HUB_NODE_IDLE_TIMEOUT`, configurable via
`HubServerConfig::node_idle_timeout`, which must be greater than zero).
Heartbeats or any other node frame reset the idle deadline; exceeding it marks
the session offline and fails pending command acknowledgements. The hub's node
writer task signals write failure to the read loop so a dead link breaks
promptly instead of waiting for the full idle timeout. Commands to an offline
session return `409`; a pending acknowledgement whose node disconnects fails as
`409`, while a live node that does not acknowledge within
`HUB_COMMAND_ACK_TIMEOUT` (`10` seconds) returns `504`. OS TCP keepalive tuning
is omitted (no new dependency; the application heartbeat plus idle timeout is
the liveness mechanism).

Hub server memory, session, and command paths are bounded. The server retains at
most `256` connected sessions (`DEFAULT_HUB_MAX_CONNECTED_SESSIONS`,
`HubServerConfig::max_connected_sessions`; a new or reconnecting session past
the cap is rejected with `RegisterRejected` and connected records are never
evicted), plus at most `128` offline records evicted oldest-first. Each
session's SSE replay ring is memory-only and capped at `500` events and `8 MiB`
of serialized bytes by default (`DEFAULT_HUB_REPLAY_CAPACITY`,
`DEFAULT_HUB_REPLAY_MAX_BYTES`, `HubServerConfig::replay_capacity` /
`replay_max_bytes`): events are serialized once and the cached JSON is shared by
replay and every SSE subscriber, oldest events are evicted on either cap, and a
single event larger than the byte cap is not retained. A node connection's
outbound command queue holds `32` commands (`HUB_NODE_COMMAND_QUEUE_CAPACITY`);
a full queue returns HTTP `503` `"session command queue full"`, and a closed or
offline session returns `409`. At most `256` command acknowledgements may be
pending (`HUB_MAX_PENDING_ACKS`); another command returns HTTP `503`
`"too many pending commands"`, and failed sends clean up their pending entry.
Config validation in `HubServer::start` rejects `replay_capacity == 0`,
`max_connected_sessions == 0`, and `replay_max_bytes < HUB_EVENT_MAX_BYTES`
before binding. `HubServerHandle::metrics()` exposes server counters
(`events_accepted`, `events_duplicate`, `events_truncated`,
`events_missing_from_producer`, `replay_evicted`, `sse_gap_notices`,
`sse_reset_notices`, `node_idle_timeouts`, `registrations_rejected`,
`command_queue_rejections`, `pending_ack_rejections`, `durable_writes_dropped`);
the unauthenticated `/api/health` remains only `{"ok": true}` and does not
expose them.

SSE message events carry `id: <stream_epoch>:<seq>` and `event: message`.
Clients reconnect with a `Last-Event-ID` header to catch up: the hub replays
only events newer than the cursor when it is still in the replay ring, sends an
`event: hrdr-control` `Gap` (no `id`) with the exact `from_seq`/`to_seq` range
followed by the retained newer events when the prefix was evicted, and sends a
`Reset` control followed by a full replay when the epoch differs or the cursor
is ahead of the log. A missing or syntactically invalid cursor does a full
replay; duplicate or empty/oversized `Last-Event-ID` headers are rejected with
`400`. Both replay writes and live broadcasts are bounded by a write/flush
timeout, and a broadcast `Lagged` receiver recovers through the same replay ring
with retained events, `Gap`, or `Reset`. The embedded PWA stores the per-session
`streamEpoch`/`lastSeq`/`lastEventId` cursor, resets it on session switch or
transcript reset, sends `Last-Event-ID` on reconnect, deduplicates on
`(stream_epoch, seq)`, and renders visible gap/reset notices while continuing to
consume replay. A `Reset` is also a transcript boundary: the page drops the
transcript it folded from the old stream and folds the hub's replay in again
through the shared core, so the restart repeats nothing
([hub](hub.md#stream-replay)).

The PWA preserves the selected session across polling: an offline selected
session stops its stream, shows an `Offline` badge with a persistent notice, and
keeps both the transcript and the `Last-Event-ID` cursor so it resumes on the
same session when the session reconnects. Selection falls back only when the
selected session disappears from `/api/sessions` (first online session, else
first session, else none), which resets the transcript/cursor and clears stale
selection state; watching a session transition to offline updates the header and
list immediately and disables prompt/send, hiding Cancel even for a stale
`running` state. Stream HTTP 401 refreshes `/api/auth` and opens the
mode-appropriate auth UI; 404 and other fatal 4xx responses (except 408/429)
stop retrying, while 408/429/5xx/network failures keep bounded backoff with the
stable-live reset unchanged. Browser `offline` stops the stream and shows an
offline notice; `online` refreshes sessions so the selection restarts with its
cursor, and polling does not restart a stream while `navigator.onLine` is false.
Prompt and cancel are rejected locally with a toast while the selected session
is offline (server-side handling is unchanged). The session list is polled every
4 seconds (`/api/sessions`); there is no push stream for the list, and an
offline cold selection has no history until the hub reconnects.

Hub replay is **memory-only**: the hub retains the most recent `500` events and
at most `8 MiB` of cached serialized JSON per session in its replay ring
(evicting oldest events on either cap; a single event over the byte cap is not
retained), and nodes keep a bounded `256`-event / `4 MiB` outbox for reconnect
replay. The hub also writes each node session's record and transcript under its
state directory ([hub.md](hub.md#durable-store)), but no history endpoint serves
them yet, and a hub restart starts a new `stream_epoch` that resets clients with
a full replay.

Remote command semantics:

- **`POST .../prompt`** (body `{ "text": … }`, no other field) routes through
  the same input path as a local Enter: slash commands and `!command` shell
  escapes run, a message to an idle session starts a turn, and a message to a
  running one is queued and reaches the model at the turn's next round boundary
  (after the current response and its tool round), or starts the next turn if
  that response ends it. It never consumes or edits the local composer draft,
  pending attachments, or history; recognized slash commands run their normal
  local behavior, hub-originated composer-mutating commands such as `/paste` are
  rejected, and command paths that launch turns (including `/acp` and quit/new
  commands) use the non-consuming path. A malformed or empty request body
  returns `400`. Session rejections (a busy or invalid slash command such as
  `/init` during a turn or invalid `/cwd`/`/temp`, unknown slash command,
  refused `!command`, full mailbox, rejected composer-editing slash command,
  etc.) acknowledge failure and return `409` with an error JSON body, so `200`
  means the session accepted and handled the command. A `!command`'s output is
  not sent to the hub: it stands in the terminal's transcript and reaches the
  model with the next message.
- **`POST .../cancel`** stops the active model turn and any running user
  `!command`, discards queued prompts without restoring them into the local
  composer, lets go of a failed turn that waits to be tried again, and emits a
  transcript summary plus a hub `Notice`. An idle cancel is an `ok` no-op only
  when nothing is active, queued, or awaiting delivery and no failed turn waits;
  a finished `!command` whose output was still undelivered is discarded and
  reported.
- **`POST .../ask/:request_id`** answers an open `ask` prompt — any question in
  the open queue, not only the one the TUI page shows. Send
  `{"option": <0-based index>}`, `{"chat_about_it": true}`, or neither to
  cancel; sending both `option` and `chat_about_it: true` returns `400`.
  Guardrail approvals arrive as ordinary ask prompts with options
  `["Deny", "Allow once"]`, or `["Deny", "Allow every run"]` for a repeating
  watch, and are answered through this same route, not a separate approval
  endpoint. The TUI matches the request id against the open queue, checks option
  bounds, and enforces the not-both rule before changing state; invalid replies
  leave the queue untouched and acknowledge failure.
- **Acknowledgements and capabilities:** a command acknowledgement means the
  session accepted and handled the command (or its local UI action, for
  recognized slash commands); a failed ack becomes `409` with the error message.
  Commands to an offline session return `409`, and a pending acknowledgement
  whose node disconnects before answering fails as `409`; a live node that does
  not acknowledge within `HUB_COMMAND_ACK_TIMEOUT` (`10` seconds) returns `504`.
  The hub enforces advertised capabilities before signing or dispatching:
  `cancel` requires `interrupt`, and ask replies require `ask`; `prompt` is
  baseline. Missing capabilities return `409` and send no command.
- **Token warning:** the bearer token (and Tailscale identity) is
  shell-equivalent local control of connected sessions — remote `prompt` routes
  slash commands and `!command` shell escapes exactly like local input. Keep
  configured tokens out of logs, URLs, process listings, and commits: prefer
  `--token-file` or `$HRDR_HUB_TOKEN` over `--token`, keep a loopback listener
  behind a TLS reverse proxy, and remember that a generated token is printed
  only once at startup.

### Running the hub in production

Keep the bind address separate from what nodes are told to dial.
`--node-listen-addr` (alias `--listen`) / `$HRDR_HUB_LISTEN_ADDR` /
`[hub] node_listen_addr` (default `127.0.0.1:45850`) is where the hub accepts
Noise IK node connections, `--http-listen-addr` (alias `--http-listen`) /
`$HRDR_HUB_HTTP_LISTEN_ADDR` / `[hub] http_listen_addr` (default
`127.0.0.1:45851`) is the HTTP/SSE API, and `--advertise-addr <HOST[:PORT]>` /
`$HRDR_HUB_ADVERTISE_ADDR` / `[hub] advertise_addr` is the address printed in
the startup summary and in the `[hub]` block nodes copy into `config.toml`
(`addr = "host:port"` with the printed `public_key`, `noise_public_key`, and
`fingerprint`). An omitted advertise port uses the bound node listener port, so
`--node-listen-addr 127.0.0.1:0` prints the real ephemeral port. Binding
`0.0.0.0` or `::` without an advertise address prints a
`<hub-host-or-ip>:<port>` placeholder plus a warning, and a loopback bind prints
a note that only local nodes can reach it. For remote nodes, bind an address
those nodes can reach and advertise their real `host:port`; nodes connect
outbound over Noise IK and opt in per session with `/remote-control` or
`--remote-control` (or `auto_connect = true` under `[hub]`). The `[hub]` block
is client configuration with the real advertised `host:port`, never the
placeholder.

**Tailscale end to end.** The node Noise listener is a raw TCP port: either
expose it directly on the tailnet (bind `--node-listen-addr 0.0.0.0:45850` or
the node's Tailscale IP and allow `tcp/45850`), or keep it on loopback and
optionally forward it with Tailscale Serve TCP mode
(`tailscale serve --tcp=45850 tcp://127.0.0.1:45850`). Advertise the machine's
Tailscale MagicDNS name, e.g. `--advertise-addr hub.tailnet.ts.net:45850`. Keep
the HTTP/SSE API bound to loopback (`--http-listen-addr 127.0.0.1:45851`) and
expose it with Serve's HTTP mode (`tailscale serve --bg http://127.0.0.1:45851`)
or a trusted local TLS reverse proxy; do not bind HTTP directly to the tailnet.
Serve's HTTP proxy supplies the `Tailscale-User-Login` header used by the
Tailscale auth modes. For HTTP identity from Tailscale, use
`--tailscale-auth --tailscale-user <login>` (or `[hub] tailscale_auth = true`
with `tailscale_user`) to accept one exact login, or
`--allow-any-tailscale-user` (or `[hub] allow_any_tailscale_user = true`) to
accept any non-empty `Tailscale-User-Login` (every login on the tailnet can then
control sessions). Both modes trust the loopback header: local processes can
forge `Tailscale-User-Login` and impersonate that user, so only put it behind
trusted `tailscale serve` or a trusted local proxy, and heed the startup
warning. `--allow-insecure-http` (or `[hub] allow_insecure_http = true`) is an
explicit opt-in to send bearer-authenticated HTTP and the bearer token in
cleartext on a non-loopback listener; anyone on the network path can capture it,
so prefer the loopback listener behind TLS.

**Token handling.** With no token configured, `hrdr hub` generates a random
token, prints it once in the startup summary, and never persists it — every
restart rotates it. Prefer `--token-file <PATH>` (or `[hub] token_file`)
(owner-only permissions, mode `0600`; `hrdr hub` warns on Unix when group or
other permission bits are set, and trims/requires one token with no internal
whitespace or control characters) or `$HRDR_HUB_TOKEN` over `--token`, which
warns because the value is exposed in process listings and shell history. The
token is shell-equivalent local control of every connected session: never commit
it, never place it in URLs (`?token=` is rejected; use the
`Authorization: Bearer <token>` header), and never put it in logs. Startup
summaries and warnings name only the token source, never the value. Pair nodes
with `hrdr hub --print-node` (prints public keys and the Noise fingerprint
only), `--allow-node <KEY|FINGERPRINT>` on the hub, and paired `[[peers]]`
entries in `config.toml`; `--allow-node` replaces paired-peer discovery, and the
hub refuses to start with an empty allowlist.

**Config-file settings.** The serving settings above can live in the `[hub]`
table of the hub machine's `config.toml` instead of on the command line; an
explicit flag overrides `HRDR_HUB_*` environment variables, which override the
file, which overrides the defaults. `--no-tailscale-auth`,
`--no-allow-insecure-http` and `--no-allow-any-tailscale-user` turn a file's
switches back off for one run. Unknown keys and contradictory auth pairs are
refused at startup
([configuration.md](configuration.md#hub-server-configuration)).

**systemd example.** Run the hub as a dedicated service with the token in a
root-owned `0600` file and persistent config state for the install key:

```ini
[Unit]
Description=hrdr hub
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/bin/hrdr hub --node-listen-addr 0.0.0.0:45850 --http-listen-addr 127.0.0.1:45851 --advertise-addr hub.example:45850 --token-file /etc/hrdr/hub-token --allow-node sha256:REPLACE_WITH_NODE_NOISE_FINGERPRINT
Environment=RUST_LOG=hrdr_agent::hub=info
Restart=on-failure
KillSignal=SIGTERM
TimeoutStopSec=20

[Install]
WantedBy=multi-user.target
```

`hrdr hub` handles SIGTERM and Ctrl+C gracefully: it stops accepting new
connections, closes active node/HTTP/SSE connections, answers in-flight commands
with `503 hub is shutting down`, waits up to `DEFAULT_HUB_SHUTDOWN_GRACE` (`10`
seconds) for active connections to drain, and logs a warning with the remaining
count if the grace period expires. Set `TimeoutStopSec` above that grace so
systemd waits for the shutdown. Hub state (registrations, replay ring, pending
commands) is memory-only and does not survive restarts; the durable session copy
is written under the state dir (`--state-dir`, default `$XDG_DATA_HOME/hrdr`,
[hub.md](hub.md#durable-store)) and nothing reads it back yet. Persist the
config directory for the install key at `$XDG_CONFIG_HOME/hrdr/install.key`
(default `~/.config/hrdr/install.key`, mode `0600`), or pinned hub identities
change across restarts.

**Docker/container example.** Keep the install key on a volume, expose the node
Noise TCP port, and pass the token through a read-only secret file rather than
the command line. Use an image that contains the `hrdr` binary, set `HRDR_IMAGE`
to it, and set the entrypoint explicitly. This example assumes the container
runs as uid/gid `1000:1000`, `$XDG_CONFIG_HOME` is a persistent volume writable
by that user, and the bind-mounted token file is owned by it with mode `0600`:

```bash
HRDR_IMAGE=example/hrdr:latest
docker volume create hrdr-config
docker run -d --name hrdr-hub \
  --init --stop-timeout 20 \
  --user 1000:1000 \
  -e XDG_CONFIG_HOME=/var/lib/hrdr/config \
  -p 45850:45850 \
  -v hrdr-config:/var/lib/hrdr/config \
  --mount type=bind,source=/srv/hrdr/hub-token,target=/run/secrets/hub-token,readonly \
  --entrypoint hrdr \
  "$HRDR_IMAGE" \
  hub \
  --node-listen-addr 0.0.0.0:45850 \
  --http-listen-addr 127.0.0.1:45851 \
  --advertise-addr hub.example:45850 \
  --token-file /run/secrets/hub-token \
  --allow-node sha256:REPLACE_WITH_NODE_NOISE_FINGERPRINT
```

Before starting, make `/srv/hrdr/hub-token` readable only by uid `1000`
(`chown 1000:1000` and `chmod 600`) and ensure the volume directory is writable
by that user (the image's `/var/lib/hrdr/config` directory, or pre-chown the
volume). Publish or allow the node TCP port (`45850`) and advertise an address
nodes can reach. The HTTP listener is loopback inside the container, so a TLS
reverse proxy in another container cannot reach it: run the proxy in the same
network namespace/pod (or a sidecar sharing loopback), or bind
`--http-listen-addr 0.0.0.0:45851`, publish it only to a trusted local
address/network, and pass `--allow-insecure-http` when the proxy path is trusted
(the bearer token then travels in cleartext inside that network). `--init` gives
the process a PID 1 that forwards SIGTERM, and `--stop-timeout 20` exceeds the
shutdown grace; hub state is memory-only, and the volume at `$XDG_CONFIG_HOME`
(`hrdr/install.key`) preserves the install key across container recreation.

**Logging and configuration scope.** Set `RUST_LOG=hrdr_agent::hub=info` to emit
structured hub lifecycle and HTTP access logs: one access log per completed HTTP
response with peer, method, query-stripped path, response status, and duration;
early pre-request failures warn without a fabricated status, while reads aborted
by shutdown are not logged; node connection, registration, offline, and close
events; SSE open and close events (close with duration); command dispatch with
command kind, session id, request id, and status; and warnings for accept
errors, Noise handshake failures, idle timeouts, rejected registrations, and
shutdown grace expiry. Logs omit bearer tokens, authorization/Tailscale headers,
query strings, request and response bodies, prompt or command text, and key
material; paths are query-stripped, sanitized, and truncated. Hub server options
come from CLI flags, `HRDR_HUB_*` environment variables and the `[hub]` table in
`config.toml` (in that precedence) plus paired `[[peers]]` entries; each node's
`[hub]` config uses the real advertised `host:port`.
