# 20 — Remote-control hub ready for real deployment

Status: in progress — PWA completion/tests shipped 2026-12-20; phase stays open
for the optional headless hub client decision.

`hrdr hub` already has the Noise IK node protocol, Ed25519-signed commands,
HTTP/1.1 + SSE API, multi-session registry, bearer/Tailscale auth modes and an
embedded PWA. This phase makes it actually usable and safe across machines. The
audit below was read from the current tree; each slice must confirm its finding
on the tree before changing code.

## Current blockers (from audit)

1. **Session identity collides across machines/projects.** TUI publishes the
   local file slug `session_id` (`crates/hrdr-tui/src/app/hub.rs:50-55`) and
   `HubServer` keys its registry only by `session_id`
   (`crates/hrdr-agent/src/hub/server/state.rs`). A second machine with the same
   project/session name overwrites the first; its events are dropped
   (`crates/hrdr-agent/src/hub/server/state.rs`) and commands route to the
   latest connection. `machine` is display-only and defaults from
   `HOSTNAME`/`/etc/hostname`.
2. **Node authentication fails open by default.** `HubServerConfig` sets
   `allowed_node_fingerprints: None`
   (`crates/hrdr-agent/src/hub/server/config.rs`) and the Noise accept callback
   accepts every remote key when `None`
   (`crates/hrdr-agent/src/hub/server/node.rs`). `--allow-node` is optional;
   there is no CLI helper to print a node's own Noise fingerprint to build the
   allowlist.
3. **HTTP/TLS security gaps.** Hub serves plain HTTP on raw TCP
   (`crates/hrdr-agent/src/hub/server/http.rs`); bearer mode can bind `0.0.0.0`
   with prompts/token in cleartext. Tailscale mode trusts `Tailscale-User-Login`
   from any loopback connection and accepts any user unless `--tailscale-user`
   is set (`crates/hrdr-agent/src/hub/server/lifecycle.rs`,
   `crates/hrdr-agent/src/hub/server/auth.rs`;
   `apps/hrdr/src/hub_cli.rs:102-118`). At audit time the old PWA sent `?token=`
   in SSE URLs (historical finding; the old monolith was replaced by the Svelte
   5 PWA under `crates/hrdr-agent/web/hub/`, which streams with a
   header-authenticated `fetch` request). Remote input runs
   `submit_input_routed` (`apps/hrdr/src/hub.rs` / TUI), so a bearer token is
   shell-equivalent local control — this must be documented and hardened.
4. **Approval API reports false success.** `HubCommand::ApprovalReply` is an
   explicit no-op in `crates/hrdr-tui/src/app/hub.rs:324-326`; the hub exposes
   `POST /api/sessions/:id/approval/:req`
   (`crates/hrdr-agent/src/hub/server/http.rs`) and the node reader acks before
   TUI execution (`client.rs:445-462`), yet `HubCapabilities::approvals`
   defaults false (`protocol.rs:79-87`) and `WaitingApproval` is never emitted.
   At audit time the old monolith's PWA approval bar was unreachable/untested
   (historical finding; that monolith was replaced by the Svelte 5 PWA under
   `crates/hrdr-agent/web/hub/`). Decide: implement real guardrail approval
   state/modal and emit `WaitingApproval`, or remove the dead approval API/bar
   and route guardrail approvals explicitly through the `ask` path.

## High-severity reliability gaps

5. **Oversized hub event wedges reconnect forever.** Frames are capped at
   `2 MiB` (`protocol.rs:36`); TUI forwards full tool args/results untruncated
   (`hub.rs:121-171`). A replaying over-limit event fails every reconnect
   (`client.rs:365-383,494-500`). Truncate/chunk/summarize hub events, never
   retry a poison event forever, and drain the outbound queue during every
   backoff sleep.
6. **Sequence resets and replay gaps.** `next_seq` starts at 1 per process
   (`client.rs:182-186,222-224`); reconnect/resume reuses sequence numbers and
   server SSE filters `seq <= last_sent_seq`
   (`crates/hrdr-agent/src/hub/server/sse.rs`), silently dropping restarted
   session events. There is no `Last-Event-ID` handling, replay gaps are not
   signalled (`Lagged` only comments), and the hub is memory-only (no
   transcript/history endpoint; ring limits 256 client / 500 server).
7. **Dead connections stay `connected`.** Server reads have no idle/read
   deadline (`read_hub_frame_unbounded`), no TCP keepalive; heartbeats update
   `last_seen_ts` only and never expire stale connections, causing 10s ack
   timeouts/504s.
8. **TUI registration state goes stale.** Local cancel paths
   (`cancel_turn`/`abort_in_flight_turn`) do not notify hub; registration is
   emitted before `autosave` mints/assigns the real `state.id`
   (`App::notify_hub_turn_end` vs `App::autosave` in `App::on_turn_msg`'s `Done`
   arm, `crates/hrdr-tui/src/app/turn_events.rs`; `session/mod.rs`), leaving
   provisional `new-<pid>` entries. `/rename`, model/provider/cwd changes and
   ask changes do not push updates; `StatusUpdate` is defined but never emitted.
   `ask_prompt` does not update PWA state locally.
9. **Unbounded memory/registration and unchecked capabilities.** Connected
   sessions, event rings and channels are unbounded; `HubCapabilities` are
   advertised but never enforced before dispatch
   (`crates/hrdr-agent/src/hub/server/http.rs`).
10. **Remote `steer`/`cancel` semantics are not what the API suggests.**
    `Prompt` and `Steer` both call `submit_input_routed(text, false)`
    (`hub.rs:294-296`) ignoring `steer`; remote `Cancel` cancels only model
    turns (not user `!command` shell escape) and restores queued prompts into
    the local composer invisibly to the remote caller.

## Deployment and UX gaps

11. **Printed `[hub]` config is not usable cross-machine.** `hrdr hub` prints
    the bind address (`hub_cli.rs:201-208`), including `0.0.0.0:45850`; add
    `--advertise-addr`/hostname and print a concrete client config. Document
    end-to-end Tailscale TCP + `tailscale serve`/TLS setup and the
    shell-equivalent token warning. Add graceful `SIGTERM` handling and basic
    connection/request logging; no config-file loading for hub CLI yet.
12. **PWA completion/tests shipped; headless `hrdr run` hub client still open.**
    PWA completion (public `/api/auth` metadata, bearer/Tailscale auth UX,
    icons, manifest, static-shell `/sw.js`, offline selection/cursor handling,
    and Node/Rust tests) shipped 2026-12-20 in item 7. Remaining question:
    headless `hrdr run` does not connect to the hub (only TUI); decide whether
    it should or document TUI-only scope (item 8).
13. **Minor:** validate `[hub] addr` as real `host:port`; avoid printing tokens
    to logs/plaintext flags and rotating the token every restart; make
    `HubClientHandle::recv_command` distinguish closed vs taken; keep tokens out
    of URLs/proxy logs (e.g. short-lived SSE tickets or header/cookie flow).

## Implementation order

1. **Global session identity and collision handling** — key records by
   `(machine/node fingerprint, session_id)` or mint persisted globally unique
   hub session IDs; include machine/node identity in API/PWA routes; reject or
   resolve collisions; test two machines with identical local slugs.
2. **Node and HTTP hardening** — fail-closed node auth (auto-load paired node
   keys or require explicit allowlist); CLI to print local node Noise
   fingerprint; restrict bearer HTTP to loopback unless explicit TLS/proxy flag;
   require `--tailscale-user` or explicit opt-in for Tailscale header trust;
   remove/avoid query tokens; add tests.
3. **Approval + command semantics** — implement real approval state/modal or
   remove dead approval API/bar; validate `AskReply`; ack only after
   validation/execution (or rename semantics); enforce capabilities; fix
   `Steer`/`Cancel` behavior and tests.
4. **Reconnect/replay robustness** — cap/truncate/chunk hub events; persistent
   or hub-assigned sequences; `Last-Event-ID` catch-up; surface gaps;
   heartbeats + idle timeouts/TCP keepalive; bounded channels/memory; drain
   outbound queues on every backoff.
5. **TUI state sync** — emit registration/status updates after autosave, rename,
   model/provider/cwd changes, local cancel and ask transitions; update PWA
   local state.
6. **Deployment ergonomics + docs** — advertise address/config printing,
   Tailscale/TLS/reverse-proxy setup, token warning, SIGTERM, logging, `[hub]`
   validation.
7. **PWA completion + tests** — shipped 2026-12-20: `/api/auth` public mode
   metadata, embedded 192/512 icons and manifest entries, static-shell `/sw.js`
   with CSP `worker-src`, bearer/Tailscale auth UX (no fake Tailscale sign-out),
   pure auth/offline/stream helpers with plain Node harness tests plus Node `vm`
   tests for the service worker and main-script/fake-DOM runtime (stream halt
   and auth recovery), offline selected session transcript/cursor preservation,
   selection fallback resets, stream 404/fatal-4xx handling, and updated
   docs/changelog/backlog.
8. **Headless hub client (optional/decide)** — decide whether `hrdr run`
   sessions should connect to the hub; document scope if TUI-only.
