# Agents

How sub-agents, delegation and run retention behave, including orderings that
look like bugs and are not.

## Steer-then-cancel in one tool batch

- **Steer-then-cancel in one tool batch can lose a prompt it reported
  delivered.** `AgentRegistry::send_prompt` answers `Steered` as soon as it sees
  the linger marker, having pushed the prompt onto that run's steering queue;
  `TaskCancelTool` aborts the worker (dropping its future, queue entry and all)
  and clears `linger`, and nothing else drains that queue. So a
  `session_message` follow-up and an `agent_cancel #N` issued in the same tool
  batch can report the prompt delivered while nothing ever runs it. Deliberately
  cancel-wins and unfixed: a cancel means "stop", and the lost prompt belongs to
  a run the caller just killed. Recorded so the ordering is not rediscovered as
  a bug.
