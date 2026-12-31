# Repository playbook

Use this when a `repo` target reports new issues or pull requests matching its
filters.

## What a repo watch covers

- `include_issues` and `include_prs` choose which new items are reported.
- `authors` limits to those logins (empty means anyone other than the user);
  `labels` limits to items carrying all of those labels; `state` defaults to
  `open` (`open`, `closed` or `all`).
- A `repo` target never reports the user's own items as new: self-authored
  issues and pull requests are suppressed. To follow the user's own pull
  requests for reviews, comments, CI and mergeability, use a `mine_prs` target
  or a `pr` target on one specific pull request — both report activity from
  others on those PRs.
- Existing open issues are not replayed as new: `nurture_arm` records the cursor
  on first poll. To inspect existing work, use `gh` directly or the skill on a
  specific `issue`/`pr` target.

## New-item thresholds

A repo watch can be noisy, so triage before engaging:

- **Always look:** the item mentions the user or their team, is assigned or
  labelled for them, is a security or data-loss report, or clearly matches the
  repository's issue template and an existing owner request.
- **Triage quietly:** a new item matching a filter that needs no reply yet (a
  feature request, a question already answered in docs, a duplicate) is recorded
  and acked when it is low priority; report a short summary rather than replying
  to every one.
- **Ask the owner before engaging:** a new item that needs a roadmap, pricing,
  scope or policy decision, or that looks like a test, spam, a duplicate of an
  owned workstream, or a security report in public.
- **Batch floods:** if several items arrive together from one author or one
  topic, handle the group once, not each item separately; leave the group's
  events unacknowledged until the batch is handled.

## Replying and triage on a repo watch

- Read each item's full body and thread (`gh issue view` / `gh pr view`) before
  posting; never answer a new-item summary alone.
- On owned repositories (`[nurture] owned_repos`) apply the issue or PR
  playbook: label, assign or close only when the request and repository
  conventions allow it. External repositories are comment and review only.
- Draft in the user's first-person voice to a file and post from it
  ([`respond.md`](respond.md)); do not post duplicate replies.
- Ack items once handled or reported; leave unacknowledged any item waiting on
  the owner.

## Escalation

Escalate in the next report, with links and the reason, when:

- an item is security-sensitive, a conduct issue, or involves private data;
- the requested change would alter public behavior, a release, pricing or an API
  contract;
- the same issue keeps recurring or the watch is producing more noise than
  signal — propose tightening filters, a separate watch, or stopping it;
- an owned repository's process needs a decision the user has not given you.

## Keeping the budget small

Every target shares the per-watch request budget. Prefer one repository with
narrow filters over many broad repo targets, and check `nurture_status` when a
poll reports rate-limit pauses, skipped targets or errors. Split unrelated
repositories into separate watches.
