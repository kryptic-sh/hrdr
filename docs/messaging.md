# Session Messaging

`hrdr` sessions can discover and message each other — across repositories on the
same machine, between delegated sub-agents, across machines over Tailscale / LAN
/ VLAN, and across different coding-agent harnesses (`hrdr`, Claude Code, Codex,
and antigravity `agy`).

Every message is cryptographically signed, explicitly framed as untrusted peer
input (never as human input), and verified before delivery.

## What It's Useful For

- **Coordinating multiple `hrdr` sessions on one machine:** Run one `hrdr`
  session in your backend repo and another in your frontend repo, and let the
  backend agent notify the frontend agent when an API schema changes — or steer
  a headless `hrdr run` mid-task from an interactive session.
- **Delegated sub-agent collaboration:** Grant live background sub-agents
  explicit, temporary permission (`agent_peer_access`) to list and
  direct-message their siblings while keeping every relayed message visible on
  your main transcript as an observational notice (`PeerRelayed`).
- **Cross-machine agent collaboration:** Ask a session on a GPU or build
  workstation over Tailscale, a LAN, or a VLAN to run an integration suite or
  build a binary, and have it send back logs, screenshots, or build artifacts as
  verified binary attachments.
- **Cross-harness messaging:** Connect Claude Code, Codex, and antigravity
  (`agy`) sessions to the same local and remote peer network using
  `hrdr __peer mcp`, `hrdr __peer list`, `hrdr __peer send`, and
  `hrdr __peer drain`.

---

## Same-Machine Messaging (`local_ipc`)

Same-machine messaging is **enabled by default** with zero configuration.

Every interactive `hrdr` session registers its `session_id`, name, working
directory (`cwd`), harness, and delivery shape in a private per-user discovery
directory. Discovery is scoped to your OS user, and each local connection is
authenticated by the operating system.

- A newly opened session registers immediately under `new-<pid>` until its first
  turn assigns a permanent `session_id`, so an idle session can already be found
  and messaged.
- Registration follows the session when you rename or switch sessions while
  preserving queued inbox messages.
- A headless `hrdr run` registers while its prompt turn runs so peers can steer
  it mid-task. When that turn ends, it stops accepting new messages, drains the
  ones already accepted, and exits.

### Agent Tools

Interactive `hrdr` sessions interact with peers through three tools (headless
`hrdr run` registers in `local_ipc` to receive peer messages mid-task without
exposing these tools):

- **`session_list`** — lists other live sessions (`session_id`, `name`, `cwd`,
  `harness`, `delivery`), any registered-but-unreachable local sessions with a
  diagnostic reason, and configured remote `peers` (if any).
- **`session_message`** — sends a UTF-8 message (up to 64 KiB) to a session
  identified by `session_id` and `cwd` (plus optional `agent` such as
  `task#<id>` to message a peer-granted sub-agent directly, optional `peer` for
  remote machines, and optional `attachments` for local file paths).
  - The model never sees underlying socket or endpoint addresses: each local
    send re-discovers live sessions and verifies the `(session_id, cwd)` pair,
    while remote sends resolve the configured paired peer and deliver by
    `session_id`.
  - Sender identity is always populated from the sender's own registration and
    cryptographic certificate, never from tool arguments.
  - A returned status of `accepted` means the message is queued in the
    recipient's mailbox (waking an idle agent or waiting for a busy agent's next
    turn). If delivery fails ambiguously after transmission, the tool reports an
    unknown outcome so the agent does not blindly resend.
- **`session_rename`** — renames the current session (`{ name }`), or sends a
  signed `application/vnd.hrdr.session-rename+json` control request to rename
  another live local or paired remote session
  (`{ name, session_id?, cwd?, peer? }`).
  - Peer/remote rename requests are handled directly by the target TUI without
    waking its model or injecting a transcript turn.
  - User-pinned sessions (`/rename`, `/new <name>`) keep their pinned name and
    display a subtle notice that the peer rename request was ignored.

### Sub-Agent Collaboration (`agent_peer_access`)

By default, background sub-agents cannot list or message sibling sub-agents or
other sessions, and inbound cross-session messages targeting them are refused.
The main agent can grant or revoke peer messaging access at runtime without
restarting the sub-agent:

- Call **`agent_peer_access`** with `id` (the integer background task ID
  returned by `agent`) and `grant: true` (or `grant: false` to revoke).
- Once granted, the sub-agent can use its `session_list` and `session_message`
  tools to discover and message both live siblings in the same session
  (`target: "task#<id>"`) and other local or paired remote sessions
  (`session_id` + `cwd`, plus optional `agent`, `peer`, and `attachments`).
- Outbound cross-session messages from a granted sub-agent are signed with a
  short-lived `ChildKey` certified by the session's `SessionKey`, so the
  receiving session sees the sub-agent's verified `PeerIdentity.agent`
  (`"task#<id>"`) rather than `"main"`.
- Other sessions can reply directly to a granted sub-agent by passing
  `agent: "task#<id>"` in `session_message`; the receiving session delivers the
  message directly into that sub-agent's mailbox (refusing ungranted or
  non-existent sub-agents cleanly).
- Access is revoked automatically when the task finishes, is cancelled, or is
  released. Jailed sub-agents (`SandboxMode::Jail`) can never be granted peer
  access.
- Every relayed sibling DM and cross-session sub-agent message (both outbound
  and inbound) is recorded on the main session transcript as an observational
  **`PeerRelayed`** notice without steering or interrupting the main agent's
  turn.

### Configuration and Environment Variables

| Setting                    | Config Key          | Env Var                                 | Default                                 |
| -------------------------- | ------------------- | --------------------------------------- | --------------------------------------- |
| Enable local messaging     | `session_messaging` | `HRDR_SESSION_MESSAGING` (`0` disables) | `true`                                  |
| Local IPC directory parent | —                   | `HRDR_IPC_DIR`                          | `/tmp` (Unix) / local AppData (Windows) |

Setting `HRDR_IPC_DIR` isolates a group of sessions into their own private local
discovery scope.

---

## Cross-Machine Messaging (`[[peers]]` & `peer_listen_addr`)

Cross-machine messaging is **opt-in** and runs over TCP with mutual Noise IK
authentication (`Noise_IK_25519_ChaChaPoly_BLAKE2s`).

### Configuration

Enable an inbound TCP listener with `peer_listen_addr` (or
`HRDR_PEER_LISTEN_ADDR` / `--peer-listen-addr <ADDR>`) and list remote machines
under `[[peers]]` in `~/.config/hrdr/config.toml`:

```toml
# Optional: accept inbound connections from paired peers (off by default).
# Also configurable via $HRDR_PEER_LISTEN_ADDR or --peer-listen-addr <ADDR>.
peer_listen_addr = "0.0.0.0:9876"

# A paired remote peer (both keys required for trust and message delivery).
[[peers]]
name = "gpu-box"
host = "gpu-box.tailnet.ts.net"
port = 9876
public_key = "<base64-32-byte-ed25519-install-public-key>"
noise_public_key = "<base64-32-byte-x25519-noise-static-public-key>"
transport = "auto" # "auto" (default), "local", or "tcp"

# An unpaired configured candidate (omit both keys).
# Reachability can be probed, but sessions are never exposed and messages are
# refused until paired.
[[peers]]
name = "staging-vm"
host = "10.0.20.15"
port = 9876
```

Field reference for `[[peers]]`:

- `name` — unique, non-empty peer name (no leading/trailing whitespace or
  control characters).
- `host` — IP address or DNS hostname.
- `port` — remote TCP port (`1..=65535`).
- `public_key` — standard base64-encoded 32-byte Ed25519 install public key.
- `noise_public_key` — standard base64-encoded 32-byte X25519 Noise static
  public key (deterministically derived from the remote machine's `InstallKey`).
- `transport` — `"auto"` (default; local IPC for same-machine, TCP + Noise IK
  for remote), `"local"`, or `"tcp"`.

Paired entries must specify **both** `public_key` and `noise_public_key`;
setting only one is rejected during config validation.

### Sharing One Port Across Multiple Local Sessions (No Daemon)

Multiple `hrdr` instances on the same machine can share a single
`peer_listen_addr` automatically with no background daemon:

1. The first instance to bind `peer_listen_addr` becomes the **TCP leader** and
   fans out inbound remote probes, messages, and attachment chunks to sibling
   sessions on the machine over kernel-authenticated `local_ipc`.
2. Subsequent instances observe `AddrInUse` and enter **standby**, retrying the
   bind every 2 seconds.
3. When the leader exits, a standby instance binds the port and takes over
   automatically.

### Pairing and Fingerprints

- Fingerprints are always derived from `public_key` as `sha256:<hex>` and are
  **never** stored in `config.toml`.
- Unpaired peers (whether listed in `[[peers]]` without keys or discovered on
  the LAN) are never auto-trusted, never expose their session lists, and cannot
  send or receive messages.
- Pairing refuses a changed `public_key` or `noise_public_key` for an existing
  paired peer (`name` or `(host, port)`) by default, protecting against silent
  key substitution; replacing a rotated key requires an explicit re-pair.

### Two-Source Discovery

`hrdr` discovers remote peers from two independent sources:

1. **Configured peer probing:** Paired `[[peers]]` entries are probed over TCP +
   Noise IK (up to 8 concurrent probes, 2-second deadline per peer).
   - The `session_list` tool returns a structured `peers` array with each peer's
     `name`, `online: true/false` state, `paired` flag, derived `fingerprint`,
     any probe `error`, and — when online and paired — its nested remote
     `sessions`.
   - `hrdr __peer list` emits flat rows: one session row (`peer`, `session_id`,
     `name`, `cwd`, `harness`, `delivery`, `online: true`) per remote session
     for online paired peers, and one status row (`peer`, `name`, `online`,
     `paired`, `error`, with `null` session fields) for offline or unpaired
     peers.
2. **LAN / VLAN UDP presence beacons (best-effort):** Listeners can broadcast
   and receive lightweight UDP presence beacons on port `45845` (every 5
   seconds, 30-second in-memory TTL, up to 128 candidates). UDP-discovered
   candidates stay in memory for the current run only; they are never persisted
   to `config.toml` or auto-trusted.

### Durable Outbox for Offline Remote Peers

Remote text messages are persisted to an owner-only on-disk outbox at
`$XDG_DATA_HOME/hrdr/outbox/<request_id>.json` (`~/.local/share/hrdr/outbox/`,
`0700` directory / `0600` files on Unix, capacity 1,024 entries) before sending:

- **Immediate wait window:** The sender waits up to **10 seconds** (retrying
  transient failures every 500 ms) for immediate delivery.
  - If delivered, the outbox file is deleted and `accepted` is returned.
  - If permanently refused (`unauthorized` or `session_changed`), the outbox
    file is deleted without retrying.
- **Offline queuing & automatic retry:** If the peer is offline or unreachable
  after 10 seconds, the entry remains on disk and `queued_offline` (with its
  `request_id`) is returned. A background retry loop sweeps every 5 seconds,
  re-signing with a fresh session certificate while reusing the same
  `request_id` so receiver-side deduplication guarantees at-most-once delivery.
- **Expiry:** Undelivered entries expire and are purged after **30 days**.

---

## Chunked Binary Attachments

Both local and remote online messages can carry binary files (logs, screenshots,
patches, build artifacts) alongside the text message body:

- **From an agent (`session_message`):** Pass local file paths in the
  `attachments` array (relative paths resolve against the session's working
  directory):
  ```json
  {
    "session_id": "abc123",
    "cwd": "/home/user/repo",
    "peer": "gpu-box",
    "message": "Attached the failing test log and screenshot.",
    "attachments": ["target/test-failure.log", "screenshots/diff.png"]
  }
  ```
- **From the CLI (`hrdr __peer send`):** Pass `--attach <PATH>` (repeatable):
  ```bash
  printf 'Build log attached.\n' | hrdr __peer send \
    --peer gpu-box \
    --session-id abc123 \
    --cwd /home/user/repo \
    --attach ./build.log \
    --attach ./screenshot.png
  ```

### Limits and Verification

| Bound                        | Limit                                       |
| ---------------------------- | ------------------------------------------- |
| Chunk size                   | 32 KiB per `SignedAttachmentChunk`          |
| Single attachment size       | 10 MiB (`PEER_ATTACHMENT_MAX_BYTES`)        |
| Combined size per message    | 20 MiB (`PEER_ATTACHMENTS_TOTAL_MAX_BYTES`) |
| Attachments per message      | 8 files (`PEER_ATTACHMENTS_MAX_COUNT`)      |
| In-flight receiver transfers | 32 concurrent transfers, 120 s TTL          |

- Each file is hashed with SHA-256 on the sender, and the `AttachmentManifest`
  list (ID, safe basename, media type, byte length, SHA-256, chunk count) is
  bound into the `SignedEnvelope`'s Ed25519 signature. Every 32 KiB chunk is
  individually signed (`SignedAttachmentChunk`).
- On the receiver, chunks are verified, reassembled, and checked for exact byte
  length and SHA-256 digest before being written atomically with `0600`
  permissions into the owner-only (`0700`) directory
  `$XDG_DATA_HOME/hrdr/peer-attachments/`
  (`~/.local/share/hrdr/peer-attachments/`).
- The delivered peer message includes an `[Attachments]` block listing each
  verified file's `filename`, `media_type`, `byte_len`, `sha256`, and local
  `path`.
- **Online-only for remote peers:** Remote messages with attachments require the
  peer to be online; they are not queued in the offline outbox.

---

## Cross-Harness Messaging (`hrdr __peer`)

`hrdr` includes a hidden `hrdr __peer` CLI surface so external harnesses —
Claude Code (`claude`), Codex (`codex`), and antigravity (`agy`) — can join the
same signed local and remote peer network as native `hrdr` sessions.

### Subcommands

- **`hrdr __peer list [--json]`** — discover live local sessions and configured
  remote peers, outputting either tab-separated rows or JSON.
- **`hrdr __peer send`** — read a UTF-8 message body from stdin (up to 64 KiB)
  and send a signed message (with optional `--attach <PATH>`):
  ```bash
  printf 'Tests passed on main.\n' | hrdr __peer send \
    --session-id <target-session-id> \
    --cwd <target-cwd> \
    [--peer <remote-peer-name>] \
    [--harness <hrdr|claude|codex|agy>] \
    [--from-session-id <sender-session-id>] \
    [--attach <path>]
  ```
- **`hrdr __peer mcp`** — run a stdio MCP server that registers the foreign
  harness session in local IPC and exposes three MCP tools (`session_list`,
  `session_message`, and `drain_inbox`):
  ```bash
  hrdr __peer mcp \
    --harness <hrdr|claude|codex|agy> \
    [--session-id <id>] \
    [--name <name>] \
    [--cwd <dir>] \
    [--codex-bin <path>]
  ```
- **`hrdr __peer drain`** — drain and print framed peer messages queued in the
  prompt-boundary inbox spool (each message is drained once; `claude` and `agy`
  are the prompt-boundary harnesses that spool messages):
  ```bash
  hrdr __peer drain --harness <hrdr|claude|codex|agy> [--session-id <id>]
  ```

### Session ID Resolution

When `--session-id` (or `--from-session-id`) is omitted, `hrdr __peer` checks
the harness's native environment variable before falling back to a minted ID
(`<harness>-<random-hex>`):

| Harness  | Environment Variable(s) Checked                           |
| -------- | --------------------------------------------------------- |
| `hrdr`   | `HRDR_SESSION_ID`                                         |
| `codex`  | `CODEX_THREAD_ID`                                         |
| `claude` | `CLAUDE_SESSION_ID`                                       |
| `agy`    | `AGY_CONVERSATION_ID`, then `ANTIGRAVITY_CONVERSATION_ID` |

### Delivery Shapes (`wake` vs `prompt_boundary`)

Each session advertises its `delivery` shape so callers know how inbound
messages arrive:

- **`wake` (`hrdr`, `codex`):** Messages can wake an idle session or queue
  directly into a running turn.
  - Native `hrdr` sessions receive messages directly into their mailbox.
  - For `--harness codex`, `hrdr __peer mcp` runs an inbound wake forwarder that
    invokes `<codex-bin> queue --thread <session_id> --message <framed>`
    directly (default `codex`, 10-second timeout, never via a shell).
- **`prompt_boundary` (`claude`, `agy`):** Inbound messages are written
  atomically to an owner-only spool at
  `$XDG_DATA_HOME/hrdr/peer-inbox/<harness>-<sha256(session_id)>` (capacity 256)
  and delivered at the next prompt boundary — either by calling
  `hrdr __peer drain --harness <claude|agy>` from a hook or by calling the MCP
  `drain_inbox` tool.

---

## Security and Trust Model

Authentication is enforced above every transport (local IPC, loopback TCP, and
remote TCP):

1. **Cryptographic identity chain:**
   - **`InstallKey`:** A persistent per-machine Ed25519 keypair stored at
     `$XDG_CONFIG_HOME/hrdr/install.key` (`~/.config/hrdr/install.key`) with
     owner-only `0600` permissions on Unix (symlinks and group/world-accessible
     permissions are refused).
   - **`SessionCertificate`:** Each session generates an ephemeral Ed25519
     `SessionKey` certified by the machine's `InstallKey` (24-hour default TTL,
     ±60-second clock-skew tolerance).
   - **`ChildCertificate`:** Delegated sub-agents use short-lived Ed25519
     `ChildKey`s certified by their parent's `SessionKey` (1-hour default TTL).
   - **`SignedEnvelope` & `SignedAttachmentChunk`:** Every message body (capped
     at 64 KiB, `text/*` or `hrdr` control media type) and every 32 KiB
     attachment chunk is signed with domain-separated Ed25519 signatures
     (`hrdr-envelope-v1\0`, `hrdr-attachment-chunk-v1\0`).
2. **Transport encryption & mutual pinning:**
   - Remote TCP uses `Noise_IK_25519_ChaChaPoly_BLAKE2s` (prologue
     `hrdr-net-v1`) with X25519 static keys derived deterministically from each
     peer's `InstallKey`. Both sides pin each other's static keys; unknown or
     unpaired peers are rejected during the handshake with no fallback.
   - Loopback TCP listeners (`127.0.0.1`) can additionally require a single-use,
     10-second-TTL OS-user token issued over kernel-authenticated `local_ipc`.
3. **Replay & duplicate protection:**
   - Receivers maintain a bounded `RequestDedupe` window (1,024 entries,
     10-minute TTL) keyed by `request_id` to enforce at-most-once delivery
     across retries.
4. **Untrusted peer framing & privilege boundaries:**
   - Every inbound peer message is wrapped with a verified provenance header
     (`[Peer message — not human input; sender: {...}]`) and untrusted-content
     boundary tags, with control and bidi-override characters escaped.
   - Peer messages are **never** treated as human input: they cannot trigger
     slash commands, `@file` expansions, `UserPrompt` hooks, or guardrail
     approvals.
5. **Log hygiene:**
   - Message bodies and secret tokens are omitted from debug and diagnostic
     logging.
