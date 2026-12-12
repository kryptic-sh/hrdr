# 09 — `ask`: a user-facing question with options

Status: **plan** (2026-12-12). Nothing implemented.

The main-agent half stands on its own; a sub-agent's ask needs the child→parent
direction of [01 — One messaging seam](01-messaging-seam.md).

## Goal

One tool the model can call to put a question with a few options in front of the
user and wait for the answer, instead of guessing or ending the turn to ask in
prose.

## Decisions (owner, 2026-12-12)

- **Main agent only.** Sub-agents do **not** get the tool. They ask through the
  messaging seam's child→parent direction once [01](01-messaging-seam.md) lands,
  and until then they put the question in their report and end the turn.
- **No parent↔child ask/answer tool pair.** That would duplicate the messaging
  seam, which already carries a message in both directions.
- **A full-page popup** lists the model's 2–5 options plus a fixed last option,
  "Chat about this". Picking the last returns "the user wants to talk about
  this" with the question echoed, so the model discusses rather than picking for
  them.
- **Esc / the popup's `[X]` cancels** rather than leaving the turn hanging. The
  modal's close rect is published as `App::modal_close`, like every other page.
- **Headless (`apps/hrdr run`, `models`) answers "no interactive user"**, so a
  model that calls it there learns there is nobody to ask.

## Open

- How a pending question reaches the frontend and back into the tool call (a
  tool round-trip with a wake, or an event the turn driver waits on).
- What an ask does to the turn's tool budget and to repeated calls in one turn.
- Whether the answer is remembered anywhere durable (a resumed session), or the
  question simply never survives the process.

Close the backlog's `ask` item when this ships.
