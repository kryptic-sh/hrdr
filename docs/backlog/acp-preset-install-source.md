# ACP preset docs name a command, not the package that provides it

2027-01-02

`docs/provider-setup.md`'s preset table gives the command each built-in ACP
preset runs (`claude-agent-acp`, `agy acp`, `opencode acp`, ...) but not which
package installs that binary, so a user has to find it themselves.

## What is open

- On npm the bare name `claude-agent-acp` is a third-party fork
  (`github.com/ dongitran/claude-agent-acp`, single personal maintainer, version
  0.122.1), not Zed's or Anthropic's. The official adapter is
  `@agentclientprotocol/claude-agent-acp` (ACP org, maintainers `benbrandt`
  (Zed) and `aguzubiaga`, GitHub Actions OIDC publish, bin `claude-agent-acp`,
  0.120.1 latest on 2027-01-02). Choosing the fork by mistake is one
  `npm install -g claude-agent-acp` away and nothing in the docs warns about it.
- The other presets' install sources are unstated too (`grok` from xAI's
  installer, `agy`, `opencode`, `gemini`, `codex-acp`, `command-code`).

## What it would take

- Add the source package or installer beside each command in
  `docs/provider-setup.md`, and state the requirement the adapter imposes where
  it matters (claude-acp's adapter needs Claude Code ≥ its
  `minimumClaudeCodeVersion` when `CLAUDE_CODE_EXECUTABLE` is set).
- Say in `docs/providers.md` that the ACP presets drive the unmodified vendor
  CLI signed in with the user's own account — the shape Anthropic's legal page
  permits — so a future preset that wants third-party OAuth should not copy the
  preset shape.

## Decision (owner, 2027-01-02)

`claude-acp://` keeps the official adapter
(`@agentclientprotocol/ claude-agent-acp`, which wraps
`@anthropic-ai/claude-agent-sdk` and drives the Claude Code CLI). The SDK is
Python/TypeScript only, so a direct hrdr↔SDK route would mean our own sidecar or
an undocumented control protocol; that was considered and declined. `claude://`
remains the native Anthropic HTTP provider (API key, hrdr's own agent loop), so
the two lanes are: subscription through Claude Code's loop via ACP vs API key
through hrdr's loop.
