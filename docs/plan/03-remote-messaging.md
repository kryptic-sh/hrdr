# 03 — Peer messaging across machines

Status: **discussion / plan** (2026-12-02). Nothing implemented.

**Order: this starts only after [01 — One messaging seam](01-messaging-seam.md)
lands.** Remote is a third transport behind that seam, not a parallel messaging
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

The plan for one messaging seam ([01](01-messaging-seam.md)) is a channel with
an addressable endpoint and a transport behind it. Remote is a third transport:
`local_ipc` (today), an SSH transport (phase 1), a tailnet TCP transport (phase
3), and a relay (phase 4, only if store-and-forward is wanted). Nothing above
the transport — the inbox, the steering queue, `Steer`, wake, provenance —
changes.

## Options

**A. SSH exec transport — recommended for phase 1.** No listener and no daemon:
discovery is `ssh <host> hrdr __peer list --json`, delivery is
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
  peer is configured; local stays as it is.
- **What the sender's identity rests on.** Phase 1 can bind a message to "this
  SSH login from this host key" and present it as remote provenance ("peer on
  `box2` via SSH"), without pretending it is the same-user guarantee local has.
  Phase 2 adds a per-install key (Ed25519) so a message is signed by the device,
  with first-contact fingerprint confirmation, and the SSH channel is only the
  pipe.
- **Direction.** The receiving side must also be authenticated to the sender;
  the SSH host key does that in phase 1.
- **Provenance in the prompt** already marks peer text as peer input, not a
  human instruction; remote must add the machine name so the model can tell
  "user's other session" from "user's other machine".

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

1. **Transport trait + SSH transport.** Split `Messaging` from `local_ipc`
   behind the plan-01 seam; add `[[peers]]` config (`host`, `name`, optional
   port); `ssh` discovery merged into `sessions`; delivery via stdin; remote
   provenance in the peer block. Tests use a fake `ssh` script (the E2E fixtures
   already stub `gh` this way), so CI needs no network.
2. **Device keys and signed envelopes.** Per-install Ed25519 identity, pairing
   with fingerprint confirmation, signed `Message`, dedupe by request id.
3. **Tailnet TCP.** Same envelope over a direct connection; no per-message
   process.
4. **Relay / offline queue** only if asked for.

## Open questions for the owner

- Is the trust model "my machines, my keys" (SSH identity is enough), or do you
  want per-device keys and explicit pairing from the start?
- Which machines, and how do they reach each other — SSH, Tailscale, both?
- Must messages queue while the peer machine's session is offline (needs a
  store-and-forward relay), or is "peer not reachable" acceptable?
- Do attachments travel, and if so over the same channel or a separate one?
- Should a remote session appear in `sessions` by default once its host is
  configured, or only after a probe succeeding in this session?

## Tests

- Unit: peer config parsing, host validation, stdin encoding, envelope signature
  and dedupe.
- A two-process test over a fake `ssh` that shells back into the same machine's
  `local_ipc` endpoint — real framing, real identity, no network.
- CI: the fake-`ssh` path on every OS; no real SSH in CI.
