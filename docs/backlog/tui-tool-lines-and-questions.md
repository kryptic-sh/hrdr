# Tool summaries and the question page hide what matters

Raised 2026-12-27. Proposed to the owner, not confirmed yet.

**Open, tool summaries** (`ActivitySummary` in
`crates/hrdr-transcript/src/activity.rs`):

- a long command shows only `running 1 command`, with no name and no time;
- a command that a guardrail blocked reads `✗ Ran 1 command`;
- a command that ended with status 3 counts under a green tick;
- no key opens a single block, only a click, or `/verbose` for all of them.

Proposed: `⣾ Run the slow migration check · 34s`,
`✗ blocked by guardrail: git reset --hard`, `✓ ran 2 commands (1 exited 3)`, and
a key for the last group, whose agreed wording has only counts (the hub's side
of it landed with [transcript-core](../plan/transcript-core.md) Slice 6 part 1).

**Open, questions** (`draw_ask_modal` in `ui/modals.rs`, `ask_key` in
`app/ask.rs`):

- the page covers the transcript, also the text that explains the question;
- a long option is cut and cannot be read to its end;
- with a draft in the box `Enter` adds a newline, while the hint says that it
  picks;
- afterwards the transcript says `✓ Asked 1 question`, without question or
  answer.

Proposed: a panel above the input, options that wrap, `Enter` picks once an
arrow key was used, and `✓ asked: Which database…? → SQLite, one file…`.
