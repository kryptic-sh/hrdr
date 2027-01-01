# The status bar moves the context gauge when the sandbox badge changes width

_2027-01-02_, owner request (relayed from the infr session): the YOLO/READ/WRITE
badge should sit left of the static-width items, so switching sessions quickly
via tmxr does not move the context usage. Right side, left → right:
`TokensIn, TokensOut, Sandbox, Quota, Context` — context rightmost, usage bars
left of it, the sandbox badge before the bars, input/output counts left of the
badge.

**Open:** hrdr renders hudr's split default right side
`[TokensIn, TokensOut, Context, Quota]` (`hudr::config::LayoutConfig::default`)
and `crates/hrdr-tui/src/hudr_status.rs` `render_with` inserts
`SegmentId::Sandbox` after `Context`, so the badge sits between the context
gauge and the quota bars and its changing text width shifts the gauge.

**What it would take:**

- hrdr: under the existing `segments_at_hudrs_default` guard, set the right side
  to `[TokensIn, TokensOut, Quota, Context]` and insert `Sandbox` before
  `Quota`; update the `hudr_status.rs` tests and the statusline e2e
  expectations.
- hudr (upstream): swap the split preset default's right side to
  `[TokensIn, TokensOut, Quota, Context]` in `src/config/layout.rs` and its
  `default_layout_splits_model_left_and_telemetry_right` test. hrdr pins hudr
  0.8.0 from crates.io, so hrdr's reorder above is what lands now and the
  upstream change (queued in the hudr repo's backlog) makes it redundant at the
  next hudr bump.
