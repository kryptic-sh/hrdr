# The todo tools allow only one `in_progress` item

2027-01-01

Owner report (2027-01-01): a `todo_update` call that marked a second item
`in_progress` was refused
(`more than one item would be in_progress — keep one in_progress and move the others to pending in the same call`).
With parallel slices and sub-agents running at once, several items are genuinely
active, so the single-active rule is wrong and should go.

**Where it lives:** the refusal is the `in_progress.len() > 1` check at the end
of the validation in `crates/hrdr-tools/src/tools/todo.rs`, with its guidance
text; the rule is also stated in the `STATUS_DESCRIPTION` and `todo_update`
description in the same file and in `docs/tools.md` ("Whole or nothing" bullet),
and pinned by tests in `todo.rs`.

**What it would take:** drop the refusal (and its dead guidance helper), let
`todo_create` and `todo_update` leave any number of items `in_progress`, reword
the three descriptions and `docs/tools.md`, and rewrite the tests that assert
the refusal into tests that assert several `in_progress` items are accepted.

**Open question:** nothing else in the harness reads "the one in_progress item"
(checked: the turn-end nudge and `todo_list` do not), so no other caller needs
changing — the coder should confirm before landing.
