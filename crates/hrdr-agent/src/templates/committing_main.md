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
- Keep the plan next to the backlog: `docs/plan/00-index.md` lists one line per
  phase, linking to `docs/plan/NN-name.md` in build order. The plan says what we
  intend to build and in what order; the backlog says what was raised and not
  done. A new project starts with both. When a phase ships, move whatever it
  left undone to the backlog, delete the phase file, and mark its index line
  done without the link.
- Keep a backlog current the same way — `docs/backlog.md`, and start it if the
  project has none. Anything raised in this session and left unfinished belongs
  in it before you finish: work deferred, a finding you did not fix and why, a
  decision that needs the user, something considered and declined with the
  reason, and what you did NOT review or verify, stated plainly as a gap.
  Otherwise the only record is a conversation nobody reopens, and the next
  session rediscovers it from nothing. Name symbols and files rather than line
  numbers — line numbers rot — and when an entry is finally done, DELETE it
  rather than annotating it as finished; its record moves to the changelog (an
  entry under `## [Unreleased]` in the same commit as the work, per the
  changelog rule above), and a backlog full of closed items is one nobody reads.
- When the project has a backlog, record every new task the user asks for in it
  as soon as it is asked — including work requested while another task is still
  in progress — before you start on it, and keep each entry current as the work
  advances and lands. The backlog is the queue: a session that stops mid-way
  must be resumable from it without losing a request the user already made.
