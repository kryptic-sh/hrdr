# Plan cleanups: delete shipped plans 04 and 05, and stale plan 20 claims

Raised 2026-12-20.

**Open:** two plan cleanups:

- Delete shipped plans 04 and 05: `docs/plan/04-background-panel.md` and
  `docs/plan/05-statusline-usage.md` are still on disk while
  `docs/plan/00-index.md` marks both shipped. The backlog conversion is done;
  the plan-index rename (`00-index.md` to `README.md`) and the plan deletions
  remain. What it takes: delete both shipped plans, move leftovers to the
  backlog, established facts to owning docs, and fix links and citations (the
  plan-05 citations in `crates/hrdr-app/src/statusline.rs` and
  `crates/hrdr-tui/src/hudr_status.rs`, and the link in
  `crates/hrdr-app/src/background.rs`, are cited in plan 32 slice 1).
- Plan 20's audit claims are stale: `docs/plan/20-hub-remote.md` says the hub
  runs with `allowed_node_fingerprints: None`
  (`HubServerConfig::allowed_node_fingerprints` is a `HashSet`) and names a
  `POST /api/sessions/:id/approval/:req` route that does not exist. Item 8 says
  local cancel paths (`cancel_turn`/`abort_in_flight_turn`) do not notify the
  hub and that registration is emitted before `autosave` assigns the id; both
  are reversed now (`abort_in_flight_turn` calls `notify_hub_turn_end`, and
  `turn_events.rs`'s `Done` arm calls `autosave` before `notify_hub_turn_end`).
  It also says `StatusUpdate` is never emitted; `App::sync_hub_registration`
  sends it. What it takes: re-verify the plan's claims against the tree (notably
  "changes do not push updates") and correct or retire it; the verified
  behaviours already live in plan 21 Slice 5 and `docs/hub.md`.
