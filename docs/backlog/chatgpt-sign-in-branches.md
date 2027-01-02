# ChatGPT sign-in: reviewed branches waiting for CI

2027-01-02

**Open:** six stacked pull requests, all reviewed to no blockers and no nits,
none on `main`. Bottom to top: #69 `ci-path-tests`, #70 `error-redaction`, #72
`endpoint-display`, #67 `rustls-graviola`, #68 `chatgpt-sign-in`, #71
`chatgpt-requests`. The plan for #67, #68 and #71 is
`docs/plan/chatgpt-sign-in.md` on those branches.

**CI, started by hand with `gh workflow run ci.yml --ref <branch>`:**

- Run 53260274093 on `endpoint-display` (`4d013d0`) covers #69, #70 and #72. Its
  verdict is still owed. Green means that the three can land, #69 first.
- `chatgpt-requests` (`700e11a`) does not compile. In
  `crates/hrdr-agent/src/chatgpt_plan/send.rs`, `strip_reasoning` takes a slice,
  so `Arc::make_mut(&mut self.messages)` infers `Arc<[_]>`. Add
  `.as_mut_slice()`, get it reviewed, and run CI on that branch, which covers
  the whole stack. More errors can follow, as clippy and the tests of
  `hrdr-agent` have not run on it.
- On their own, `rustls-graviola` and `chatgpt-sign-in` passed all nextest tests
  on Linux and macOS. The failures left there were the two macOS ones that #69
  fixes, and a lock file, since fixed. Windows has no verdict.

**What it takes after that:**

1. The interface slice: "Continue with ChatGPT", accounts, plan use, sign-out.
   It shows `printable_url` and never `authorize_url`, and awaits `sign_out` and
   `wait_for_chatgpt_refreshes` on quit. After a sign-in or sign-out it sets the
   model ref again, refreshes the model list, and uses the plan's one
   default-model rule.
2. The slice that removes the old login, the catalog pin and its docs, and adds
   the changelog entries: `Breaking` for the login and for processors that
   graviola does not support, and the prompt cache fix.
3. A review of the whole migration, one live test, then it lands together.

**The live test:** requests with `additional_tools` and without tools; several
tool rounds with replayed reasoning; cache hits across them and a new
`session-id` after `/clear`; a session resumed from the old login and one from
xAI (note the exact refusal code); an account switch; `/compact` and a `/model`
switch that compacts; an image after a tool round; a sub-agent; a `401` with its
refresh; a rebirth during a refresh; a cache hit on the old login; and whether a
revocation ends one token or the whole grant.

**Waiting on the owner:** the yes to merge #69, and whether the live test may
run on their machine with a binary built by CI.
