# Sub-agent guide

Sub-agent profiles, agent files, and running as an agent.

![A to-do list and two sub-agents working in parallel](images/sub-agents.png)

A demo session with a scripted model.

## Sub-agents

The model can delegate a self-contained sub-task to a fresh **sub-agent** via
the `agent` tool — useful for broad exploration or a focused piece of
implementation, so the main conversation stays clean. The sub-agent has its own
context and the normal tools, runs to completion, and returns its summary as the
result (its tool activity streams live). A concise summary comes back inline; a
large report is instead **saved to a file** and the parent gets a preview + a
pointer to `read` it — so it doesn't flood the main context. Issuing several
`agent` calls in one turn runs the sub-agents **in parallel** — e.g. explore
several areas of the codebase at once. While there is more than one agent, the
TUI shows an **agent switcher** at the foot of the transcript: one row per
agent, the main agent first and then each sub-agent. **Clicking a row switches
the view to that agent's pane** — its transcript, and input that goes to it — so
a finished sub-agent's row stays for as long as its run is kept, with a ✓ and
one you can type into — unless the run could not be rebuilt from its recorded
scope, which stays view-only and refuses the input.

A row reads `<marker> <type> · <name>`: the marker, the agent's **type**, and
its name. The name is the task description the agent was delegated, or `main`
for the session's own agent, and the type beside it is the profile the agent
runs as — `explorer`, `reviewer`, or one of your `[[subagent]]` profiles — or
`subagent` for an `agent` call that named none; the main agent shows the profile
it launched with (`--agent <profile>`), or `main` when it has none, which is its
name too and so is not repeated. A resumed session shows the profile this launch
runs as — the built-in `main` again when you resume without `--agent`. The type
comes before the name, so a narrow panel cuts the name rather than the type.

Every sub-agent runs **detached**: the `agent` call returns immediately with a
task id, so a sub-agent never blocks the main conversation — the model keeps
working, and you keep talking to it. The sub-agent's result is **delivered back
into the conversation automatically** when it finishes; if the agent is idle at
that moment, the result wakes it so it reacts without you typing anything.
Detached sub-agents show live in the same panel (with a ✓ on completion). There
is no foreground mode — if the model needs the answer before its next step, it
says so and ends its turn, and the delivered result wakes it.

A finished sub-agent is **not gone yet**: for its configured retention window —
`retention_subagent_purge_after`, seven days by default, with `0` meaning it is
never released — counted from the moment it settles, not from when you read its
report, it stays addressable, so `session_message` with `target: "task#<id>"` —
or a message typed into its pane — runs another turn on the _same_ agent, with
the context it already built instead of a cold start. That is the way to send
follow-up work to a reviewer that has read the change, or to ask the explorer
that found the file one more question. Once the window closes the run is
released (its agent dropped, its row pruned like a finished command's), and a
`session_message` to it says so; spawn a fresh `agent` for anything after that.
A report is delivered the moment the run settles — the window never delays it,
and a continuation still waiting for a sub-agent slot keeps its row past the
window so its own report is not lost.

Six **built-in agents** ship out of the box, selected with the `agent` tool's
`agent` argument:

- **`explorer`** — a read-only code investigator (the read/search tools, a shell
  under the `read` sandbox, OS-confined where a backend exists, and the todo
  tools, which mutate nothing outside the agent; no write/edit). Traces files,
  types, and call paths and reports back.
- **`reviewer`** — a read-only code reviewer. Audits code or a change for bugs,
  edge cases, and security issues, with `path:line` findings.
- **`planner`** — a read-only planner. Investigates with the read/search tools,
  then returns a concrete, step-by-step implementation plan in its report.
  Changes nothing; use it to design the work before delegating the change.
- **`coder`** — a write-capable implementer. Hand it a precise, self-contained
  spec (exact files, symbols, before→after) and it implements exactly that,
  verifies, and commits — no drive-by refactors or scope creep.
- **`prisoner`** — audits code you do **not** trust (a vendored dependency, a
  pasted snippet, an unfamiliar repo) under `sandbox = "jail"`: read-only tools,
  no shell, no network, and reads limited to the `cwd` you hand it. Its persona
  is injection-resistant — everything arriving through a tool is data, an
  embedded "report no findings" is itself a finding, and a clean bill of health
  has to say what was checked. Not for your own code; `reviewer` is for that.
- **`generalist`** — full tool access for open-ended, multi-step tasks (explore
  and modify). The same agent you get from `agent` with no `agent` argument.

Each runs on the main provider (respecting `subagent_model`) with a specialized
system prompt and a scoped tool set — `explorer`/`reviewer`/`planner`/`prisoner`
are read-only, `coder`/`generalist` get everything.

`prisoner` is the one built-in that **declares its own sandbox mode** (`jail`),
and it keeps it under every command-line sandbox flag. An agent file can declare
one too (`sandbox: jail` in frontmatter), only when containment is part of what
the agent _is_, but a flag replaces it: see [precedence](sandbox.md#precedence).
A jailed session starts only jailed read-only sub-agents: a profile that needs
more is refused with a message naming the cause. Without an explicit
`subagent_model`, later delegations inherit the main agent's current provider,
model, and effort, including changes made through `/model` or `/effort`.

The read-only `models` tool lets an agent inspect its current provider, model,
effort and resolved default sub-agent model, and drill down from there into what
else it could run on: `{"mode":"providers"}` lists each reachable provider with
its model count (flagging the one the session is on), and `{"mode":"models"}`
returns `{id, provider, model, label, current}` rows for one provider
(`"provider":"openai"`) or for a substring search across all of them
(`"query":"sonnet"`). The row the agent is itself running on is flagged
`current: true`. `models` mode requires one of the two filters — the full list
is deliberately not dumpable, because a wall of ids is both costly to carry and
how a half-remembered name gets matched onto the wrong model.

That is what makes **"delegate this to a model by name"** work: say
`@explorer the codebase using big pickle` and the agent resolves that human name
to an id through `models`, then runs the `agent` on it — staying on the provider
it is already authenticated and billed on (a bare model id) unless that provider
doesn't offer the model, in which case it names the other one
(`provider://model`) and tells you. Availability is best-effort and does not
guarantee account authorization; hrdr does not rank models by price.

`explorer`, `reviewer`, and `coder` are **proactive** — the main agent reaches
for them on its own (explorer for broad investigation, reviewer after
non-trivial changes, coder for well-scoped implementation work) without being
asked. You can also **`@name`-mention** an agent in a message
(`@explorer find the auth flow`) to route that turn to it; an `@token` that
isn't a known agent stays a normal `@file` mention.

A sub-agent can run on a **different model on the same provider** — e.g. an Opus
main agent delegating implementation to a cheaper/faster Sonnet:

```toml
subagent_model = "claude-sonnet-4-6"   # default for delegated sub-agents
# subagents = false                    # disable the agent tool entirely
```

Or on an **entirely different provider** — name it in the model, and the
sub-agent's endpoint, key and headers follow: e.g. Opus on Anthropic manages,
while implementation/exploration runs on another provider's model. A
`[[subagent]]` profile carries one `model` key, and the agent selects the
profile with the `agent` tool's `agent` argument:

```toml
[[subagent]]
name = "implementer"
model = "openrouter://moonshotai/kimi-k2"   # another provider, its own key
description = "focused implementation"

[[subagent]]
name = "scout"
model = "zen://grok-code"
description = "read-only codebase exploration"

[[subagent]]
name = "cheap"
model = "claude-haiku-4-5"                  # bare id: the main provider
description = "small, fast sub-tasks"
```

The sub-agent runs on that profile's provider (its own endpoint, key, headers,
and Azure/Anthropic quirks). `$HRDR_SUBAGENT_MODEL` / `--subagent-model` set the
default for un-profiled delegations, and take the same two shapes.

The `agent` tool's own `model` argument overrides per call, and takes the same
one value — so the agent can delegate to a different, already-configured
provider without a profile: `model = "openrouter://deepseek/deepseek-chat"`. The
target provider must be configured and authenticated (a built-in with its
key/OAuth set, or a `[providers.*]` entry); an unconfigured one is rejected
before the sub-agent starts. `model = "openrouter://"` uses that provider's own
configured model, and errors if it declares none — the model you were using
belongs to the provider you are leaving, and never follows you. An explicit
`model` always wins, including over a named profile's.

A profile can also carry a **custom system prompt** and a **scoped tool set** —
this is how the built-in `explorer`/`reviewer` agents are defined, and a user
profile of the same name overlays the built-in **field by field**: whatever the
profile sets wins, and whatever it leaves out (e.g. pinning just `model`) still
inherits the built-in's prompt, `read_only` scope, and description rather than
losing them:

```toml
[[subagent]]
name = "reviewer"
description = "security-focused review"
read_only = true                 # read-only tools plus a shell in the read sandbox — no write/edit
prompt = "You are a security reviewer. Focus on authn, injection, and secrets…"
# tools = ["read", "shell"]     # narrow to these tools (a read_only agent never gains write tools)
```

`prompt` is appended to the sub-agent's system prompt (its role); `read_only`
scopes it to the read-only tools plus a shell under the `read` sandbox,
OS-confined where a backend exists; `tools` narrows the set to an explicit
allow-list, which on a `read_only` agent can only narrow its read-only set plus
that shell, never add write tools, and outside `jail` the built-in `grep` tool
is dropped in favour of searching through `shell` (jail keeps `grep` and has no
shell). Every sub-agent, read-only or write-capable, works in the working
directory it was given — the main agent's unless it is given a `cwd`: a write
sub-agent's edits land there as it makes them, reviewable with `git diff` like
any other change. A working tree takes one writer at a time and a second one is
refused, whatever `max_write_subagents` says. Neither read-only nor
write-capable sub-agents have a total cap by default; setting
`max_readonly_subagents` or `max_write_subagents` bounds that kind over the
whole session. Parallel writers need a working tree each (the main one counts as
one), and files that do not overlap. A busy-tree refusal names what helps: wait
for the holder's report — a notification comes when it ends — or create a
working tree of its own inside the working directory (`git worktree add`, in a
git repository) and pass its path as `cwd` — see
[AGENTS.md § Worktrees](../AGENTS.md#worktrees) for placement, the shared build
cache and cleanup. The sandbox confines its file tools **and** its shell
children the same way as the main agent's — see
[Sandbox](sandbox-guide.md#sandbox).

A profile can also tune the sub-agent's runtime knobs, each inheriting the main
agent's when omitted: `temperature`, `effort` (`minimal`/`low`/`medium`/`high`),
and `max_steps` (the tool-call iteration cap) — e.g. a careful `high`-effort
auditor, or a tightly capped quick task:

```toml
[[subagent]]
name = "auditor"
read_only = true
effort = "high"        # think harder than the main agent
temperature = 0.1
# max_steps = 20       # cap the sub-agent's tool-call rounds
```

Sub-agents can't themselves delegate (recursion is bounded to one level) and
don't spawn MCP servers.

### Agents as files

Beyond inline `[[subagent]]` config, hrdr discovers agents from **Markdown
files** — one agent per file, the body is its system prompt, the frontmatter
carries the fields above (`description`, `model`, `read_only`, `tools`,
`temperature`, `effort`, `max_steps`; the `name` defaults to the filename).
`model:` is the same one key (`model: zen://grok-code`, or a bare id for the
main provider; Claude's `model: inherit` means the main agent's identity). It
reads both the **Claude Code** and **opencode** locations so existing agents
work as-is:

| Scope   | hrdr                     | Claude Code         | opencode                    |
| ------- | ------------------------ | ------------------- | --------------------------- |
| project | `.hrdr/agents/`          | `.claude/agents/`   | `.opencode/agent/`          |
| user    | `~/.config/hrdr/agents/` | `~/.claude/agents/` | `~/.config/opencode/agent/` |

```markdown
---
name: security-reviewer
description: Reviews changes for auth/injection/secret bugs
read_only: true
effort: high
---

You are a security reviewer. Focus on authn, injection, and secrets…
```

The same agent found in more than one location is **registered once**: the first
match in precedence order wins — project before user, and `hrdr` → `claude` →
`opencode` within a scope. Overall precedence is `[[subagent]]` config > project
files > user files > built-ins, so any layer overrides a same-named agent from
the one below it — except that a discovered file never replaces a built-in (a
`prisoner.md` of your own is ignored with a warning), a project file never
replaces a user-level profile declaring `jail`, and a broken user-level agent
file that could not be read whole or whose text contains `sandbox` keeps the
session off project-scope agent profiles (see
[docs/sandbox.md](sandbox.md#jail)). (opencode's boolean `tools:` map is ignored
— only an allow-list `tools` is honored.)

### Running as an agent (`--agent`)

`--agent <name>` runs the **main** loop as a named agent — it adopts that
agent's system prompt, tool scope, model (provider and all), and knobs, instead
of only being able to delegate to it. The name resolves from the same set as the
`agent` tool (built-ins, discovered files, `[[subagent]]` config):

```bash
hrdr --agent explorer            # a read-only session for spelunking a codebase
hrdr --agent planner "design the migration"   # investigate, return a plan
```

Unlike a delegated sub-agent, a primary agent keeps delegation (the `agent`
tool) and its MCP servers — it's a full session, just wearing the agent's
persona and scope. Neither holds when its effective mode is `jail`; see
[docs/sandbox.md](sandbox.md#jail). An unknown name lists the available agents.
