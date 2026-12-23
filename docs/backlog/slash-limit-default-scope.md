# `/limit` default scope: session or global?

Raised 2026-12-18 (the `/limit` request; scope default left open).

**Open:** the `/limit` slash command takes an optional scope `session|global`;
the default when omitted is undecided. Proposal: `session`, with `global`
explicit, so a demo does not silently persist a limit.

**What it takes:** owner choice; the command work is in
[slash-limit-subagent-caps](slash-limit-subagent-caps.md).

**Options:** default the omitted scope to `session`, or to `global`.

**Recommendation (not an answer):** default to `session` with `global` explicit
— the `/limit` command does not exist yet, and `global` writes `config.toml`
where an omitted scope would persist a demo limit.

**Evidence:** `docs/backlog/slash-limit-subagent-caps.md`; sub-agent limit
request 2026-12-18.
