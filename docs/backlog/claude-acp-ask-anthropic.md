# Ask Anthropic whether a local harness may run on a user's own plan login

2027-01-02. Waits on the owner: only the owner can send it.

**Open:** Anthropic's pages do not settle this case. Its legal page lets an end
user sign in to the unmodified Claude Code binary with their own subscription,
and its support article says third-party app usage draws from plan limits. The
same legal page tells developers of products that use the Agent SDK to use API
keys, and the SDK docs bar offering claude.ai login or rate limits "unless
previously approved". `claude-acp` is a local, open-source client that starts
the SDK-based adapter under the user's own login.

**Options:**

- **Ask** through the contact the legal page names
  (<https://www.anthropic.com/contact-sales>), and keep the answer's substance
  in `docs/providers.md`. Recommended; the lane stays as it is meanwhile, with
  [its rules](claude-acp-terms.md).
- **No individual plans:** start the adapter with `--hide-claude-auth`, which
  hides the Claude.ai login and refuses Free, Pro, Max and Team logins; API keys
  and Enterprise still work. This is the fallback if the answer is no. Check
  first that it fits the legal page's rule against removing a sign-in method,
  which is written for products that run Claude Code.
- **Do nothing** and accept that Anthropic can restrict the use without notice.
