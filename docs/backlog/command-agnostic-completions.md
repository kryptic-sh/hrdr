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
