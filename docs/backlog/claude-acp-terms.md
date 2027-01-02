# Keep `claude-acp://` inside Anthropic's terms

2027-01-02. Goal (owner): support Claude through the Claude Code CLI, on
`claude-acp://`, and comply with Anthropic's terms.

**Rules the lane keeps:** the user signs in with Claude Code itself; hrdr offers
no Claude.ai login, advertises no terminal login to the adapter, and itself
reads, stores or adds no Claude.ai credential (the adapter inherits hrdr's
environment, including any `ANTHROPIC_API_KEY` or `CLAUDE_CODE_OAUTH_TOKEN` the
user set there); Claude Code runs as published; hrdr names itself `hrdr` in
`clientInfo`.

## What is open

- **Docs.** Say in `docs/provider-setup.md` how the lane signs in: Anthropic
  asks products built on the Agent SDK to use an API key; a plan login is the
  user's own, made in Claude Code, and plan limits assume ordinary, individual
  use. Move the rules above to `docs/providers.md`, beside "Gemini OAuth
  policy", and say there that every ACP preset drives the vendor's own CLI,
  directly or through an adapter, under the user's account, so a future preset
  that wants third-party OAuth should not copy the preset shape.
- **Spend label** (accuracy, not a terms question). Unless `billing` is set,
  `/usage` calls an `account` login's cost "not counted as spend", but a plan
  with extra usage on can bill beyond its limits. Check what the adapter's
  `extra_usage` quota pool sends then, and say that such a turn may be billed.
- **Tests.** Pin that the `claude-acp` preset's `env` is empty and that
  `initialize` advertises no terminal login, which the adapter would answer with
  its Claude login methods.

**Evidence** (read 2027-01-02):
[legal page](https://code.claude.com/docs/en/legal-and-compliance),
[Usage Policy](https://www.anthropic.com/legal/aup),
[plan use](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan),
[Consumer Terms](https://www.anthropic.com/legal/consumer-terms). Open question:
[claude-acp-ask-anthropic](claude-acp-ask-anthropic.md).
