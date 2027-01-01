#!/usr/bin/env node
// A scripted OpenAI-compatible model server for the terminal-UI screenshot
// tapes (scripts/tui.tape and scripts/sub-agents.tape). scripts/screenshots.sh
// starts it next to a throwaway home whose config.toml points a `mock` provider
// at it, so the real `hrdr` binary runs the demo sessions with no network and no
// API key.
//
// Usage: node scripts/demo-model-server.mjs <tui|sub-agents> <port-file>
//
// It binds an ephemeral port on 127.0.0.1 and writes the port into <port-file>.
// Routes:
//   GET  /v1/models             the model list the startup health probe expects
//   POST /v1/chat/completions   the scenario's scripted SSE turn; once the
//                               scripted main turns are spent, a `sub-agents`
//                               stream answers with a partial reply and holds the
//                               connection open so its sub-agent stays running
//   anything else               200 OK, empty

import { writeFileSync } from "node:fs";
import { createServer } from "node:http";

const SCENARIOS = ["tui", "sub-agents"];
const [scenario, portFile] = process.argv.slice(2);
if (!SCENARIOS.includes(scenario) || !portFile) {
  console.error("usage: demo-model-server.mjs <tui|sub-agents> <port-file>");
  process.exit(2);
}

/// The session counters a demo turn shows in the status line and its stats
/// line, in the OpenAI streaming usage shape.
const USAGE = {
  prompt_tokens: 12_460,
  completion_tokens: 807,
  prompt_tokens_details: { cached_tokens: 9_216 },
  completion_tokens_details: { reasoning_tokens: 320 },
};

const SHELL_ARGS = {
  command: "sh tests/retry_backoff.test.sh",
  description: "run the retry backoff test",
};

/// The demo session's tracker: what the `todo_create` call adds, in order.
const TODOS = [
  { content: "run the retry tests", status: "in_progress" },
  { content: "review retry.rs", status: "in_progress" },
  { content: "fix the backoff ordering", status: "pending" },
  { content: "re-run the suite", status: "pending" },
  {
    content: "land the fix",
    status: "completed",
    evidence: "cargo test -p hrdr-llm retry: 12 passed",
  },
];

/// The two parallel delegations the scene's second main turn asks for: one runs
/// the retry tests as a write-capable `coder`, one reviews the module as a
/// read-only `reviewer` — a write-capable sub-agent holds its working tree
/// alone, so the pair runs in parallel only in different roles.
const DELEGATIONS = [
  {
    agent: "coder",
    description: "run the retry tests",
    prompt: "Run the retry tests in tests/ and report what fails.",
  },
  {
    agent: "reviewer",
    description: "review the retry module",
    prompt: "Review crates/hrdr-llm/src/retry.rs for the backoff ordering bug.",
  },
];

/// The reasoning and answer the failing-test turn streams before its shell
/// call, then the explanation once the test's output is back.
const TUI_REPLIES = [
  {
    reasoning:
      "Read the retry module and compare it with the failing assertion.",
    text:
      "I read `crates/hrdr-llm/src/retry.rs`. The backoff is computed from the " +
      "**attempt index before** it is incremented, so the first retry waits " +
      "`0ms`:\n\n- first retry: `0ms`\n- second retry: `100ms`\n\nI'll fix the " +
      "ordering and re-run the test.",
    tools: [{ name: "shell", args: SHELL_ARGS }],
  },
  {
    reasoning: "The test output shows the first retry waiting no time at all.",
    text:
      "`first_retry_waits` wants `100ms` and got `0ms`: the delay is taken from " +
      "the attempt counter before the counter is bumped. With the ordering " +
      "fixed the retries wait `100ms`, `200ms` and `400ms`.",
  },
];

/// The sub-agents scene's main turns: plan the work on the todo list, delegate
/// the two parallel sub-agents, then say what is running while their streams
/// stay held open.
const SUBAGENTS_REPLIES = [
  {
    reasoning: "Split the retry fix into parallel work and track it.",
    text:
      "Splitting it: one agent runs the retry tests, one reads the module.",
    tools: [{ name: "todo_create", args: { items: TODOS } }],
  },
  {
    reasoning: "Hand the tests and the review to two sub-agents at once.",
    text: "Running the tests and the module review in parallel.",
    tools: DELEGATIONS.map((args) => ({ name: "agent", args })),
  },
  {
    reasoning: "Both delegations are running; wait for their reports.",
    text:
      "Both sub-agents are running — I'll fold their reports in when they " +
      "finish.",
  },
];

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/// One `chat.completion.chunk` SSE frame.
function frame(delta, finishReason = null) {
  return JSON.stringify({
    choices: [{ index: 0, delta, finish_reason: finishReason }],
  });
}

function writeFrame(res, payload) {
  res.write(`data: ${payload}\n\n`);
}

/// The role frame every stream opens with.
function writeRole(res) {
  writeFrame(res, frame({ role: "assistant" }));
}

/// The usage frame the client reads its token counters from.
function writeUsage(res) {
  writeFrame(res, JSON.stringify({ choices: [], usage: USAGE }));
}

/// A tool-calls delta carrying every call of the round in one frame.
function writeTools(res, tools) {
  const calls = tools.map((tool, index) => ({
    index,
    id: `call_${index}`,
    type: "function",
    function: { name: tool.name, arguments: JSON.stringify(tool.args) },
  }));
  writeFrame(res, frame({ tool_calls: calls }));
}

/// Stream one scripted reply to completion: a thought, the text, the calls of
/// the round when it makes any, its finish reason, usage and `[DONE]`.
async function streamReply(res, reply) {
  // A client that drops mid-stream makes a later write emit `error`; without a
  // listener that raises unhandled and takes the server down.
  res.on("error", () => {});
  res.writeHead(200, {
    "Content-Type": "text/event-stream",
    "Cache-Control": "no-cache",
    Connection: "close",
  });
  writeRole(res);
  if (reply.reasoning) {
    await sleep(80);
    writeFrame(res, frame({ reasoning_content: reply.reasoning }));
  }
  if (reply.text) {
    await sleep(120);
    writeFrame(res, frame({ content: reply.text }));
  }
  await sleep(80);
  if (reply.tools?.length) {
    writeTools(res, reply.tools);
    writeFrame(res, frame({}, "tool_calls"));
  } else {
    writeFrame(res, frame({}, "stop"));
  }
  writeUsage(res);
  writeFrame(res, "[DONE]");
  res.end();
}

/// Stream a sub-agent's partial reply and hold its stream open: the agent is
/// genuinely mid-turn, so the session shows it running until the tape ends.
function holdSubagent(res) {
  // Same as `streamReply`: the held stream's keep-alive tick and its close
  // race, and a write after the client hung up must not crash the server.
  res.on("error", () => {});
  res.writeHead(200, {
    "Content-Type": "text/event-stream",
    "Cache-Control": "no-cache",
    Connection: "close",
  });
  writeRole(res);
  writeFrame(
    res,
    frame({ reasoning_content: "Reading the retry test and the backoff code." }),
  );
  writeFrame(res, frame({ content: "Checking the retry backoff ordering now." }));
  const keepAlive = setInterval(() => {
    res.write(": keep-alive\n\n");
  }, 5_000);
  res.on("close", () => clearInterval(keepAlive));
}

const replies = scenario === "tui" ? TUI_REPLIES : SUBAGENTS_REPLIES;
let mainCalls = 0;

/// Whether a chat request is one of the sub-agents' own turns: its only user
/// message is the delegation prompt, where the main session's carries the
/// scene's prompt and tool results.
function isSubagentRequest(body) {
  if (scenario !== "sub-agents") {
    return false;
  }
  const messages = body?.messages ?? [];
  return messages.some(
    (message) =>
      message?.role === "user" &&
      DELEGATIONS.some(({ prompt }) => String(message.content).includes(prompt)),
  );
}

const server = createServer((req, res) => {
  const chunks = [];
  req.on("data", (chunk) => chunks.push(chunk));
  req.on("end", () => {
    const path = (req.url ?? "").split("?")[0];
    if (path.endsWith("/models")) {
      const body = JSON.stringify({
        object: "list",
        data: [{ id: "mock-model", object: "model" }],
      });
      res.writeHead(200, {
        "Content-Type": "application/json",
        "Content-Length": Buffer.byteLength(body),
        Connection: "close",
      });
      res.end(body);
      return;
    }
    if (!path.endsWith("/chat/completions")) {
      res.writeHead(200, { "Content-Length": 0, Connection: "close" });
      res.end();
      return;
    }
    const raw = Buffer.concat(chunks).toString();
    let body = null;
    try {
      body = JSON.parse(raw);
    } catch {
      // A body that does not parse is answered like any later turn.
    }
    if (isSubagentRequest(body)) {
      holdSubagent(res);
      return;
    }
    const reply = replies[mainCalls];
    mainCalls += 1;
    if (reply) {
      streamReply(res, reply);
    } else {
      // Every scripted turn is spent: a trivial valid reply so nothing hangs.
      streamReply(res, { text: "Done." });
    }
  });
});

server.listen(0, "127.0.0.1", () => {
  writeFileSync(portFile, `${server.address().port}\n`);
});
