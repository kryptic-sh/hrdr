# Grok (xAI) provider and `grok-acp` preset

Raised 2026-12-20 (owner decisions 2026-12-20/21).

**Priority (owner, 2027-01-01):** the next provider to add — after the
refactoring, the UI/UX work, the shared transcript core and the TUI/hub UI
changes are done.

**Open:** implement a built-in `xai` provider (alias `grok`) and a built-in ACP
preset `grok-acp`, first after the release. The licensing/OAuth research, the
owner's decisions and the exact design (direct API-key provider on the Responses
API by generalising the Codex backend, `grok-acp` login and non-interactive
`authenticate` allowlist) are in
[docs/providers.md#grok-xai-support](../providers.md#grok-xai-support).

**What it takes:** slices for the provider, the ACP `authenticate` handshake and
the preset, with tests; follow-ups `_meta.grokShell.availableCommands` and
unverified Windows/live-binary behaviour.

**Evidence:** no `xai` in `BUILTIN_PROVIDERS`, no `grok` alias in
`PROVIDER_ALIASES`, no `grok-acp` preset, no `AcpClient::authenticate`;
`docs/usage.md` already names `grok-acp` once its preset exists.
