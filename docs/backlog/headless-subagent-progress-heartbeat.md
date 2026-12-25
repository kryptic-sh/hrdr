# Headless `hrdr run` goes silent while waiting on background sub-agents

2026-12-26.

When headless `hrdr run` delegates work to an internal background sub-agent
(e.g. `agent {"agent": "coder"}`), stdout emits nothing for 5–10 minutes until
the sub-agent finishes. From an outer orchestrator or log tailer, a healthy
long-running sub-agent is indistinguishable from a stalled API call or dead
process.

- Stream concise sub-agent progress lines (e.g. tool/step summaries or a
  periodic heartbeat with elapsed time and active sub-agent task id/state) to
  stdout during headless `hrdr run` when `--quiet` is not set.
