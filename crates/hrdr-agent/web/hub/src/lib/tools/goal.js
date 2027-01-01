// The hub's `goal_*` card: the goal text, its state and the verb that set it.
//
// The goal tools word their own state (`goal set: …`,
// `goal set (replaced the earlier goal): …`, `goal paused: …`,
// `goal resumed: …`, `goal cleared: …` with a `reason:` line, and
// `goal_show`'s `○ pending: …` / `⏸ paused: …` / `(no goal)`).

import { argString, parseArgs, splitLines } from "./args.js";

const GOAL_VERBS = {
  goal_set: "set",
  goal_show: "show",
  goal_pause: "pause",
  goal_resume: "resume",
  goal_clear: "clear",
};

/** The `goal_*` card: the goal text, its state and the verb that set it. */
export function goalView(item) {
  const name = item?.name || "";
  const parsed = parseArgs(item?.args) ?? {};
  const result = typeof item?.result === "string" ? item.result.trim() : "";
  const verb = GOAL_VERBS[name] ?? "show";
  const view = {
    verb,
    content: "",
    state: "",
    reason: "",
    note: "",
    result,
  };
  if (verb === "set") {
    view.content = argString(parsed, "content");
    view.state = "pending";
  }
  const lines = splitLines(result);
  const head = lines[0] ?? "";
  let match;
  if ((match = /^goal set( \(replaced the earlier goal\))?: (.*)$/.exec(head))) {
    view.content = view.content || match[2];
    view.note = match[1] ? "replaced" : "";
    view.state = "pending";
  } else if (
    (match = /^(goal|the goal is already) (paused|resumed|active): (.*)$/.exec(
      head,
    ))
  ) {
    view.state = match[2] === "paused" ? "paused" : "pending";
    view.note = match[1].startsWith("the goal") ? match[2] : "";
    view.content = match[3];
  } else if ((match = /^goal cleared: (.*)$/.exec(head))) {
    view.state = "cleared";
    view.content = match[1];
  } else if ((match = /^[○⏸] (pending|paused): (.*)$/.exec(head))) {
    view.state = match[1];
    view.content = match[2];
  }
  const reason = lines.find((line) => line.startsWith("reason: "));
  if (reason) {
    view.reason = reason.slice("reason: ".length);
  }
  if (/^\(no goal\)$/.test(head)) {
    view.note = "no goal";
  }
  return view;
}
