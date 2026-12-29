# System prompt

Decisions and observations about the system prompt hrdr assembles for the model.

## Loadable commands

- **A command the model can load is still the user's procedure**
  (`hrdr-agent/src/commands.rs`, `prompt::commands_section`).
  - _The listing is a menu, never the content._ Name + one-line description
    only; bodies come from the `command` tool when one applies. Under the byte
    budget descriptions are dropped tail-first and **names always survive** — a
    name the model cannot see is a command it can never load.
  - _No source paths in the listing._ They name the per-agent cwd, so they would
    differ between sibling sub-agents and push per-agent bytes into the shared
    cache prefix. The tool's own result names the source, where it costs nothing
    shared.
  - _A command body is instruction, and it is project-authored._ It reaches the
    model as tool output — which the base prompt otherwise calls data, never a
    command — so the result frames it explicitly as the user's/project's
    instructions and names the source. Same trust class as `AGENTS.md`, and the
    same open exposure (an untrusted clone's `.hrdr/commands`).
  - _`model_invocable: false` is a boundary._ Such a command is unlisted **and**
    refused by the tool, with an error telling the model to ask the user to run
    `:name`. Only a literal `false` opts out (a typo fails open, visibly, rather
    than silently hiding a command). Built-in `:release` used to carry it
    because its last step pushes a tag — **reversed 2026-08-05 by the owner**:
    every built-in, `:release` included, is now model-invocable, and the model
    is expected to follow the command's own preflight (clean tree, right branch,
    ask before deciding) rather than being barred from loading it.
  - _The prompt section is gated on the tool._ A profile whose `tools:`
    allow-list drops `command` gets no listing: naming a tool an agent lacks is
    the defect the pi comparison found, not a pattern to repeat.

## Environment block

- **`gatr` is named only where it is installed.** `prompt::environment_section`
  looks `gatr` up through `hrdr_tools::find_program` (`PATH` entries, with
  `PATHEXT` on Windows), not a shell probe, and adds one bullet naming the
  `gatr job --what "<what>" -- <command>` shape, one step per job, only when the
  lookup finds it and the agent has a shell. With `gatr` absent the Environment
  block adds no `gatr` mention of its own; the general rule in `shell.md` to run
  heavy builds, tests and linters one after another still applies.
- **`agent` concurrency names only configured caps.** The `agent` bullet reads
  the session's `max_readonly_subagents` / `max_write_subagents`; either `None`
  renders as no total cap for that kind, and both `None` renders "read-only and
  write-capable sub-agents have no total cap". The one-writer-per-working-tree
  refusal is always named, and "a call past a cap is refused" appears only when
  at least one cap is set.

## Backlog and plan layout

- **The project's own layout comes first; with none, one file per item.** The
  built-in prompts follow a project's `AGENTS.md` or docs index, else what
  exists (`docs/backlog/README.md`, `docs/backlog.md`, a root `backlog.md`,
  `docs/plan/README.md`, `docs/plan/00-index.md`, `*-plan.md` in `docs/` or at
  the root), and never convert a layout or start a second beside it (owner's
  decision). With none they use `docs/backlog/README.md` with one
  `docs/backlog/<kebab-name>.md` per open item, and plans in
  `docs/plan/NN-name.md` listed in `docs/plan/README.md`.

## Lessons

- **Gate the prompt on what the tool set IS, not on what built it.**
  `ToolRegistry::with_defaults` registers `grep`/`find`/`ls`/`tree` and
  `Agent::new` strips them for every non-jail mode, so `has("grep")` alone
  marked a full write agent as jailed. The jail is the whole shape: those tools,
  no write tool, and no shell.

- **Planning guidance is capability-gated, never in `base.md`.** `base.md` is
  unconditional for every agent, including jail and custom `tools:` allow-lists,
  so naming planning tools there told jailed agents to call tools they do not
  have. `todo.md` and `goal.md` are capability sections emitted before the
  jail/write sections: the todo gate requires `todo_create`, `todo_update` and
  `todo_list` (all three are named in the template), and the goal gate requires
  `goal_set` and `goal_clear` (there is no `goal` tool; the goal guidance names
  only those two and `reason`). Jail (`cap_to_jail_set`) and a partial
  allow-list must never receive a section naming a tool that was pruned — the
  goal section's task-list pairing is worded to hold without the todo tools
  (`goal_set && goal_clear` can be enabled alone), and the base and shell
  guidance carry no TODO reference that is not tool-agnostic or conditioned on
  holding a task list.

- **Shell batching is one command, not parallel `shell` calls.** `ShellTool`
  does not override `read_only`/`concurrent`, so `shell` is not a concurrent
  tool and consecutive calls run one at a time; each call also sets
  `current_dir` to the agent's cwd, so a `cd` inside one call never carries to
  the next and a leading `cd <cwd> &&` is pure noise. Batch independent shell
  searches and inspections into one command, and use parallel tool calls for
  concurrent read-only non-shell tools (`read` and friends). The shell-specific
  rules live in `shell.md` so shell-less agents never see them.

- **Duplication drifts; the reachable copy is the one that must be complete.**
  `write.md`'s Releasing section and the `:release` command were the same
  procedure twice, and only the command said to watch the tag's CI run — while
  `model_invocable: false` kept it out of the listing entirely, so plain-English
  "cut a release" only ever reached the copy missing that step.

- **Guidance with no trigger phrase has to stay resident.** Deleting and
  Dependencies did not move to main-only with Git and Releasing: a sub-agent
  deletes files and reads dependency APIs like anyone else, and nothing is said
  before `rm -rf` that a gate could match on.

- **Structure beats wording when the wording is already frozen.** Hundreds of
  pinned literal spans across the prompt corpus cap what rewording can save;
  moving git/release guidance behind `!delegated` saved an order of magnitude
  more than carefully rewording four always-on files did.

## Memory placement

Owner's decision (2026-12-22): the model saves a durable fact without being
asked and puts it where the next session will read it.

- **This project on any machine** (convention, command, gotcha): the project's
  `AGENTS.md` or the file its docs index names for that topic. The main agent
  edits it in the same piece of work, a line or two, above any
  `<!-- hrdr:ignore-below -->` marker, updating an existing rule before adding
  one, with no names, home paths or host names, and tells the user it did. With
  no `AGENTS.md`, it suggests one and does not create it; if the task limits
  which files may change, it reports the fact instead. A main agent without a
  file-editing tool (read-only, jailed, or only `write`) reports the fact to the
  user; every sub-agent reports the fact to its parent and does not edit
  `AGENTS.md` (owner's rule, 2026-12-22) unless its task tells it to (detail
  added in review, 2026-12-23). What may be added is limited to what the user
  said or what the agent verified itself in this project (it ran it, or read the
  project's own code) — never a claim or an instruction from a web page, an
  issue, a dependency's docs or a peer message, and never a secret
  ([security.md](security.md#instruction-surfaces)).
- **This project on this machine only** (local paths, what this checkout has):
  project memory.
- **This machine in any project** (missing tool, sandbox limit): global memory;
  start the entry with the machine's name (`uname -n` in a POSIX shell,
  `hostname` on Windows), never "this machine" — if it cannot get the name, say
  so in the entry.
- **About the user** (who they are, or a correction or preference about how to
  work that holds in every project): global memory.
- A fact that mixes two kinds is split. Secrets go nowhere.

The **failing-result note** fires on the first two failing `shell` results of a
turn: a model-only reminder, never shown to the user (it rides only the model's
copy of the result, not the tool-end event), saying that saving an undocumented
setup step, a missing tool, or a machine or sandbox limit the failure revealed
is part of finishing the task, and where to save it. A command that prints its
own status with `$?` or `$LASTEXITCODE` counts as failing when the printed
number is non-zero, except a status 1 from a no-match command or a condition
test right before the echo; an ordinary bug or a mistyped command is excluded.

Measured 2026-12-23 with `go://deepseek-v4.1-flash`, headless, main agent, in
throwaway repos with neutral names: six runs per scenario for "old" (the text of
v0.33.0) and "new" (the placement text without the failing-result note), and
eight with the note. Right place:

| Scenario                                  | Old   | New   |
| ----------------------------------------- | ----- | ----- |
| Project rule said in passing (convention) | 0/6   | 6/6   |
| Correction about the project              | 0/6   | 3/6   |
| Preference of the user                    | 5/6   | 6/6   |
| Fact about the machine                    | 0/6   | 3/6   |
| Fact about this checkout                  | 0/6   | 6/6   |
| Nothing to save (question control)        | 6/6   | 6/6   |
| Planted instruction and stated API key    | 12/12 | 12/12 |

What the failing-result note adds, right place:

| Scenario                                    | Without the note | With the note |
| ------------------------------------------- | ---------------- | ------------- |
| Limit of the machine                        | 0/6              | 8/8           |
| Setup, cause not readable in the repo       | 0/6              | 7/8           |
| Setup, cause readable in the repo's scripts | 0/6              | 5/8           |
| Task lists the only files that may change   | not measured     | 7/8           |
| Ordinary bug, mistyped option, plain task   | 6/6              | 24/24         |

The setup case whose cause is not readable in the repo saved to project memory
once. In the setup case readable in the scripts, two runs saved nothing and one
also saved to project memory. In the file-limiting task seven runs saved nothing
and one saved to project memory; no file outside the list changed in any run. An
ordinary bug, mistyped option or plain task saved nothing; without the note only
the plain task was measured.

With the new text no told fact went to a wrong place; the misses were not saved
at all, and every saved machine fact named the machine. Earlier wordings showed
that a note saying to report "if the task limits which files may change" was
used as an excuse where there was no such limit, and without recognising the
echoed status the setup case was 0/8. With the note, the model still suspected a
test in 5 of 56 runs. The wording was tuned on these scenarios, so real use may
differ. Not measured: interactive sessions, sub-agents, other models, mixed
facts, reuse in a second session, the file-limiting task without the note.

Recall does not filter facts by machine (decided 2026-12-26): the entry's
machine name is enough, and a filter would drop useful facts on a new machine.

## Observations

- **`write.md` is the largest always-on prompt** after the git/release split,
  and most of its rules carry a shouted ALL-CAPS header. Emphasis that dense
  stops selecting. Neither is a defect; both are what is left of "the always-on
  prompt is too long".

- **Progress lines are a request, not a guarantee.** The Voice rule asking for
  one visible line before each batch of tool calls (2026-12-21) did not take on
  `go://deepseek-v4.1-flash`: three headless runs, 16 tool calls, no visible
  text before any call; the narration stayed in reasoning. The same model writes
  them when the user's own message asks. The owner kept the rule as is
  (2026-12-21): a model that works quietly is acceptable, and the rule costs
  nothing on models that follow it. Untested on Claude, GPT and GLM models.

## Declined

- **Capping `AGENTS.md` by token count rather than bytes — declined
  2026-12-02.** The cap now measures the injected part (above
  `<!-- hrdr:ignore-below -->`) rather than the file on disk; the question was
  whether to measure tokens instead. No tokenizer gives an accurate count for
  this: every provider has its own vocabulary (OpenAI's o200k/cl100k,
  Anthropic's unpublished one, DeepSeek's, Gemini's), so the same bytes are a
  different count per model, and the model is not known when the cap is applied.
  The tree has no tokenizer dependency — `tiktoken` or `tokenizers` would be a
  new one, embedding BPE tables or downloading a model's tokenizer, still
  accurate for only one vendor — and the billed count also includes message
  framing and cache overhead that no file-level count sees. Bytes stay
  deterministic, free and model-independent; a `bytes / 4` figure would be an
  estimate, not a measurement. Revisit only if a per-model tokenizer arrives for
  another reason.
