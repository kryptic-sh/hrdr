# Event taxonomy and reaction matrix

Every event in a `nurture_poll` or armed-watch report is one JSON object per
line with a stable `id`, `kind`, `repo`, `number`, `actor`, `url`, `timestamp`
and `summary`. Events whose actor is the user's own login are ignored by
default. Ack by `id` with `nurture_ack` after handling.

| Event kind            | Fires when                                                               | Reaction                                                                                                                                        |
| --------------------- | ------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `issue.comment`       | a non-self comment is added to a watched issue                           | Read the whole thread (`issue.md`); answer or triage on an owned repo, draft and post, or just ack when settled.                                |
| `issue.state`         | an issue closes, reopens, is labelled or assigned                        | Check whether it changes the user's work; no reply unless asked; close/assign only per owned-repo rules.                                        |
| `pr.comment`          | a non-self comment is added to a watched PR                              | Read the thread and diff (`pr.md`); reply when addressed; do not reply to noise.                                                                |
| `pr.review`           | a review is submitted, approved, changes-requested, commented, dismissed | Read the review and diff; address requested changes only when the request covers it; never merge automatically.                                 |
| `pr.review_comment`   | an inline review comment is added                                        | Read the thread and code; reply inline or fix when the request covers it.                                                                       |
| `pr.ci`               | the aggregate CI conclusion on the PR head changes                       | Read `gh pr checks` and failing logs; fix or report; rerun only a clear flake, never in a loop.                                                 |
| `pr.mergeable`        | mergeability changes between known values (conflict ↔ mergeable)         | Report conflicts; resolve only when requested; never force-push or merge automatically. GitHub's initial `unknown`/null read produces no event. |
| `pr.ready_for_review` | a draft PR becomes ready for review                                      | Prioritise; review when the request covers reviewing, otherwise report and ask.                                                                 |
| `pr.state`            | a PR closes, merges or reopens                                           | Report; merged/closed PRs stop need review replies; reopened ones resume the PR playbook.                                                       |
| `item.opened`         | a new issue or PR matches a `repo` or `org` watch's filters              | Apply the repo thresholds (`repo.md`): look when addressed to the user, triage quietly otherwise, batch floods, ask before engaging.            |
| `mention`             | a non-self comment mentions the user's login                             | Read the item and thread; prioritise; answer with the relevant playbook.                                                                        |
| `review_requested`    | the user is requested to review a PR                                     | Prioritise; review when the request covers it (see `pr.md`); otherwise report and ask.                                                          |

## Handling notes

- **Read the full context** for every reaction: the event summary is a pointer,
  never enough to reply or close.
- **Quiet events**: a no-change poll produces no event; a `pr.ci` event fires on
  any change of the aggregate CI conclusion on the PR head, including a change
  to or from `pending` (precedence `failure > pending > success > none`), while
  an unchanged conclusion stays quiet; a `pr.mergeable` event only follows a
  change between known values.
- **Self-authored activity** (actor equals the user's login) is ignored so a
  reply does not wake the session again.
- **One event per line**: parse JSONL line by line, skipping any line that does
  not parse — an armed watch's report ends with one non-JSON footline,
  `[watch #N is still listening …]`, while `nurture_poll`'s output is pure
  JSONL. An empty poll result means no pending events. Pending events are
  re-emitted until acknowledged, so a re-report is not a new event — check the
  ids and ack only after handling.
- **Stable ids** dedupe events across polls and re-arms; pass the exact ids from
  the report to `nurture_ack`.
