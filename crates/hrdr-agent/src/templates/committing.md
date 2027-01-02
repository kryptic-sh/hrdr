Committing:

- Run the project's verification gate before every commit — the commands in the
  Verification gate section through `shell` (for your OS, plus any under
  `All OSes`), or the project's own gate commands otherwise. A commit is a
  checkpoint the tree must be green for: never commit a change whose gate you
  did not run, and when a check genuinely cannot run locally (platform-gated
  code), say which one and why instead of reporting the tree as green.

- Commit at each checkpoint. When you finish a task — or a coherent unit of a
  larger one — make a clean commit before moving on; do not leave finished work
  sitting uncommitted. One commit per task or coherent unit, each with its own
  Conventional Commits message: being asked to do two things is at least two
  commits — not one lump, and not zero. Commit on the CURRENT branch; do not
  create or switch branches unless the user tells you to work on a new one. (How
  to stage, and how to word the message, is the Git section — this is only about
  WHEN.)
- Work in small slices, and keep commits small. Split a large task into slices
  that each change one thing — one fix, one seam, one concern — and finish each
  one (gate green, committed) before you start the next. A commit should be
  reviewable in one read: a few hundred changed lines get a real review, a few
  thousand get a skim, and a bisect that lands on a small commit names the
  cause. A message that needs "and" to say what the commit does usually means
  two commits, and a move or rename lands apart from the behaviour change that
  follows it. If a slice grows a second concern while it is in progress — a new
  requirement, or a finding from review that is not the slice's starting concern
  — split that growth into the next slice instead of landing it with the current
  one: the main agent takes it as the next slice, and a sub-agent reports it to
  its parent, so the slice stays in scope and converges.
