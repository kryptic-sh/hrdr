# `agent_release all: true` also drops a retained reviewer, and the prompt invites it

2027-01-02, raised from the memory `hrdr-agent-release-and-rebase-gotchas` (its
other half, the `git rebase -i` todo format on one machine, stays a machine
memory).

**Open:** the prompt's delegation section
(`crates/hrdr-agent/src/templates/delegate.md`, around "RELEASE FINISHED
SUB-AGENTS PROMPTLY") tells a main agent to call `agent_release` with its `id`
or `all: true`, and describes `all: true` as "release every finished sub-agent
whose report has already been delivered". In a coder → reviewer loop the
reviewer's report has been delivered too, so `all: true` drops the reviewer that
the next round needs — observed 2027-01-01, costing a re-spawn and the review
context. The tool's own description (`agent_release`) has the same ambiguity.

**What it would take:** a line in `delegate.md` (and, if clearer, the
`agent_release` tool description) saying that `all: true` also releases a
finished reviewer whose report is in, so release by `id` when a follow-up round
still needs that sub-agent and keep `all: true` for when nothing further is
expected.

**Evidence:** memory `hrdr-agent-release-and-rebase-gotchas` (global);
`crates/hrdr-agent/src/templates/delegate.md:84-103`.
