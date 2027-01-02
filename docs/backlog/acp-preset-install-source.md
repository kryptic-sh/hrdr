# ACP preset docs name a command, not the package that provides it

2027-01-02

`docs/provider-setup.md` names the package for `claude-acp` only. For the other
built-in ACP presets it gives the command (`agy acp`, `opencode acp`, ...) but
not what installs it, so a user has to find it themselves.

## What is open

- State the source package or installer of `grok` (xAI's installer), `agy`,
  `opencode`, `gemini`, `codex-acp` and `command-code`.
- State that `claude-acp`'s adapter needs Claude Code at its
  `minimumClaudeCodeVersion` or newer when `CLAUDE_CODE_EXECUTABLE` is set.
- Show a notice when the `claude-acp` preset's `initialize` reports an
  `agentInfo.name` other than `@agentclientprotocol/claude-agent-acp`, and keep
  going. The bare npm name `claude-agent-acp` is a third-party fork
  (`github.com/dongitran/claude-agent-acp`). The name is self-reported, so this
  catches a wrong install, not a hostile one; a custom `command` gets no notice.

## Decision (owner, 2027-01-02)

`claude-acp://` keeps the official adapter
(`@agentclientprotocol/claude-agent-acp`, which wraps
`@anthropic-ai/claude-agent-sdk` and drives the Claude Code CLI). The SDK is
Python/TypeScript only, so a direct hrdr↔SDK route would mean our own sidecar or
an undocumented control protocol; that was considered and declined. `claude://`
remains the native Anthropic HTTP provider (API key, hrdr's own agent loop), so
the two lanes are Claude Code's loop via ACP and hrdr's own loop, both on an API
key by default ([policy](../providers.md#claude-acp-policy)).
