# `hrdr run` output hides why a call failed and joins messages

2026-12-26.

**Open:** gaps met while driving coders and reviewers with `hrdr run`
(`run_headless` in `apps/hrdr/src/headless.rs`):

- **A failed tool call prints only `✗ <tool>`.** The reason is in
  `AgentEvent::ToolEnd` and is dropped, and `hrdr run` saves no session, so it
  cannot be looked up later. One short line of the error would do.
- **Text before and after a tool call is joined without a line break** on stdout
  ("…the running job.Reading the diff"), because each `AgentEvent::Text` is
  printed as it comes. This also puts a heading such as `BLOCKERS` in the middle
  of a line, where a script does not find it.
- **A run stopped from outside leaves no result.** Two reviews stopped by
  `timeout` after several minutes had printed no findings, and there is no
  session to resume: `hrdr run` is `Persistence::Ephemeral` and saves nothing by
  the [agent-seam](../plan/agent-seam.md) decision. A last request for a summary
  when the run is asked to stop would keep the work.
- **A run whose answer never came ends as a success.** The model used up the
  output limit with reasoning alone: the run printed "response truncated at the
  output limit" and ended with `completed` and exit 0. Either go on once, or an
  exit code of its own.
- **A usage limit ends the run at once** (429, exit 5), although the message
  names the time when it resets.

Related: [headless-review-ergonomics](headless-review-ergonomics.md).
