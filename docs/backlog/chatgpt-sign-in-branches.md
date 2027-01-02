# ChatGPT sign-in: the stack is written, its final review has open points

2027-01-02

**Open:** five stacked draft pull requests, bottom to top: #67
`rustls-graviola`, #68 `chatgpt-sign-in`, #71 `chatgpt-requests`, #73
`chatgpt-interface`, #76 `chatgpt-old-login`. Each slice is reviewed to no
blockers and no nits. They land together (owner). The plan is
`docs/plan/chatgpt-sign-in.md` on those branches.

**What it takes, in order:**

1. Fix the 2 blockers and 10 nits of the full review, listed in a comment on
   #76: a `/model` or a resume that moves a session with a launch key onto the
   plan, and two accounts with one email that look the same. Then the same
   review again.
2. Rebase on `main`. Expect a conflict in `hrdr-tools/src/secrets.rs` with #78:
   keep every file name of both sides.
3. CI on the top branch (`gh workflow run ci.yml --ref chatgpt-old-login`),
   which covers the whole stack. Run 53292185853 (`ce801b9`) has its verdict
   owed; so has the macOS job of 53287169578 on `chatgpt-interface`, which shows
   whether the linker warning's allow works. Linux and Windows passed for #73's
   earlier version.
4. The changelog entries and the live test, both in the comment on #76.

**Decided by the owner:** hrdr deletes the dead old login from `auth.json` after
the first sign-in through the new route, and our own pull requests up to #74 may
be merged once reviewed and green.

**Waiting on the owner:** the live test on their account with a binary built by
CI (two sign-ins, about 25 to 30 requests on the plan). Also their yes to merge
#78, a small fix on `main` that is reviewed clean and waits for CI
run 53292047101.
