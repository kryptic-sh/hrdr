# `ask` blocks the turn; questions should be non-blocking and queued

2027-01-01

Owner request: questions the model asks should be **non-blocking**.

- The `ask` tool's result to the model is "the user was asked — no answer yet",
  and the model is told to **carry on with work that needs no user input** while
  the question is open.
- Open questions go into a **queue** the user answers when they are back (so the
  user can be "grilled" with all outstanding questions at once).
- When the user answers a question, the **answer is sent** to the agent that
  asked (as an asynchronous delivery — the turn it was asked in is long over),
  naming the question it answers.

Today `ask` blocks: `crates/hrdr-tools/src/tools/ask.rs` sends an `AskRequest`
(`AskKind::Question`, options, the question page) and awaits the user's answer
on a oneshot channel before the tool call returns; nothing else in the turn runs
meanwhile. The TUI does hold queued ask requests for display (`ask` queue in
`crates/hrdr-tui/src/app.rs`, the question page), and the answer is a blocking
reply to that one request.

## What it would take

- **Tool behaviour:** `ask` returns immediately with a tool result telling the
  model the question is queued for the user and that it should continue on
  independent work; no awaiting the answer. Keep the guardrail approval
  (`AskKind::Guardrail`) and ACP provider permission (`ProviderPermission`) asks
  **blocking** — they gate safety, not information.
- **A question queue:** each question gets an id (`question#N` from the session
  id counter), status (open / answered / dismissed), the asking agent, the text
  and options. The TUI (and hub PWA, same protocol) shows the open queue the
  user can work through; answering one delivers the answer.
- **Answer delivery:** answering a question delivers the answer to the agent
  that asked as an asynchronous message (user-origin, like a queued steer),
  naming the question id and its text so the model can place it; if the
  question's session/agent is gone, say so rather than dropping it silently. If
  the session is resumed while questions are open, the queue comes back
  (persisted with the session) — or the model is told they were dismissed.
- **Prompt:** tell the model in the `ask` tool description and the turn guidance
  that a question is queued, not answered: proceed with what it can and expect
  the answer later as a message.
- **Hub:** the PWA's ask page renders from the same queue (shared core / one
  protocol), so a user on the hub sees and answers the queued questions.
- Tests: `ask` returns the queued result immediately and the turn continues; the
  queue holds multiple questions; answering delivers the answer to the asking
  agent with its id; guardrail/provider asks still block; an open queue survives
  resume (or is reported dismissed).
