# 03 — Peer messaging across machines

Status: **discussion / plan** (2026-12-02). Nothing implemented.

**Order: plan 01 (shipped; `crates/hrdr-agent/src/seam.rs`) is the prerequisite;
this is next**, and
[10 — Messaging across harnesses](10-cross-harness-messaging.md) follows this
one. Remote is a third transport behind that seam, not a parallel messaging
system; building it first would duplicate the identity, inbox and wake logic
that 01 exists to unify.

## Goal

Two hrdr sessions on **different machines** discover each other and exchange
messages with the same guarantees the local transport has: an authenticated
sender, queued delivery to a busy agent, wake of an idle one, provenance the
model can see, and no way for one machine's messages to impersonate the user's
own.

## Why the local design does not carry over

`local_ipc` proves the peer through the kernel: a Unix socket's peer uid or a
Windows process token SID must match the current user, inside a directory only
that user can open. The wire itself is plaintext, bounded frames (64 KiB) on a 2
s deadline, and `SessionRef` on the wire is metadata — the kernel has already
proven _who_ is talking.

Remote has no shared kernel. A `SessionRef` from another machine is a **claim**,
the bytes cross a network, and the other machine may have other users. So a
remote transport needs three things the local one gets for free: a cryptographic
peer identity, encryption in transit, and an explicit trust decision per
machine.

## Where it plugs in

The messaging seam (plan 01, shipped; `crates/hrdr-agent/src/seam.rs`) is a
channel with an addressable endpoint and a transport behind it. Remote is a
third transport: `local_ipc` (today), an SSH transport (phase 1), a tailnet TCP
transport (phase 3), and a relay (phase 4, only if store-and-forward is wanted).
Nothing above the transport — the inbox, the steering queue, `Steer`, wake,
provenance — changes.

## Authentication is a layer, not a transport

The extension this plan exists for is an **authenticated agent-to-agent
messaging layer**, and authentication must not be delegated to whichever
transport happens to carry the bytes:

- every install holds a device key (Ed25519); every message is an envelope
  signed by it that names the sender — session id, **agent id** (main or a
  sub-agent), machine name and key fingerprint;
- the receiver verifies the signature before the message enters any queue, and
  dedupes by request id; an unverified or replayed message is refused, not
  retried over a weaker path;
- the transport only moves bytes. Local IPC, SSH and TCP are equally untrusted
  to assert identity, so the same envelope and the same check cover a sub-agent
  in the same process, a session on the same machine, and a session on another
  machine;
- provenance shown to the model is the verified identity, not the claimed
  `SessionRef`.

That is what makes "agents talking to each other" safe: a reply is authenticated
as that agent whether it crosses a pipe or the internet, so phase 2 below is the
layer, not an optional hardening step.

## One protocol, local or network

The protocol is transport-agnostic: the same frames, the same signed envelope,
the same 64 KiB bound and deadline, with a transport adapter underneath. Two
adapters are first-class, chosen per peer:

- **local** — `local_ipc`, authenticated by the kernel as the same OS user. The
  default for a peer on this machine, and the only one that carries that
  guarantee.
- **network** — loopback or tailnet TCP, or SSH exec, authenticated by the
  envelope (and SSH/tailnet for the machine). Required for another machine.

Selection is per peer (`transport = "local" | "ssh" | "tcp"`, default `auto`:
local when the peer is this machine). That keeps the protocol one implementation
and lets the same-machine transport change later without a protocol change.

**Same-machine over the network** (owner's suggestion) becomes an experiment,
not a rewrite: point a local peer at the loopback adapter. The local pipe cannot
simply be dropped — a loopback listener has no peer credentials, so any local
user could connect — so it needs either:

- **a token handshake — recommended.** The local endpoint stays but only as an
  authenticator: the client connects, the kernel proves its uid/SID (both
  platforms already do this), and receives a short-lived, single-use token bound
  to the listener's port and the client's address. The message itself goes over
  TCP with the envelope: the token proves the OS user, the key proves the
  device.
- **key-only**, with the guarantee dropping from "same OS user" to "holds the
  key file".

It is worth trying because one framing and one auth check for local and remote
removes a second failure mode (the Windows named-pipe path is where the
long-running cross-process messaging flake lives). Costs: one loopback listener
per session, bound to `127.0.0.1` only; single-use, short-TTL tokens; the token
must never appear in the discovery record.

## Options

**Recommended: length-prefixed frames over TCP, wrapped in Noise IK.** The
protocol already frames at 64 KiB; TCP gives ordering and is available on
loopback and across the internet; Noise IK (the `snow` crate) authenticates both
ends with static X25519 keys, encrypts the stream, and gives replay resistance
and forward secrecy from the ephemeral keys. Pairing is a pinned per-peer public
key — the same shape as SSH host keys, no CA, no hostnames, no certificate
generation, one small dependency. Same-machine: bind `127.0.0.1`; when the "same
OS user" guarantee matters, keep the token handshake above as well. Remote
reachability stays SSH/Tailscale; where no route exists,
`ssh <host> hrdr __peer send` remains the zero-listener fallback.

Alternatives: **mutual TLS with `rustls`** (already present transitively via
`reqwest`) needs `rcgen` for self-signed identities plus certificate pinning —
standard, but more moving parts for the same property. **QUIC (`quinn`)** adds
muxing and TLS for no benefit at 64 KiB. **SSH exec** has no dependencies at all
but costs one handshake per message and has no push channel.

**A. SSH exec transport — the zero-dependency fallback.** No listener and no
daemon: discovery is `ssh <host> hrdr __peer list --json`, delivery is
`ssh <host> hrdr __peer send` with the body on **stdin** (never argv). Hosts
come from a config list, never from model output. Authentication is the SSH key
the user already has; host keys authenticate the machine. Cost: one SSH
handshake per message — cheap with `ControlMaster`/multiplexing, and the
discovery probe can be reused for a short interval. Works over LAN, Tailscale or
the open internet, and degrades to "unreachable" cleanly.

**B. Tailnet TCP with device keys.** A listener bound to the tailnet, a mutual
key handshake (X25519/Noise or the SSH key as a device identity), discovery from
the tailnet's device list or a static peer list. No per-message process, but a
new listener, key storage and NAT assumptions.

**C. Relay / store-and-forward.** A server sessions connect to; gives presence,
offline queues and NAT traversal, at the cost of running (or trusting) a service
and a second trust boundary. Only worth it if offline delivery is a requirement.

## Identity and trust (the part to decide)

- **Opt-in per peer, off by default.** Remote messaging does not exist until a
  peer is configured; local stays as it is. **Decided 2026-12-03:** the first
  remote slice is direct TCP + Noise IK with explicit `[[peers]]` config, over
  whatever routed network the machines share — LAN, VLAN, tailnet or another VPN
  — with no dependency on a specific provider. The SSH exec fallback is not in
  it. **Decided 2026-12-03:** peers come from a configured candidate list that
  hrdr probes, plus a presence broadcast on every local network it is attached
  to (LAN, VLAN, or a VPN/tailnet that forwards it); discovery never implies
  trust — the user asks the current session to authenticate with a discovered
  peer, and the fingerprint confirmation is what pairs it. **Decided
  2026-12-03:** a successful pairing appends the peer to the `[[peers]]` config,
  which is the trust store (name, host/port, public key); the fingerprint is
  derived from the stored key rather than kept beside it.
- **What the sender's identity rests on.** Phase 1 can bind a message to "this
  SSH login from this host key" and present it as remote provenance ("peer on
  `box2` via SSH"), without pretending it is the same-user guarantee local has.
  **Decided 2026-12-03:** the trust chain is install key → session key → child
  key. A peer pins the machine's install key once (first-contact fingerprint or
  config); the install key certifies each session key, and the session key
  certifies each sub-agent's short-lived key, which expires with its task. A
  message is signed by the session key (main) or the child's key with its
  certificate attached, so a receiver verifies the chain and the agent id. The
  SSH channel is only the pipe. **Decided 2026-12-03:** the install key is a
  0600 file in the config directory (no OS keystore). **Decided 2026-12-03:** a
  changed fingerprint refuses by default; an explicit re-pair shows the old and
  new fingerprints and is the only way through.
- **Direction.** The receiving side must also be authenticated to the sender;
  the SSH host key does that in phase 1.
- **Provenance in the prompt** already marks peer text as peer input, not a
  human instruction; remote must add the machine name so the model can tell
  "user's other session" from "user's other machine".
- **Sub-agent access follows the local rule (decided 2026-12-03).** A sub-agent
  reaches a remote peer only when the main agent grants it, the same permission
  as a local DM; the default is no peer access.

## Security requirements

1. No argv injection: fixed SSH arguments, body on stdin, hosts from validated
   config.
2. Reuse the 64 KiB frame cap and the deadline; reject oversize before sending.
3. Request ids and receiver-side dedupe; a resend must not deliver twice.
4. Attachments are out of scope until there is a channel for bytes with its own
   bounds; text only at first.
5. No message body in logs beyond the session transcript; the peer inbox stays
   in memory as today.
6. A peer that fails authentication is a refusal, never a retry with a weaker
   path.

## Phased plan

0. **The seam** (plan 01, shipped; `crates/hrdr-agent/src/seam.rs`) — in-process
   and local transports behind one channel. Prerequisite; nothing here starts
   before it.
1. **Session keys and signed envelopes, on every transport.** Per-session
   Ed25519 identity, pairing with fingerprint confirmation, a signed envelope
   naming session and agent with a body content type (default `text/markdown`),
   receiver-side verification before queueing, dedupe by request id. Signing
   starts on the local pipe too (decided 2026-12-03), so one envelope covers
   every transport from the first slice.
2. **TCP + Noise IK for both transports.** Length-prefixed frames over TCP,
   Noise IK with pinned static keys: loopback for same-machine peers (plus the
   token handshake where the OS-user guarantee matters), any routed network
   (LAN, VLAN, tailnet or another VPN) for remote ones. One framing, one auth
   check, one failure mode; replacing the local pipe with loopback TCP is the
   same change. Nothing in it depends on a specific VPN or discovery service.
   The framing is ours and the transport stays behind the seam, so HTTP can be
   added later without touching the envelope (decided 2026-12-03).
3. **Discovery (decided 2026-12-03).** Two sources feeding one candidate list.
   First a configured list that hrdr probes — one entry per peer (`name`,
   `host`, `port`), a TCP connect and a descriptor reply, which works over any
   routed network and in CI on loopback. On top, a gaming-style presence
   broadcast: each hrdr announces itself on every local network it is attached
   to — the LAN, a VLAN, or a VPN/tailnet that forwards broadcast/multicast —
   and listens for the same. An announcement adds that peer to the candidate
   list for this run; only pairing persists it. Where a network does not forward
   it (Tailscale does not), the configured list is the fallback. Pairing is the
   only trust step. `sessions` lists every known peer — paired or discovered,
   reachable or not — and each carries `online: true/false`; an offline peer has
   no session rows.
4. **SSH exec fallback — later, not in the first slice** (the owner's machines
   reach each other over the tailnet). `[[peers]]` config (`host`, `name`,
   optional port); `ssh` discovery merged into `sessions`; delivery via stdin;
   remote provenance in the peer block. For machines with no direct route or a
   peer behind NAT. Tests use a fake `ssh` script (the E2E fixtures already stub
   `gh` this way), so CI needs no network.
5. **Outbox (decided 2026-12-03).** Every send goes to a durable outbox first;
   the caller waits up to 10 s for delivery. Delivered in the window → reported
   sent. Not delivered → the result says the peer was offline and the message is
   queued, and the outbox keeps retrying when the peer returns. An entry that is
   never delivered is discarded 30 days after it was queued. No relay is
   involved.
6. **Attachments — later.** The first slice is text only. The body carries a
   content type, default `text/markdown` (agents read markdown best) and any
   text format allowed; attachments follow once text works, over the same
   channel (chunked) or a separate one — shape still open.

## Tests

- Unit: peer config parsing, host validation, stdin encoding, envelope signature
  and dedupe.
- A two-process test over a fake `ssh` that shells back into the same machine's
  `local_ipc` endpoint — real framing, real identity, no network.
- CI: the fake-`ssh` path on every OS; no real SSH in CI.
