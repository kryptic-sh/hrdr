# Whether `claude-acp` may run on a user's own Claude plan login

2027-01-02. Waits on the owner.

**Open:** the shipped preset is for API keys and refuses individual and Team
plan logins ([policy](../providers.md#claude-acp-policy)). Anthropic's public
pages do not say whether a user may run a local harness on their own plan login:
the [legal page](https://code.claude.com/docs/en/legal-and-compliance) lets an
end user sign in to the unmodified Claude Code binary with their own
subscription, and the
[support article](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan)
says third-party app usage draws from plan limits, but the legal page asks
developers of Agent SDK products to use API keys.

Also open: whether refusing plan logins (`--hide-claude-auth`) fits the same
page's rule that a product running Claude Code may not "remove, disable, or
restrict" its sign-in methods.

**Options, by what Anthropic's terms turn out to allow:**

- **Plan logins for hrdr's users:** drop `CLAUDE_ACP_ARGS`, set the default
  billing back to `subscription`, and update the policy and `docs/usage.md`.
- **API keys only:** keep the preset as it is.
- **No use through a harness at all:** remove `claude-acp`.
