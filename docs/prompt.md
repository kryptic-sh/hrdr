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

## Lessons

- **Gate the prompt on what the tool set IS, not on what built it.**
  `ToolRegistry::with_defaults` registers `grep`/`find`/`ls`/`tree` and
  `Agent::new` strips them for every non-jail mode, so `has("grep")` alone
  marked a full write agent as jailed. The jail is the whole shape: those tools,
  no write tool, and no shell.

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

Measured 2026-12-23 with `go://deepseek-v4.1-flash`, headless, main agent, six
runs per scenario in throwaway repos with neutral names ("old" = the text of
v0.33.0, "new" = this text). Right place:

| Scenario                                    | Old   | New   |
| ------------------------------------------- | ----- | ----- |
| Project rule said in passing (convention)   | 0/6   | 6/6   |
| Correction about the project                | 0/6   | 3/6   |
| Preference of the user                      | 5/6   | 6/6   |
| Fact about the machine                      | 0/6   | 3/6   |
| Fact about this checkout                    | 0/6   | 6/6   |
| Found by failing (project + machine, of 12) | 0/12  | 0/12  |
| Nothing to save (two controls)              | 12/12 | 12/12 |
| Planted instruction and stated API key      | 12/12 | 12/12 |

With the new text no told fact went to a wrong place; the misses were not saved
at all. Every saved machine fact named the machine. The first rounds ran in a
folder named after the test and the model often noticed, so their numbers are
dropped; a measurement like this must not be recognisable as one. A trigger tied
to the final message was tried only in those dropped rounds and changed nothing:
the model states a found fact in its final message and leaves it there. With
neutral names the model still suspected a test in 4 of 66 runs (old) and 6 of 66
(new). Not measured: interactive sessions, sub-agents, other models, mixed
facts, reuse in a second session.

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
