# Prompt on demand: move procedural guidance into built-in skills

Status: **planned, ready to start** — the built-in skill extraction mechanism
(`crates/hrdr-agent/src/builtin_skills.rs`, with `REQUIRED_TOOLS` gating and the
fingerprint guard) landed 2026-12-31 (`cdfaae8`), which is the prerequisite the
plan waited for. No slice is started.

_Plan — 2026-12-31_

The static templates for a main write agent total about 110 KB before
environment, memory, `AGENTS.md`, command listings and skill listings. On a
local model that is paid as slow initial prefill/TTFT on every session, whether
or not the task needs the detail. Move procedural guidance into built-in skills
that load on demand, while every safety and decision invariant stays always-on.

## Principles

- **Always-on is for invariants and triggers.** Card safety, truthfulness,
  untrusted-content, editing/deleting/dependency policies, verification
  requirements, and a one-line pointer telling the model which built-in skill to
  load before a kind of work stay in the prompt. Long procedures, checklists,
  examples and platform reference move into skills.
- **One home per rule.** A moved rule lives in the skill, never duplicated in
  the always-on prompt; the prompt says when to load the skill, and the skill's
  listing description repeats the trigger in one line.
- **No rule is lost to save bytes.** If a rule has no reliable trigger phrase
  (deleting, dependency choices), keep it resident; see `docs/prompt.md`.
- **Built-in skills gate on what the agent can do.** Reuse the built-in skill
  extraction and `REQUIRED_TOOLS` metadata; add a main-agent-only predicate for
  main-only procedures when a tool-name gate cannot express it. Keep the
  always-on prefix stable for local KV-cache reuse.
- **Measure, don't estimate.** Slice 5 records prompt bytes and a local-model
  TTFT comparison in `docs/prompt.md`; each slice records its before/after
  template bytes in the slice's commit body.

## Baseline (measured 2026-12-31 with `wc -c`)

Main-agent templates before any migration: `write.md` 35,211; `delegate.md`
17,447; `base.md` 14,847; `shell.md` 13,226; `write_main.md` 12,527;
`committing_main.md` 7,154; `messaging.md` 3,231; `memory.md` 1,954;
`committing.md` 1,604; `todo.md` 1,039; `goal.md` 487; `agents_md.md` 853.
Dynamic sections and project/user content are additional.

Re-measured 2027-01-01: `delegate.md` is 17,943 bytes; `write.md` 35,211,
`base.md` 14,847, `shell.md` 13,226, `write_main.md` 12,527 and
`committing_main.md` 7,154 are unchanged. Each slice measures its own before and
after bytes.

## Slices

1. **Delegating skill.** Move the procedural detail of `delegate.md` (17.4 KB)
   into a built-in `delegating` skill (`templates/skills/delegating/`, with
   references only where the content splits cleanly). Keep a compact always-on
   core in `delegate.md`: one writer per working tree, disjoint write sets,
   ownership/review loop, end-turn/wait rules, and a pointer to load
   `delegating` before planning delegation or choosing a model. Gate the skill
   on the `agent` tool through `REQUIRED_TOOLS` so sub-agents and agents without
   delegation do not list it. Update `docs/prompt.md` (decision), prompt
   listing/assembly tests and pinned spans; add a test that the skill is absent
   when `agent` is absent and the always-on template shrank. Measure
   before/after `delegate.md` bytes in the commit body.
2. **Git and committing skills.** Move the long mechanics of `write_main.md`
   (Git) and `committing_main.md` (changelog/push/commit detail) into built-in
   skill(s) (`git-workflow` for Git mechanics; `committing`/`releasing`
   references or a second bundle if cleaner), leaving the hard invariants
   always-on: explicit staging, never force-push shared branches, no destructive
   command without confirmation, Conventional Commits shape, changelog in the
   same commit, and a pointer before git write operations. Add a main-agent-only
   gate for built-in skills if needed so delegated writers continue to receive
   only `committing.md`/`subagent_write.md`. Update pinned prompt tests, docs
   (`docs/subagent-guide.md`, `docs/commands.md` if release guidance moves) and
   record the decision in `docs/prompt.md`.
3. **Split `write.md`.** Keep Scope, Correctness and Soundness/security core,
   Editing/Deleting/Dependencies policy, and the test-weakening prohibition
   always-on; move long Style, Tests and Debugging procedures/examples into
   built-in `code-style`, `testing` and `debugging` skills with strong listing
   descriptions and prompt pointers. Gate `testing`/`debugging` on the tools
   they need (shell/write as appropriate); read-only profiles must not be told
   to use tools they lack. Update pinned prompt tests; prove each moved section
   is absent from the always-on assembly and reachable via `skill`; keep no
   duplicated rule. Record `write.md` before/after bytes.
4. **Trim `shell.md` and verification detail.** Keep per-call shell mechanics
   (one call per batch, paths, quoting, background, no interactive commands,
   working-directory reset) and the short “run the project’s full gate; prove a
   new test fails first” rule resident; move long verification checklists and
   platform-specific shell reference into a built-in `verification` (or
   `shell-reference`) skill with a pointer before final verification/claiming
   done. Update docs/prompt/tests and record before/after bytes.
5. **Measurement, guard and docs.** Record baseline and final always-on template
   bytes plus the measured local-model TTFT comparison in `docs/prompt.md` (and
   note what was not measured). Add a prompt-budget test for the main-agent
   always-on template bytes with a named constant, so a future section cannot
   silently re-bloat the prefix. Update `docs/prompt.md` decisions and any
   affected docs; retire this plan from `docs/plan/README.md` (shipped) and keep
   only durable facts in the topic docs.

## Verification

Each slice: `cargo fmtv --check`, prettier on touched Markdown, clippy for
`hrdr-agent`/`hrdr-tools` and any touched crates with `-D warnings`, full
`cargo test --locked -p hrdr-agent -p hrdr-tools` (plus workspace at slice/batch
end), wasm32 `hrdr-transcript` check if touched, and the leak guard when
built-in skill extraction/state changes. Every moved section gets a red-proof
test or measurement (fails before the move/gate, passes after); pinned prompt
tests are updated deliberately, never loosened to accept both copies.

## Non-goals

- No change to the built-in skill loading/extraction mechanics beyond metadata
  needed for gating; no new dependency.
- No moving of voice, reporting/truthfulness, untrusted-content, safety, memory,
  task-list or goal invariants out of the always-on prompt.
- No deleting rules to hit a byte target; no host-specific names/paths in prompt
  text or docs.
- No optimization of `AGENTS.md`, memory indexes or project command listings in
  this plan.
