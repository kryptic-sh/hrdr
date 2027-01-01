# `grok-acp` preset and the ACP `authenticate` handshake

Raised 2026-12-20 (owner decisions 2026-12-20/21); cut down 2027-01-01 to what
is left after the built-in `xai` provider (alias `grok`) landed.

**Open:** add a built-in ACP preset `grok-acp` running `grok agent stdio`, and
the non-interactive ACP `authenticate` handshake it needs. The licensing/OAuth
research, the owner's decisions and the design are in
[docs/providers.md#grok-xai-support](../providers.md#grok-xai-support).

**What it takes:** `AcpServerSpec.auth_methods` and
`ProviderConfig.auth_methods` allowlist (new config key + docs),
`AcpClient::authenticate` reading `authMethods` from `initialize`, the call
after `initialize()` in `ensure_acp_session` and `probe_acp_client` with the
headless `_meta` and the `["xai.api_key", "cached_token"]` allowlist,
`GROK_DISABLE_AUTOUPDATER=1`, the preset with its billing default, and tests.
Follow-ups: `_meta.grokShell.availableCommands` and unverified
Windows/live-binary behaviour.

**Evidence:** no `grok-acp` preset and no `AcpClient::authenticate`; the `xai`
provider itself is built on the Responses backend
(`docs/providers.md#grok-xai-support`).
