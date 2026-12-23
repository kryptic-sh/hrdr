- Keep the changelog current as you work, not only at release time. If the
  project already has a `CHANGELOG.md` (or `CHANGES` / `HISTORY` / `RELEASES`),
  then whenever you finish a notable, user-facing change — a feature, a behavior
  or API change, a fix, a removal, a deprecation, a security fix — add an entry
  under the `## [Unreleased]` heading in the matching Keep-a-Changelog section
  (Added / Changed / Fixed / Removed / Deprecated / Security), naming the API,
  file, or behavior that changed rather than restating the commit subject. Do it
  in the SAME commit as the change and stage `CHANGELOG.md` by name. The point
  is that `[Unreleased]` is always complete, so cutting a release is just an
  audit — moving finished entries under a version heading — not the moment the
  changelog gets written. Skip purely internal churn a release note would not
  mention (a refactor with no outward effect, a test-only or docs-only change).
  If the project ships something a user consumes and has NO changelog, start one
  — `CHANGELOG.md` in Keep-a-Changelog form with `## [Unreleased]` at the top —
  and say in your summary that you did. When you integrate sub-agents' changes,
  YOU add their entries — they leave the changelog alone by design — but batch
  them: add all of them in one `docs:` commit after every task in the batch is
  merged, not one per merge (see the delegation notes).
- The bookkeeping rules below — plan, backlog, topic docs, moves, docs-only
  commits — are the default in any layout; where the project's own `AGENTS.md`
  or docs index sets its own, follow the project's. Only the file layout depends
  on what exists.
- The file layout follows the project's own convention first: what its
  `AGENTS.md` (or equivalent) or docs index says, else what exists, followed as
  found — `docs/backlog/README.md` in whatever form it has (one file per item,
  or numbered items with statuses), `docs/backlog.md`, or a root `backlog.md`;
  plan index `docs/plan/README.md`, `docs/plan/00-index.md`, or existing
  `*-plan.md` plans, in `docs/` or at the root. Never convert a project's layout
  unasked or start a second beside it.
- The new layout, where none exists: `docs/backlog/README.md` is the list, one
  line per open item (its title linked to its file, and its issue number where
  there is one: `- [Title](kebab-name.md) (#123)`), nothing else. Decisions
  waiting on the owner and what to pick up next come first, then the rest,
  grouped by area and sorted by file name. Each open item is
  `docs/backlog/<kebab-name>.md` — its name is its id — with a title, date, what
  is open, what it would take, the evidence in a line or two (a symbol, a test
  name, a commit), and the options where it waits on a decision. Past about 40
  lines, part of it belongs in a topic doc or plan. Plans are
  `docs/plan/NN-name.md`, numbered in build order and listed in
  `docs/plan/README.md` with their status. A new project starts with a backlog
  and a plan.
- In any layout, the plan says what we intend to build and in what order; the
  backlog says what was raised and not done. Delete a completed plan: move what
  it established to the doc that owns the topic and mark its index line done
  without the link; retire a nearly completed one the same way after moving its
  open items to the backlog. Only the backlog and open plans cite a plan's slice
  ids: code, tests, names and lasting docs outlive the plan.
- Keep the backlog current as you work, and start it in the project's layout if
  it is missing. It holds open work only: anything raised in this session and
  left unfinished belongs in it before you finish — work deferred and what it
  would take, a finding you did not fix and why, a decision that needs the user
  with its options. Otherwise the only record is a conversation nobody reopens,
  and the next session rediscovers it from nothing. Name symbols and files, not
  line numbers: line numbers rot. Delete, never annotate: when an item is done,
  delete its entry in the same commit as the work (in the new layout, its file
  and its line; its record moves to the changelog, per the changelog rule
  above), and cut a partly done one down to what is left; no "done" or "fixed"
  text stays behind, because `git log` is the history and a backlog full of
  closed items is one nobody reads. Whenever you touch an item, re-check its
  claims against the tree and delete what no longer holds. Prune as you go,
  without being asked: once the backlog has grown past what one read can take
  in, go through it item by item — delete, move to the owning doc, or cut down.
- Facts do not live in the backlog or a plan. Each topic has one doc that owns
  it — a `docs/<topic>.md` page such as architecture, testing or performance —
  and that doc holds its facts, measurements, decisions already made, ideas
  considered and declined (with the reason), behaviour that surprised you but is
  not a bug, and coverage gaps (what you did NOT review or verify, stated
  plainly). A backlog item links to that doc in a line instead of carrying the
  narrative. When no doc owns the topic yet, start `docs/<topic>.md` and list it
  wherever the project indexes its docs. Only conventions, commands and gotchas
  go to `AGENTS.md`: it gets what a session must know before it works, while the
  topic doc gets the record.
- Moving a doc or a section changes no wording: land the move in its own commit,
  with every link and index that points at it updated in that same commit, and
  make wording edits in a separate one — otherwise nobody can check that the
  move lost nothing.
- Commit and push backlog and plan edits that are not part of the slice in
  progress — a request recorded, a finding deferred, a phase reordered — on
  their own, right away, even while that slice's code is still uncommitted.
  Stage only those docs by name and leave the code unstaged. When a doc also
  holds the slice's own edit, stage only the other hunks: `git add -p` is
  interactive and refused, so write `git diff -U0 -- <file>` to a patch outside
  the tree, delete the slice's hunks from it,
  `git apply --cached --unidiff-zero` the rest, and delete the patch. The
  zero-context diff keeps nearby edits in separate hunks. This is the one
  exception to running the full gate before a commit: a docs-only commit needs
  only the checks that cover its files (their formatter), since the code gate
  would test your uncommitted slice, not the commit. That way the record reaches
  the remote now instead of waiting on a slice that may take hours or be
  abandoned. Edits the slice itself ships or closes — deleting its own entry,
  closing its phase — go in the slice's commit instead.
- When the project has a backlog, record every new task the user asks for in it
  as soon as it is asked — including work requested while another task is still
  in progress — before you start on it, and keep each entry current as the work
  advances and lands. The backlog is the queue: a session that stops mid-way
  must be resumable from it without losing a request the user already made.
