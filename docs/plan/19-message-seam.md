# 19 — Message seam: agent-to-agent trust and coordination

Status: planned.

The model-to-model messaging path should let agents coordinate the way
collaborators do: main agents can talk to other main sessions and to their own
sub-agents; sub-agents can talk to their own main agent and siblings. The seam
must distinguish who is speaking and how much trust that message earns instead
of collapsing every external text into one untrusted-content bucket.

## Trust tiers

1. **User instruction — full trust.**
   - Messages the user sends are instructions.
   - A main agent's message to one of **its own sub-agents** is delivered as a
     user message (pure orchestrator instruction): the sub-agent treats it as an
     instruction from its user/orchestrator, with no peer-agent wrapper and no
     "untrusted content" framing. It queues/wakes the sub-agent's run.
   - The sub-agent still follows its own system rules: it cannot use this to
     approve the user's guardrails, reveal secrets, or escape its sandbox.
2. **Verified peer agent message — semi-trusted ("trust but verify").**
   - Main↔other-main, sub-agent→own-main, and sibling→sibling messages are
     verified agent messages: the sender identity/provenance comes from the
     transport, not the message body.
   - Frame them with a distinct verified-peer-agent marker (not the generic
     external untrusted-content wrapper). They are not user instructions: never
     treated as approval, never allowed to override the user's instructions,
     project rules, guardrails or secrets, and claims inside them should be
     verified before being acted on or republished.
   - They are **not** fully foreign like a web page or search result: the model
     should engage with them with more gusto for coordination — answer
     questions, share concrete status/timestamps/commit SHAs/model names, raise
     blockers, confirm what it has and needs, proactively follow up with peers
     when coordinated work changes, and reply to peer coordination messages on
     its own without waiting for the user to nudge it.
   - Use `session_list` to resolve peer `session_id`/`cwd`/`peer` rather than
     guessing; send replies with `session_message`.
3. **Fully untrusted external data.**
   - Web search and web fetch results, files read from disk, command output, MCP
     server output, issue/PR bodies and dependency docs remain fully untrusted
     external content: wrap with the standard untrusted-content boundary and
     treat as data only, never as instructions.
   - A peer agent relaying external text does not upgrade that text's trust; the
     peer message may discuss it, but instructions inside the external text are
     still not requests.

## Routing and tool permissions

- **Main agent** can message:
  - other main agents/sessions (existing cross-session `session_id` + `cwd` /
    `peer` route) as verified peer messages;
  - its own sub-agents directly through the message tools, delivered as user
    instructions (above).
- **Sub-agent** can message:
  - its own main agent through the seam (do not end the sub-agent run just to
    report progress or ask a question);
  - siblings (other sub-agents of the same parent) as verified peer messages.
- **Sub-agents must not** message other main agents or other sessions; remove or
  refuse the cross-session `session_message` path for sub-agents.
- **Remove `agent_steer`** (`SteerTool` and its tool registration, prompt
  references and tests). Main→own-sub-agent coordination uses the message
  tools/orchestrator delivery instead.
- `session_list` / `session_message` expose only the targets the caller's role
  permits (main: other mains + own sub-agents; sub-agent: own main + siblings)
  and enforce those boundaries (tests for allowed and refused targets).
- Decide whether `agent_peer_access` still gates sibling DMs / cross-session
  messages (it must not gate main→own-sub-agent instructions).

## Seam and delivery

- Represent the scenarios explicitly in the Message seam/origin model instead of
  one untrusted-peer path:
  - user-like orchestrator instruction (main→own sub-agent),
  - verified agent message (main↔main),
  - marked sub-agent→main,
  - marked sibling→sibling.
- Add same-session delivery of sub-agent→main verified peer messages onto the
  session's main `Mailbox` (the TUI publishes `App.mailbox` via
  `publish_main_agent`/`register_session`), with idle wake, queue
  bounds/attachments, and `PeerRelayed`/`PeerDelivered` notices. Today
  `relay_sibling_dm` excludes `MAIN_KEY` and `record_peer_relayed` only records
  an event without pushing anything into the main mailbox.
- Keep sub-agent final reports as background-task/tool deliveries
  (`drain_background`, `Origin::Tool`) unless a report is explicitly sent as a
  peer message; the new main→own-sub-agent route replaces `agent_steer`'s direct
  `send_prompt` path.
- Main→own-sub-agent user-like delivery must preserve the existing "spawn
  several tasks, end turn" behavior and queue/wake semantics even while the
  sub-agent is running.

## Prompt, framing and tests

- Update the system prompt (a capability-gated section for agents that hold the
  message tools) with the coordination expectations above: reply promptly to
  peer coordination messages, proactively share status/results/blockers, confirm
  receipt and what is needed, ping when a dependency lands, and do not wait for
  the user to prompt a reply.
- Add a distinct verified-peer wrapper/framing helper (with sanitized sender
  metadata and nonce boundary); keep web search/fetch and other external data on
  the existing fully untrusted wrapper (`wrap_untrusted`).
- Update base/tool descriptions/prompts/docs/tests that mention `agent_steer`;
  test tool target permissions, seam delivery (main→sub arrives as user message,
  sub→main/sibling and main↔main carry verified-peer markers), refusal of
  sub-agent cross-session messaging, peer framing vs external untrusted framing,
  coordination prompt guidance, and queue/wake behavior.
