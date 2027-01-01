# Live-subagent e2e fixtures still build `AgentEntry` inline with `bg_id: None`

2027-01-01

A few `hrdr-tui` e2e fixtures register a delegated agent inline with
`bg_id: None` while the test means it to be live (agent present, `running`).
Production always gives a live delegated run a `bg_id` (`delegation/worker.rs`,
`delegation/restore.rs`); only a view-only restored row has none
(`registry/runs.rs`). Since the message router landed, `send_prompt` resolves a
registry key through `agent_id_for_key`, which needs `entry.bg_id`, so a prompt
sent to such a fixture is declined as `Retired` instead of reaching it — the
regression the four failing e2e tests hit, fixed by giving `subagent_entry` and
two inline fixtures a `bg_id`.

The remaining inline `bg_id: None` delegated fixtures were left alone because
none of them routes a prompt and a `bg_id` changes retention and
`has_running_subagent` behaviour: `agent_panes.rs`, `scroll.rs`, `chrome.rs`,
`jail.rs`, `todo_panel.rs`, `quota.rs`, `statusline.rs`, plus the unit fixtures
in `crates/hrdr-tui/src/lib.rs` and `crates/hrdr-tui/src/app/tests.rs`.

What it would take: when one of those tests next needs a prompt routed into its
sub-agent, move it onto the shared `subagent_entry` helper (which now sets
`bg_id`) rather than adding the field by hand. Wholesale, it would mean giving
each fixture a `bg_id` and checking what the retention and background-task label
assertions see — only worth doing if a fixture actually misleads.
