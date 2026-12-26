# `hrdr run` output hides why a call failed and joins messages

2026-12-26.

**Open:** three gaps met while driving coders and reviewers with `hrdr run`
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
  session to resume. Saving the session is part of the session seam
  ([plan 28](../plan/28-agent-seam.md)); until then, a last request for a
  summary when the run is asked to stop would keep the work.

Related: [headless-review-ergonomics](headless-review-ergonomics.md).
