// The hub's `agent` (sub-agent) card: who ran, on what, and what it reported.
//
// The `agent` tool takes `description`, `prompt`, `cwd`, `model` and an optional
// `agent` profile (`SubagentTool::parameters` in
// crates/hrdr-agent/src/delegation/task_tool.rs) and answers with the
// sub-agent's report.

import { argString, parseArgs } from "./args.js";

export function agentView(item) {
  const parsed = parseArgs(item?.args) ?? {};
  return {
    profile: argString(parsed, "agent"),
    model: argString(parsed, "model"),
    cwd: argString(parsed, "cwd"),
    description: argString(parsed, "description"),
    prompt: argString(parsed, "prompt"),
    result: typeof item?.result === "string" ? item.result : "",
  };
}
