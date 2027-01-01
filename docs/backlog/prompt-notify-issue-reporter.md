# The prompt never tells an agent to tell an issue's reporter when its fix lands

2027-01-02, raised from a memory (`notify-issue-reporter-on-fix`) that should
not have to be a per-machine habit.

**Open:** when work fixes a user-reported GitHub issue, nothing in hrdr's system
prompt (`crates/hrdr-agent/src/templates/`) says to post a summary comment on
that issue and notify the reporter — so the behaviour lives only in one
machine's memory and is missed on the next issue. The prompt's
`base.md`/`write_main.md` cover drafting in the user's voice and posting
approved drafts from a file, but not this step.

**What it would take:** a short rule in the system prompt (likely `base.md`
beside the commit/push guidance, or where review/comment drafts are described):
when a change fixes a user-reported issue, add a `todo_create` item for the
issue comment from the start and, once the fix has landed and been pushed, post
a summary comment on that issue (what was wrong, what changed, how to use it,
what was verified and on which platform, what is still owed), drafted in the
user's voice and posted from a file. Keep it general — it must apply to any
project, not just one repo.

**Evidence:** memory `notify-issue-reporter-on-fix` (global); no match for
"reporter"/"issue comment" in `crates/hrdr-agent/src/templates/*.md`.
