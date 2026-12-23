# Hub parity open decisions

Raised 2026-12-20 (plan 21; owner decisions still open).

**Open:** plan 21's remaining owner decisions; options and trade-offs are in
[plan 21](../plan/21-hub-tui-parity.md#open-decisions). One line per decision:

1. **Default root and bounds of the durable hub store** (Slice 7): XDG data dir
   with `--state-dir`/`HRDR_HUB_STATE_DIR` and JSONL, or SQLite; per-session and
   total retention, page size, pruning. Format/layout is decided.
2. **Remote auth/permission model and confirmation** (Slice 13): admin-only with
   explicit confirmation and audit logging, per-session/read-only scopes and
   command tokens, or TLS session cookies; what destructive commands need.
3. **History across identity changes** (Slice 9): move/alias the durable record,
   new record linked as predecessor/fork, or merge by stable entry ids; which
   side is authoritative when TUI JSONL and hub store diverge; old-link
   readability.
4. **Reasoning stats semantics** (Slice 11): provider `reasoning_tokens`,
   measured reasoning duration, `decode_ms` labelled whole-round, or nothing;
   aggregation/rendering.
5. **Attachments and images** (Slice 15): text-only refusal, bounded PWA uploads
   with content-addressed storage, or reference links; cache/cleanup, history
   rendering, and whether hub machine files can be read.
6. **PWA offline cache** (Slice 10): IndexedDB vs `localStorage`; caps, TTL,
   eviction, clear-on-logout/token/identity, encryption or plain.
7. **Session-list stream and online/offline signalling** (Slice 8; transcript
   half decided with the shared core): hub-wide SSE vs separate list stream, and
   how transitions are signalled.

**What it takes:** one owner answer per decision; each names the slice that
implements it.

**Recommendation (not an answer):** XDG root + JSONL (no new dependency);
admin-only + explicit confirmation + audit (bearer/Tailscale are already
admin-equivalent); move/alias (preserves history and cursors); provider tokens +
measured duration (`decode_ms` is whole-round, not reasoning); no arbitrary
filesystem reads (keeps the hub's file surface closed); IndexedDB with a size
cap and clear on identity change; hub-wide SSE with an explicit transition
frame.
