//! Provider types: a `[providers.<name>]` entry and what it resolves to.

use super::*;

/// Wire protocol spoken by a `[providers.<name>]` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProtocol {
    /// Standard OpenAI-compatible (or native Anthropic) HTTP API.
    Openai,
    /// Agent Client Protocol (ACP) v1 JSON-RPC 2.0 over stdio.
    Acp,
}

/// A user-defined provider from `[providers.<name>]` in config.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// Wire protocol: `"openai"` or `"acp"`. Absent means `openai`, except
    /// under a built-in ACP preset's name with no `command`, where the entry
    /// overrides that preset ([`Self::is_preset_override`]). Read it through
    /// [`Self::protocol`].
    #[serde(default)]
    pub kind: Option<ProviderProtocol>,
    /// OpenAI-compatible base URL (including the `/v1` suffix). Required and
    /// non-empty for `kind = "openai"`; must be omitted/empty for `kind = "acp"`.
    #[serde(default)]
    pub base_url: String,
    /// ACP subprocess executable (invoked directly without a shell). Required
    /// and non-empty for `kind = "acp"`; forbidden for `kind = "openai"`.
    #[serde(default)]
    pub command: Option<String>,
    /// Fixed arguments passed to `command` when `kind = "acp"`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables passed to the ACP subprocess when `kind = "acp"`.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Environment variable holding the API key (preferred over an inline key).
    #[serde(default)]
    pub key_env: Option<String>,
    /// Inline API key (avoid in shared config; prefer `key_env`).
    #[serde(default)]
    pub api_key: Option<String>,
    /// Default model for this provider.
    #[serde(default)]
    pub model: Option<String>,
    /// Whether this is a remote/hosted provider that needs an API key
    /// (default: true). A local/self-hosted endpoint sets `false` to silence
    /// the missing-key and missing-model warnings.
    #[serde(default)]
    pub remote: Option<bool>,
    /// Model context window (for the status bar's "X of Y").
    #[serde(default)]
    pub context_window: Option<u32>,
    /// Extra HTTP headers sent with every request to this provider (e.g.
    /// OpenRouter's `HTTP-Referer`/`X-Title`, or a custom auth/routing header).
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// Azure OpenAI API version. When set, requests append `?api-version=<v>` and
    /// auth via an `api-key` header instead of `Bearer` (point `base_url` at
    /// `https://<resource>.openai.azure.com/openai/deployments/<deployment>`).
    #[serde(default)]
    pub api_version: Option<String>,
    /// How an ACP provider bills, which decides where the cost its agent
    /// reports goes. ACP only; absent means the preset's default, or
    /// [`crate::acp::PROVISIONAL_ACP_BILLING`] for a custom provider
    /// ([`crate::acp::AcpBilling::default_for`]).
    #[serde(default)]
    pub billing: Option<crate::acp::AcpBilling>,
    /// The ACP `authenticate` methods hrdr may invoke non-interactively, in
    /// preference order (`auth_methods`). ACP only. Absent or empty sends no
    /// `authenticate` request; under a built-in preset's name it replaces the
    /// preset's allowlist.
    #[serde(default)]
    pub auth_methods: Option<Vec<String>>,
    /// Most requests to this provider in flight at once
    /// (`max_concurrent_requests`). Absent means the default: a concurrency cap
    /// of [`hrdr_llm::DEFAULT_MAX_CONCURRENT_REQUESTS`] for a hosted provider,
    /// unlimited for a local one. `0` is explicitly unlimited.
    #[serde(default)]
    pub max_concurrent_requests: Option<usize>,
    /// Minimum gap between two request starts to this provider
    /// (`rate_limit_min_spacing_ms`), in milliseconds. Absent is no minimum.
    #[serde(default)]
    pub rate_limit_min_spacing_ms: Option<u64>,
    /// Requests-per-minute ceiling for this provider
    /// (`rate_limit_requests_per_minute`). Absent is no ceiling. Must be at
    /// least 1 when set.
    #[serde(default)]
    pub rate_limit_requests_per_minute: Option<u32>,
}

impl ProviderConfig {
    /// Whether this entry, under `name`, only overrides a built-in ACP
    /// preset: `name` is a preset's, and the entry sets no `command` and no
    /// `kind` other than `acp`. Such an entry may set only `billing` and
    /// `auth_methods`, and it changes the preset rather than replacing it.
    pub fn is_preset_override(&self, name: &str) -> bool {
        self.kind != Some(ProviderProtocol::Openai)
            && self.command.is_none()
            && crate::acp::builtin_acp_preset(ProviderName::new(name).as_str()).is_some()
    }

    /// The wire protocol this entry speaks under `name`: its `kind`, else
    /// `acp` for a preset override, else `openai`.
    pub fn protocol(&self, name: &str) -> ProviderProtocol {
        match self.kind {
            Some(kind) => kind,
            None if self.is_preset_override(name) => ProviderProtocol::Acp,
            None => ProviderProtocol::Openai,
        }
    }

    /// The fields a preset override (see [`Self::is_preset_override`]) may
    /// not set, by their config names.
    pub(super) fn fields_beyond_preset(&self) -> Vec<&'static str> {
        let set = [
            ("base_url", !self.base_url.is_empty()),
            ("args", !self.args.is_empty()),
            ("env", !self.env.is_empty()),
            ("key_env", self.key_env.is_some()),
            ("api_key", self.api_key.is_some()),
            ("model", self.model.is_some()),
            ("remote", self.remote.is_some()),
            ("context_window", self.context_window.is_some()),
            ("headers", !self.headers.is_empty()),
            ("api_version", self.api_version.is_some()),
            (
                "max_concurrent_requests",
                self.max_concurrent_requests.is_some(),
            ),
            (
                "rate_limit_min_spacing_ms",
                self.rate_limit_min_spacing_ms.is_some(),
            ),
            (
                "rate_limit_requests_per_minute",
                self.rate_limit_requests_per_minute.is_some(),
            ),
        ];
        set.into_iter()
            .filter_map(|(field, is_set)| is_set.then_some(field))
            .collect()
    }

    /// The spawn spec of a custom `kind = "acp"` entry running `command`,
    /// named `canonical`.
    pub(super) fn custom_acp_spec(
        &self,
        canonical: &str,
        command: String,
    ) -> crate::acp::AcpServerSpec {
        crate::acp::AcpServerSpec {
            name: canonical.to_string(),
            command,
            args: self.args.clone(),
            env: self
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            billing: self
                .billing
                .unwrap_or_else(|| crate::acp::AcpBilling::default_for(None)),
            billing_configured: self.billing.is_some(),
            reports_cost: true,
            auth_methods: self.auth_methods.clone().unwrap_or_default(),
        }
    }

    /// `preset` with this override's `billing` and `auth_methods` applied, when
    /// it sets them.
    pub(super) fn override_preset(
        &self,
        mut preset: crate::acp::AcpServerSpec,
    ) -> crate::acp::AcpServerSpec {
        if let Some(billing) = self.billing {
            preset.billing = billing;
            preset.billing_configured = true;
        }
        if let Some(auth_methods) = &self.auth_methods {
            preset.auth_methods = auth_methods.clone();
        }
        preset
    }
}

/// Trust identity stamped onto a [`ResolvedProvider`] by
/// [`AgentConfig::resolve_provider`] — the SOLE trust gate. A provider that
/// matches a user's `[providers.<name>]` entry resolves to `Custom` BEFORE the
/// built-in fallback runs, so a custom provider spelled `chatgpt`/`codex`/
/// `openai-oauth` can never earn `ChatGptOAuth` trust by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedProviderKind {
    /// A user-defined `[providers.<name>]` entry. Never OAuth-trusted.
    Custom,
    /// A built-in preset that authenticates with an API key.
    BuiltIn,
    /// The built-in ChatGPT subscription login (Codex OAuth). The only kind that
    /// may read the canonical `chatgpt` OAuth credential slot or receive the
    /// `Authorization`/`ChatGPT-Account-Id` header injection.
    ChatGptOAuth,
    /// The built-in `openai` on a signed-in ChatGPT plan
    /// ([`crate::chatgpt_sign_in`]): the public Responses API. The only kind
    /// whose requests get that sign-in's token.
    ChatGptPlan,
}

/// Whether a resolved provider is ready to use, and how it authenticates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderAuthState {
    /// An API key is available (inline, env, saved `/login`, or shared parent).
    Key,
    /// Trusted ChatGPT OAuth with usable or refreshable credentials.
    OAuth,
    /// Signed in with ChatGPT, but the plan permission was declined: requests
    /// are refused until it is enabled.
    PlanUseOff,
    /// A remote provider that serves *some* of its models to callers with no
    /// account at all — today only OpenCode Zen, which takes the literal key
    /// `public` and answers for its zero-cost models (see [`public_api_key`]).
    /// Usable, but only for the free subset: [`crate::model_choices`] narrows
    /// the picker to those rows, since a priced one would 401.
    Anonymous,
    /// A keyless local endpoint (`remote = false`); no credential needed.
    Keyless,
    /// A remote provider with no key and no usable OAuth credential.
    Missing,
}

/// A fully-resolved provider preset.
#[derive(Debug, Clone)]
pub struct ResolvedProvider {
    pub base_url: String,
    pub key_env: Option<String>,
    pub api_key: Option<String>,
    pub model: Option<String>,
    pub remote: bool,
    pub context_window: Option<u32>,
    /// Extra HTTP headers to send with every request to this provider.
    pub headers: HashMap<String, String>,
    /// Azure OpenAI API version, if this is an Azure endpoint.
    pub api_version: Option<String>,
    /// Trust identity — set only by [`AgentConfig::resolve_provider`]. See
    /// [`ResolvedProviderKind`].
    pub kind: ResolvedProviderKind,
    /// ACP server launch specification when this provider is backed by an ACP
    /// subprocess (a user `[providers.<name>]` with `kind = "acp"` or a
    /// built-in ACP preset).
    pub acp: Option<crate::acp::AcpServerSpec>,
}
