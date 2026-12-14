# 10 — Messaging across harnesses

Status: **planned — blocked** (recorded 2026-12-13). Starts only after plan 01
(shipped; `crates/hrdr-agent/src/seam.rs`) and
[03 — Peer messaging across machines](03-remote-messaging.md) have landed.

## Goal

One session of any agent harness — hrdr, Claude Code, Codex, antigravity — can
address another session of any of them, with the guarantees the hrdr seam
already has: a verified sender, queued delivery, provenance the model can see,
and no message from another agent ever arriving as if the user had typed it.

## Why it comes last, and what it reuses

The bus must be the seam, not a second messaging system beside it.

- Plan 01 (shipped; `crates/hrdr-agent/src/seam.rs`) defines the channel and the
  transports behind it (in-process, then `local_ipc`), so one delivery path
  serves every hop.
- [03](03-remote-messaging.md) defines the **authenticated agent-to-agent
  layer**: an install key certifies each session key, the session key certifies
  a short-lived sub-agent key, and every message is a signed envelope naming
  sender and recipient. Step 1 there starts signing on the local pipe too, so
  one envelope covers every transport from the first slice.
- That envelope is the contract a foreign harness speaks. An adapter adds a
  harness name to an identity that already exists; it does not add an identity
  scheme, a transport or a delivery rule.
- Built first, this would invent a second identity scheme and a second delivery
  path — the two things 01 and 03 exist to remove.

Nothing here reopens 01's Q2 (cross-session child discovery) or Q6 (the existing
`task_steer` / `drain_background` seams). Q1 decides where the inbox lives, and
Q5 sets the delivery rules; an adapter node inherits both rather than restating
them.

## What this phase adds

1. **A `harness` field on the sender identity.** 03's envelope already names the
   sender's session id, agent id, machine and key fingerprint. Add the harness
   (`hrdr`, `claude`, `codex`, `agy`), because otherwise a verified peer cannot
   be told apart from an hrdr one. The local `SessionDescriptor`
   (`crates/hrdr-tools/src/local_ipc/registration.rs`) mirrors the field,
   because local discovery reads descriptors and never sees an envelope; its
   wire type is versioned and denies unknown fields, so that is a `VERSION`
   bump. The envelope is where it is authoritative.
2. **An adapter node per harness**, doing the same two jobs: register and
   publish a descriptor, and move messages between the bus and that harness's
   own delivery path.
3. **A discovery answer for why a peer cannot be woken.** 03 already makes
   `sessions` list every known peer with `online: true/false`. Add which
   delivery a peer has, so the model does not wait on an immediate reply from a
   harness that only reads its inbox at a prompt boundary.

## Where an adapter sits in 03's trust chain

An adapter is a **node**, not a transport:

- it holds its own session key, certified by the install key exactly as 03 step
  1 describes, and signs with it;
- its `agent` is the harness's own session and its `harness` names that harness,
  so a receiver runs the unchanged chain — machine key → session certificate →
  agent certificate → message signature — and checks the certificate's agent id
  against the envelope;
- an adapter that proxies several harness sessions is several nodes, one key
  each, never one key shared between them;
- pairing is still the only trust step (03: opt-in per peer, off by default,
  fingerprint confirmation). An adapter peer is unreachable until it is paired,
  which is also true of an hrdr peer on another machine.

## Hook points (read from each harness's own `--help` on 2026-12-13)

| harness     | inbound into a running session                  | discovery                          |
| ----------- | ----------------------------------------------- | ---------------------------------- |
| hrdr        | the protocol itself, with wake                  | its discovery directory            |
| Codex       | `codex queue --thread <uuid\|name> --message …` | thread list; `--remote` app-server |
| Claude Code | lifecycle hooks; MCP client                     | `claude agents --json`             |
| antigravity | `agy acp` (ACP stdio server); MCP client        | its conversation store             |

## Adapter shapes

- **Outbound (all three):** a stdio MCP server exposing `sessions` and
  `message_session`, so any MCP-capable harness joins without a bespoke client.
  It belongs in 03's hidden-command namespace (`hrdr __peer list`,
  `hrdr __peer send`), not a second CLI surface. MCP is a front end for a
  harness that has no bus client; the adapter process is still the node that
  signs.
- **Inbound, Codex:** translate to `codex queue` — a real wake path, no polling,
  and no new code on Codex's side.
- **Inbound, Claude Code and antigravity:** a prompt-boundary hook drains the
  node's inbox into the next turn's context. Neither exposes a way to interrupt
  a running turn, so the latency is one prompt boundary.

Two delivery shapes, one seam: the seam's waker wakes the _node_, and the node
wakes its agent where the harness allows it. That is why item 3 above reports
the shape — a woken hrdr or Codex peer answers in its turn, a Claude or
antigravity peer answers on its next prompt, and only the first is a wake in
Q5's sense.

## What it does not change

- No new transport: adapters are clients of the seam, and 03's transports
  (`local_ipc`, then TCP + Noise IK) carry them unchanged.
- No new queue: an adapter that is not running is 03 step 5's outbox — a durable
  send, a bounded wait, a retry when the peer returns — not a second inbox.
- No new grant: 03 already decides that a sub-agent reaches a peer only when the
  main agent grants it, defaulting to no peer access. A foreign harness that
  exposes no addressable sub-agents simply has none to grant.

## Constraints carried in

- **Same-user trust.** The local pipe proves only that the peer is this OS user,
  and any process under that user can claim any harness name. The envelope's
  signature is what makes the identity meaningful, so the harness field is only
  as good as the key behind it.
- **Text first.** 03 step 1 gives the body a content type (default
  `text/markdown`); until then the payload is `{ sender, text }`, and 03 step 6
  holds attachments.
- **Untrusted content.** A bus between harnesses is a prompt-injection channel:
  a peer message is framed as peer input with verified provenance, never as a
  user instruction and never as a tool result.

## Open questions

1. **Hub or daemon.** Keep the bus inside a headless hrdr that already runs
   `Messaging` (`crates/hrdr-agent/src/messaging/mod.rs`), or run a neutral
   `agentbusd` owning the discovery directory and outliving any one harness. A
   daemon is cleaner for more than two harnesses and for store-and-forward, but
   it is a **departure from 03's no-daemon design** and a new trust boundary —
   it needs its own decision, not an assumption.
2. **Identity for a foreign peer.** A Claude Code session has no session id in
   hrdr's sense. Decide whether the adapter mints one at registration (simple,
   but it is per adapter run) or reads it from the harness
   (`claude agents --json` exposes something; Codex threads have a uuid). A
   minted id breaks 03's outbox retry for a peer that restarts.
3. **A foreign harness's own sub-agents.** 01 Q4 decides how an hrdr sub-agent's
   grant works. An adapter represents one agent unless the harness names its
   children, so whether a Claude or Codex sub-agent can ever be addressed — and
   whether 01's per-repo sub-agent caps have any meaning on that side — is
   unresolved.
4. **Version skew.** A foreign adapter implements a protocol version; decide
   whether a mismatch is refused (as today's `version()` check is) or degraded
   to text-only.
