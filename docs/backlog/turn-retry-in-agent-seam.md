# The turn retry has no place in the session seam

Raised 2026-12-26.

**Open:** the TUI starts a turn again that failed because of the provider
([how](../providers.md#starting-a-failed-turn-again)).
[agent-seam](../plan/agent-seam.md) moves turns, saving and the idle nudge into
a session host and does not mention the retry.

**What the plan has to say:**

- **Who holds it.** Today `TurnRetry` (`crates/hrdr-tui/src/app/turn_retry.rs`)
  and `failed_turn` in the session file. By design rules 3 and 5 all of it is
  the host's: the timer from slice 4.1 on, when the host launches the main
  turns, since `Submit` needs a message and a retry has none; the record from
  slice 4.2 on, when the TUI's save writer goes. Resume, fork and a clean exit
  drop the record, and those move to the host in slice 2.
- **A state for a turn that waits.** `SessionStatus` has `Idle`, nothing left to
  run, and `Waiting`, which will still report; it is neither. `last_turn` gives
  a client the message, but `FailureKind` has one `Provider` for what time can
  mend (`TurnFailure::Provider`) and what needs another key
  (`TurnFailure::Credentials`), and the next try time is nowhere. `hrdr-agent`
  already exports a `TurnOutcome` that carries the `TurnFailure`; the plan's new
  type has the same name.
- **Cancel.** `SessionCommand::Cancel` lets go of a turn that waits, also when
  none runs.
- **Switch.** `SwitchModel` (slice 4.4) tries the turn once at once, also when
  only the key is new, since the plan has no login.
- **Not in `hrdr run`,** which ends at a `Failed` turn (slice 1). Whether
  `hrdr mcp` and `hrdr acp` sessions retry is open: their caller asks for a
  result or is gone, and a try costs money while nobody looks.
- **The idle nudge** is the host's from slice 1 on. It has to stay quiet while a
  failed turn waits, as `waits_for_provider` keeps it now.
- **The hub.** The protocol step of slice 5.1 can carry the state as a field, in
  place of the text behind `HUB_FAILED_TURN_NOTE_PREFIX`.
  [hub-tui-parity](../plan/hub-tui-parity.md) owns the page and does not mention
  that note or its "Don't retry" button.

**What it takes:** a row "Turn retry" in the plan's table and a line in slices
4.1, 4.2 and 5.1; then the move, with the tests in `e2e/turn_retry.rs`.
