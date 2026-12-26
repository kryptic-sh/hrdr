# Command-agnostic sub-argument completions for all slash commands

Raised 2026-12-18.

**Open:** today `arg_completions` (`crates/hrdr-app/src/completion.rs`) matches
a hardcoded command list (`/statusbar`, `/verbose`, `/thinking`, `/find clear`,
`/theme`, `/resume`, plus `:command` frontmatter args); other commands get no
argument suggestions. Make completion metadata part of the command
definition/registry (each slash command registers its subcommands, positional
args/options and dynamic candidate providers with descriptions; TUI-local and
shared commands alike, ACP/skill/command additions where relevant) so the engine
walks the command spec and never needs a per-command `match` arm. Drive nested
two-token sub-arguments (e.g. `/goal ` then its subcommand's args),
enum/value/flag and dynamic session/provider/model/memory/background/buddy
candidates, prefix/substring ranking and descriptions; test every registered
command's declared completions plus multi-token completion. Not implemented.

**What `Enter` still rewrites** (2026-12-26). A finished argument should run on
the first `Enter`; with the metadata above, each command can say what counts as
finished (`completion_is_exact` in `crates/hrdr-tui/src/app/completion.rs`
decides it now).

- The free text of a custom command that declares `args:`, where it occurs in a
  declared value: `:cli o` becomes `:cli tool`, whose `[tool]` is a placeholder.
- Values that mean the same as a row: `/theme default` becomes `/theme reset`,
  and `/verbose ON` and `/statusbar Wrap` get the row's spelling. This costs one
  more `Enter`.
- A search for the beginning of `clear`: `/find c`, `/find cl` and so on become
  `/find clear`, which drops the search.
- `@lib` in `/find` and `/rename`, which send nothing to the model, is completed
  to a file or a sub-agent.
- An ACP agent's own command, such as `/plan`, while a turn holds the agent:
  `is_acp_available_command` cannot ask it then.
