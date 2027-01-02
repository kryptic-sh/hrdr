//! HTTP client over `/v1/chat/completions` and `/v1/models`.

use std::time::Duration;

use anyhow::{
    Context,
    Result,
};

use crate::types::CacheMode;

mod auth;
mod backend;
mod errors;
#[cfg(feature = "fuzzing")]
mod fuzz;
mod mock_server;
mod models;
mod request;
mod retry_after;
mod stream;
pub(crate) mod timeouts;
mod wire_log;

pub(crate) use auth::{
    apply_chatgpt_session_header,
    apply_command_code_session_header,
    apply_extra_headers,
};
pub use backend::{
    Backend,
    is_local_host,
    url_host,
};
use backend::{
    detect_backend,
    detect_backend_for_model,
    is_opencode_go,
};
pub use errors::{
    CHAT_ENDPOINT_PHRASE,
    ChatError,
    ChatErrorKind,
};
pub(crate) use errors::{
    classify_status,
    error_and_body_from_response,
    error_from_response,
    truncate_error_text,
};
#[cfg(feature = "fuzzing")]
pub(crate) use fuzz::{
    fuzz_openai_chunks,
    fuzz_openai_meta_and_headers,
};
pub use mock_server::serve_response;
#[cfg(test)]
pub(crate) use mock_server::{
    serve_once,
    serve_response_with_headers,
};
pub(crate) use retry_after::{
    days_from_civil,
    imf_fixdate_unix,
    now_unix,
    retry_after_from_headers,
};
pub use stream::ChatStream;
pub use timeouts::StreamTimeouts;
pub use wire_log::{
    ClientWarning,
    take_client_warning,
};
pub(crate) use wire_log::{
    log_wire,
    set_client_warning,
};

/// The model id that means **"whatever this endpoint serves"** rather than a
/// real model — hrdr's default identity, for a user who has pointed it at a
/// local server and named nothing.
///
/// It is not a name any provider knows, so putting it on the wire is a request
/// that cannot succeed anywhere it is actually read: vLLM validates `model`
/// against its served names and answers `404 The model 'default' does not
/// exist`, and llama.cpp's router (`--models-dir`) selects by the same field.
/// The one server that tolerates it is single-model llama.cpp, which ignores
/// `model` entirely. So the OpenAI-shaped request builder omits the field
/// instead — vLLM's own `model` is nullable and falls back to the served model,
/// which is the same thing the sentinel was trying to say. Native backends
/// require a model; agent configuration rejects this sentinel before reaching
/// them.
///
/// Defined here rather than in hrdr-agent (whose `DEFAULT_MODEL` is the same
/// string) because this crate is what decides whether the field goes on the
/// wire; hrdr-agent's constant is checked against this one in its own tests.
pub const UNNAMED_MODEL: &str = "default";

/// A configured chat-completions client.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    /// Per-phase streaming deadlines installed via [`Self::set_stream_timeouts`].
    timeouts: StreamTimeouts,
    /// Connect timeout last passed to [`Self::set_timeout`] (test observable).
    #[cfg(test)]
    connect_timeout: Option<Duration>,
    base_url: String,
    api_key: Option<String>,
    /// Model id sent with each request (a public field; set it directly).
    pub model: String,
    pub temperature: Option<f32>,
    /// Prompt-caching strategy (default [`CacheMode::Off`]).
    cache: CacheMode,
    /// Use the extended 1-hour cache TTL instead of the ~5-minute default.
    cache_1h: bool,
    /// Reasoning-effort label; sent as `reasoning_effort` when it names a known
    /// level (see [`crate::normalize_effort`]).
    effort: Option<String>,
    /// Opt-in request parameters (`max_tokens`, `top_p`, `seed`, `stop`,
    /// `include_usage`) applied to each request.
    params: crate::RequestParams,
    /// Extra HTTP headers (provider-configured) sent with every request.
    extra_headers: Vec<(String, String)>,
    /// OpenAI's `prompt_cache_key`: a caller-chosen routing hint combined with
    /// the prompt-prefix hash when OpenAI looks for a cache entry. Sent on the
    /// two OpenAI-shaped backends only ([`Backend::OpenAi`], [`Backend::Responses`]);
    /// the native Anthropic Messages API has no such field and would 400 on it.
    /// See [`Client::set_prompt_cache_key`] for why it must be set.
    prompt_cache_key: Option<String>,
    /// Whether Codex requests use the Responses Lite framing advertised by the
    /// authenticated ChatGPT model catalog.
    responses_lite: bool,
    /// Whether requests go out as the ChatGPT plan login sends them
    /// ([`Client::set_chatgpt_plan`]).
    chatgpt_plan: bool,
    /// Catalog-authoritative modalities for the current authenticated ChatGPT
    /// model. `None` falls back to models.dev/unknown-model behavior.
    input_modalities: Option<Vec<String>>,
    /// Wire effort substituted when the configured/display effort is `ultra`.
    /// Catalog-driven and cleared whenever the model/provider changes.
    ultra_effort_override: Option<String>,
    /// The conversation id, sent as `x-opencode-session` to the OpenCode
    /// gateway (`opencode.ai` — Zen and Go) and as `CommandCode-Session-Id` to
    /// Command Code (`commandcode.ai`). Both gateways group a conversation's
    /// requests by it for session affinity and prompt caching; OpenCode errors
    /// on requests missing it since 2026-09-06, and Command Code requires it on
    /// chat/responses/messages requests (GOAT/Pro/Max plans fail 400
    /// `session_id_required` without it). `None` = no header (a client never
    /// told its conversation id must not invent one). Installed via
    /// [`Client::set_session_id`].
    session_id: Option<String>,
    system_cache_split: Option<usize>,
    /// Azure OpenAI API version. When set, requests append `?api-version=<v>` and
    /// authenticate with an `api-key` header instead of `Bearer` (Azure is still
    /// the OpenAI chat-completions wire, just a different URL + auth).
    api_version: Option<String>,
    /// The user's per-attachment size ceiling (`max_attachment_bytes`), or
    /// `None` for the provider defaults. Applied by [`Client::check_attachments`]
    /// — the gate every request passes through — see
    /// [`crate::media::check_attachments`].
    max_attachment_bytes: Option<usize>,
    /// Wire protocol, derived from `base_url`.
    backend: Backend,
    /// The rate-limit buckets the **last successful** native-Anthropic response
    /// reported, read off its `anthropic-ratelimit-*` headers.
    ///
    /// Shared across clones and reset by [`Client::set_base_url`], like
    /// `resolved_model`: the report belongs to the endpoint that answered, so a
    /// mid-session provider switch must not leave the previous account's quota
    /// on screen. `None` means no response has reported any — which is every
    /// OpenAI-compatible and Codex endpoint, since neither sends these headers
    /// (Codex's own quota goes to [`Self::quota`]).
    rate_limits: std::sync::Arc<std::sync::Mutex<Option<crate::RateLimits>>>,
    /// The account quota (plan windows, credits, plan tier) the ChatGPT/Codex
    /// backend reported on its last successful response: its `x-codex-*`
    /// headers, then any `codex.rate_limits` event in its stream folded in. On
    /// an OpenCode Go endpoint ([`Self::opencode_go`]), the limits its 429s
    /// named as spent instead.
    ///
    /// Beside [`Self::rate_limits`], not in place of it: those are Anthropic's
    /// per-model API rate limits, counted in requests and tokens, and this is a
    /// subscription's usage windows. Shared across clones and reset by
    /// [`Client::set_base_url`] for the same reason as `rate_limits`.
    quota: std::sync::Arc<std::sync::Mutex<Option<crate::QuotaReport>>>,
    /// Whether this endpoint is OpenCode Go ([`is_opencode_go`]), whose 429
    /// `GoUsageLimitError` names the usage limit it spent: read into
    /// [`Self::quota`] (see [`crate::go_quota`]). Derived from `base_url`, like
    /// `backend`.
    opencode_go: bool,
    /// What [`UNNAMED_MODEL`] resolved to at this endpoint, once asked.
    ///
    /// `None` = not asked yet; `Some(None)` = asked, and the endpoint named
    /// nothing usable (unreachable, or serving more than one model, where
    /// picking one would be a guess). Shared across clones and reset by
    /// [`Client::set_base_url`], since the answer is a property of the endpoint.
    resolved_model: std::sync::Arc<std::sync::Mutex<Option<Option<String>>>>,
    /// The canonical provider name this client talks to, used with the
    /// endpoint and key to key the shared admission gate
    /// ([`Self::provider_gate`]). `None` keys the gate by `""` — a probe or a
    /// test client that never named its provider still shares one gate per
    /// endpoint.
    provider_name: Option<String>,
    /// The admission policy applied to the provider's shared gate, set from
    /// the `[providers.*]` table by [`Self::set_provider_pacing`].
    gate_policy: crate::GatePolicy,
    /// Whether the API key is a rotating OAuth access token rather than a
    /// stable credential. The provider's gate is then keyed without the key
    /// digest ([`Self::set_oauth_key_rotates`]), because a token refresh
    /// installs a new `api_key` and must not mint a new gate.
    oauth_key_rotates: bool,
}

impl Client {
    /// Detect the request backend an endpoint uses without constructing a client.
    pub fn backend_for(base_url: &str) -> Backend {
        detect_backend(base_url)
    }
}

/// Whether hrdr will speak the **native Anthropic Messages API** at `base_url`.
///
/// The predicate form of [`Client::backend_for`] for callers that only need the
/// Anthropic decision (does this endpoint consume `cache_control`?) rather than
/// branching over every backend.
pub fn is_anthropic_backend(base_url: &str) -> bool {
    detect_backend(base_url) == Backend::Anthropic
}

impl Client {
    /// `base_url` should include the `/v1` suffix where the provider uses one,
    /// e.g. `http://localhost:8080/v1`.
    ///
    /// Panics only when the HTTP client cannot be built — the one failure
    /// [`Self::try_new`] returns, which is normally a TLS backend that fails to
    /// initialize. Use `try_new` where aborting on that is unacceptable.
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        model: impl Into<String>,
    ) -> Self {
        Self::try_new(base_url, api_key, model).expect("reqwest client")
    }

    /// [`Self::new`], but fallible: building the HTTP client can fail when the
    /// TLS backend cannot initialize, and that failure is returned instead of
    /// aborting the process. Identical in every other way.
    pub fn try_new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        model: impl Into<String>,
    ) -> Result<Client> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        let model = model.into();
        let backend = detect_backend_for_model(&base_url, &model);
        let opencode_go = is_opencode_go(&base_url);
        Ok(Self {
            http: crate::client_builder()
                .timeout(Duration::from_secs(300))
                // Never follow a redirect: a 307/308 replay carries the auth
                // headers (`x-api-key`/`api-key`/Bearer) verbatim to the new
                // host — reqwest's `remove_sensitive_headers` strips only
                // Authorization/Cookie on a cross-host hop, so the others
                // would leak to a host the user never authorized (including an
                // https→http downgrade). POST chat endpoints never
                // legitimately redirect.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .context("building the HTTP client")?,
            timeouts: StreamTimeouts::default(),
            #[cfg(test)]
            connect_timeout: None,
            base_url,
            api_key,
            model,
            temperature: None,
            cache: CacheMode::Off,
            cache_1h: false,
            effort: None,
            params: crate::RequestParams::default(),
            extra_headers: Vec::new(),
            session_id: None,
            prompt_cache_key: None,
            responses_lite: false,
            chatgpt_plan: false,
            input_modalities: None,
            ultra_effort_override: None,
            system_cache_split: None,
            api_version: None,
            max_attachment_bytes: None,
            backend,
            resolved_model: std::sync::Arc::new(std::sync::Mutex::new(None)),
            rate_limits: std::sync::Arc::new(std::sync::Mutex::new(None)),
            quota: std::sync::Arc::new(std::sync::Mutex::new(None)),
            opencode_go,
            provider_name: None,
            gate_policy: crate::GatePolicy::UNLIMITED,
            oauth_key_rotates: false,
        })
    }

    pub fn with_temperature(mut self, t: f32) -> Self {
        self.temperature = Some(t);
        self
    }

    /// Set the prompt-caching strategy (builder form).
    pub fn with_cache(mut self, cache: CacheMode) -> Self {
        self.cache = cache;
        self
    }

    /// Set the prompt-caching strategy (e.g. after a mid-session provider switch).
    pub fn set_cache(&mut self, cache: CacheMode) {
        self.cache = cache;
    }

    /// Use the extended 1-hour cache TTL (`true`) or the default ~5-minute
    /// ephemeral (`false`).
    pub fn set_cache_ttl_1h(&mut self, one_hour: bool) {
        self.cache_1h = one_hour;
    }

    /// Whether the extended 1-hour cache TTL is in force.
    ///
    /// Exposed for **pricing**, not for request building: a cache *write* is
    /// billed at 1.25x the input rate on the 5-minute TTL and 2x on the 1-hour
    /// one, so a caller estimating the cost of a call has to know which one this
    /// client asked for. The client is the only thing that does — the TTL is set
    /// per identity, alongside the cache mode, and can change on a `/model`
    /// switch — so reading it back from here is what keeps the estimate and the
    /// request describing the same call.
    pub fn cache_ttl_1h(&self) -> bool {
        self.cache_1h
    }

    /// Set OpenAI's `prompt_cache_key` — the routing hint that decides whether
    /// hrdr's long, highly repetitive prompt prefix actually *hits* OpenAI's
    /// prompt cache. `None` omits the field.
    ///
    /// Why this is not optional in practice: OpenAI combines this value with the
    /// prompt-prefix hash when picking a cache entry, and **on GPT-5.6 models
    /// setting it is mandatory for reliable cache matching**. Without it hrdr
    /// sends a prompt that is *eligible* for caching (the system prompt alone
    /// clears the 1024-token floor caching requires) and still misses, paying
    /// full uncached input price on every round of every turn.
    ///
    /// Why the value must be per-conversation — neither per-process nor
    /// per-request. OpenAI's guidance is to use the key *consistently across
    /// requests that share a long common prefix*, and to keep each key's traffic
    /// to roughly **15 requests per minute**. One key per agent lands exactly on
    /// that: every request in a conversation shares the same system prompt and a
    /// growing history, so they share a prefix and belong on one key; a
    /// process-wide constant would pool unrelated conversations (different
    /// prefixes, and busy sessions blow past the rpm guidance), while a
    /// per-request value shares a prefix with nothing and defeats the parameter
    /// entirely.
    ///
    /// Applied to the OpenAI chat-completions body (in [`Client::body_json`]) and
    /// the Responses body (in [`crate::codex::build_body`]). The native Anthropic
    /// backend never sees it: the Messages API has no such field, and Anthropic
    /// rejects unknown top-level parameters.
    ///
    /// On the ChatGPT Codex endpoint and for ChatGPT plan use
    /// ([`Client::set_chatgpt_plan`]) the key also goes out as the `session-id`
    /// header, which is what routes a conversation to its cache there.
    pub fn set_prompt_cache_key(&mut self, key: Option<String>) {
        self.prompt_cache_key = key;
    }

    /// The `prompt_cache_key` currently in force — so a caller that reconfigures
    /// the client for a new identity can assert the key survived the switch
    /// (a dropped key is a silent, invisible cache miss, not an error).
    pub fn prompt_cache_key(&self) -> Option<&str> {
        self.prompt_cache_key.as_deref()
    }

    /// Enable or disable Codex Responses Lite framing for this model.
    pub fn set_responses_lite(&mut self, enabled: bool) {
        self.responses_lite = enabled;
    }

    /// Whether Codex Responses Lite framing is currently enabled.
    pub fn responses_lite(&self) -> bool {
        self.responses_lite
    }

    /// Install authenticated ChatGPT catalog modalities for attachment checks.
    pub fn set_input_modalities(&mut self, modalities: Option<Vec<String>>) {
        self.input_modalities = modalities;
    }

    /// Catalog-authoritative modalities currently installed for this model.
    pub fn input_modalities(&self) -> Option<&[String]> {
        self.input_modalities.as_deref()
    }

    /// Install the catalog's wire mapping for the display-only `ultra` effort.
    /// `None` clears model-specific state on a model/provider switch.
    pub fn set_ultra_effort_override(&mut self, effort: Option<String>) {
        self.ultra_effort_override = effort.and_then(|value| crate::normalize_effort(&value));
    }

    /// Current model-specific `ultra` wire mapping.
    pub fn ultra_effort_override(&self) -> Option<&str> {
        self.ultra_effort_override.as_deref()
    }

    /// Set the reasoning-effort label; only recognized levels
    /// ([`crate::normalize_effort`]) are actually sent.
    pub fn set_effort(&mut self, effort: Option<String>) {
        self.effort = effort;
    }

    /// Current reasoning-effort label, including display-only values.
    pub fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    /// Set the opt-in request parameters (`max_tokens`, `top_p`, `seed`, `stop`,
    /// `include_usage`).
    pub fn set_params(&mut self, params: crate::RequestParams) {
        self.params = params;
    }

    /// Stop sending a parameter this endpoint rejected as unsupported (see
    /// [`crate::unsupported_param`]), so the retry — and every later request —
    /// omits it.
    ///
    /// The wire-name → field mapping lives here, next to the bodies that write
    /// those names ([`Client::body_json`], [`crate::codex::build_body`],
    /// [`crate::anthropic`]), rather than in the agent: a caller recovering from
    /// a rejection knows *that* a parameter was refused, and should not also
    /// have to know which of this struct's fields backs it.
    pub fn clear_unsupported_param(&mut self, param: crate::UnsupportedParam) {
        match param {
            crate::UnsupportedParam::MaxTokens => self.params.max_tokens = None,
            crate::UnsupportedParam::Temperature => self.temperature = None,
            crate::UnsupportedParam::TopP => self.params.top_p = None,
            crate::UnsupportedParam::PromptCacheKey => self.prompt_cache_key = None,
            crate::UnsupportedParam::ReasoningEffort => self.effort = None,
        }
    }

    /// The opt-in request parameters currently in force.
    ///
    /// Exists so a caller can make a **scoped** change — one out-of-band request
    /// with a different output cap — and put back exactly what it found, rather
    /// than reconstructing the session's parameters from a config it may no
    /// longer have (see `hrdr_agent`'s summarization call).
    pub fn params(&self) -> &crate::RequestParams {
        &self.params
    }

    /// Rebuild the HTTP client with `connect` as its **connect-only** timeout
    /// (replacing [`Client::new`]'s overall request deadline, which would cap a
    /// healthy long stream). `None` sets no connect timeout at all. Stream
    /// response-header and idle-chunk deadlines are configured separately with
    /// [`Self::set_stream_timeouts`]. A build error keeps the current client.
    pub fn set_timeout(&mut self, connect: Option<std::time::Duration>) {
        let mut builder = crate::client_builder();
        if let Some(dur) = connect {
            builder = builder.connect_timeout(dur);
        }
        // Same redirect policy as `try_new`: auth headers must never ride a
        // 307/308 to a host the user didn't configure.
        builder = builder.redirect(reqwest::redirect::Policy::none());
        if let Ok(http) = builder.build() {
            self.http = http;
            #[cfg(test)]
            {
                self.connect_timeout = connect;
            }
        }
    }

    /// Set the time-to-first-byte (response headers) and inter-chunk idle
    /// deadlines applied to every streaming chat backend. `None` on either
    /// field disables that timer.
    pub fn set_stream_timeouts(&mut self, timeouts: StreamTimeouts) {
        self.timeouts = timeouts;
    }

    /// Set the provider-configured extra headers sent with every request.
    pub fn set_headers(&mut self, headers: Vec<(String, String)>) {
        self.extra_headers = headers;
    }

    /// Send requests as ChatGPT plan use of the public Responses API (`true`):
    /// the Responses backend whatever the URL says, the prompt in a
    /// `developer` message, no field that route refuses, and its error codes.
    ///
    /// The login decides this, not the URL: an API key on the same endpoint
    /// speaks chat completions. The caller sets it only for a client whose key
    /// is a ChatGPT plan token.
    pub fn set_chatgpt_plan(&mut self, on: bool) {
        self.chatgpt_plan = on;
        self.redetect_backend();
    }

    fn redetect_backend(&mut self) {
        self.backend = if self.chatgpt_plan {
            Backend::Responses
        } else {
            detect_backend_for_model(&self.base_url, &self.model)
        };
    }

    /// Replace the model id sent with each request and re-detect the wire
    /// backend for it — Command Code serves Claude models only on `/messages`.
    pub fn set_model(&mut self, model: impl Into<String>) {
        self.model = model.into();
        self.redetect_backend();
    }

    /// Set the conversation id this client sends as `x-opencode-session` to
    /// OpenCode endpoints (`opencode.ai`) and as `CommandCode-Session-Id` to
    /// Command Code (`commandcode.ai`), or `None` to send none. See the field
    /// docs for what the header is for and when it goes on the wire.
    pub fn set_session_id(&mut self, id: Option<String>) {
        self.session_id = id;
    }

    /// The session id currently installed ([`Client::set_session_id`]) — so a
    /// caller that mints or replaces the id can assert the client actually
    /// carries the new value (a dropped install is invisible until a request
    /// to the OpenCode gateway goes out without the header it requires).
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Whether an extra header with `name` (case-insensitive) is currently set.
    pub fn extra_headers_contains(&self, name: &str) -> bool {
        self.extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(name))
    }

    /// Whether a credential (API key, or an injected OAuth bearer) is currently
    /// set. Returns only the presence bit — never the secret — so a caller can
    /// assert a credential was cleared without being able to read it.
    pub fn has_api_key(&self) -> bool {
        self.api_key.as_ref().is_some_and(|k| !k.is_empty())
    }

    /// Set the Azure OpenAI API version (enables the Azure URL + `api-key` auth
    /// quirks); `None` for a standard OpenAI-compatible endpoint.
    /// Byte offset in the system prompt where the cache-stable prefix ends.
    ///
    /// The caller assembles the prompt least-volatile-first, so everything below
    /// this offset repeats across runs while the tail (working directory, date)
    /// does not. Used only by the native Anthropic path, which turns it into a
    /// second `cache_control` breakpoint; other backends ignore it.
    pub fn set_system_cache_split(&mut self, at: Option<usize>) {
        self.system_cache_split = at;
    }

    /// The cache-split offset currently in force — so a caller that rebuilds the
    /// system prompt can assert the boundary it installed describes the text it
    /// installed (an offset from a *different* build closes the breakpoint in the
    /// wrong place, silently losing the prefix cache hit).
    pub fn system_cache_split(&self) -> Option<usize> {
        self.system_cache_split
    }

    pub fn set_api_version(&mut self, api_version: Option<String>) {
        self.api_version = api_version;
    }

    /// Set the per-attachment size ceiling in encoded bytes (the user's
    /// `max_attachment_bytes`), or `None` to use each type's provider default.
    /// Enforced in [`Client::check_attachments`], ahead of every request.
    pub fn set_max_attachment_bytes(&mut self, max: Option<usize>) {
        self.max_attachment_bytes = max;
    }

    /// The per-attachment ceiling currently in force — so a caller that
    /// configured one can assert the value it installed is the value the gate
    /// will use (a dropped cap is invisible until a request the user meant to
    /// refuse goes out).
    pub fn max_attachment_bytes(&self) -> Option<usize> {
        self.max_attachment_bytes
    }

    /// Build a request URL for `path` (e.g. `chat/completions`), appending the
    /// Azure `?api-version=` query when configured.
    fn url(&self, path: &str) -> String {
        match &self.api_version {
            Some(v) => format!("{}/{path}?api-version={v}", self.base_url),
            None => format!("{}/{path}", self.base_url),
        }
    }

    /// The current endpoint base URL (including the `/v1` suffix where the
    /// provider uses one).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// How this endpoint prices an image
    /// ([`crate::media::Attachment::estimated_tokens`]).
    ///
    /// Reads the backend already detected for the wire format rather than
    /// re-deciding from the URL, so a request's shape and its cost estimate can
    /// never disagree about which provider they are talking to — including
    /// through [`Client::set_backend_for_test`], where the URL says nothing.
    pub fn token_target(&self) -> crate::media::TokenTarget {
        match self.backend {
            Backend::Anthropic => crate::media::TokenTarget::Anthropic,
            Backend::OpenAi | Backend::Responses => crate::media::TokenTarget::OpenAi,
        }
    }

    /// Repoint the client at a different endpoint (for mid-session provider switch).
    pub fn set_base_url(&mut self, base_url: impl Into<String>) {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self.redetect_backend();
        self.opencode_go = is_opencode_go(&self.base_url);
        // "Whatever this endpoint serves" is a different answer at a different
        // endpoint. A stale one would send the previous server's model id to
        // the new one — the exact 404 this resolution exists to avoid.
        *self
            .resolved_model
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        // The quota report belongs to the endpoint that answered too: leaving it
        // would show the previous provider's (or account's) windows against a
        // different one's usage.
        *self.rate_limits.lock().unwrap_or_else(|p| p.into_inner()) = None;
        *self.quota.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// The rate-limit buckets the last successful native-Anthropic response
    /// reported, if it reported any.
    ///
    /// **Successful** is the load-bearing word: the headers are read off a
    /// response that is about to be streamed, so a 429's own
    /// `anthropic-ratelimit-*` headers never reach this slot — the error path
    /// returns before the report is read. A refused call therefore leaves the
    /// previous report standing, which is the last figure the provider actually
    /// stated.
    ///
    /// `None` when no response has carried the headers, which is every
    /// OpenAI-compatible and Codex endpoint: neither sends them (Codex reports
    /// its plan windows instead, through [`Self::quota_report`]). Read after a
    /// turn to surface the provider's own report — see
    /// `hrdr_agent::AgentUsage::rate_limits`.
    pub fn rate_limits(&self) -> Option<crate::RateLimits> {
        *self.rate_limits.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The account quota the last successful ChatGPT/Codex response reported:
    /// its plan windows, credits and plan tier.
    ///
    /// Replaced by each response's headers, which name every limit, and
    /// updated by a `codex.rate_limits` event in its stream, which names one.
    /// On an OpenCode Go endpoint, the limits its 429 `GoUsageLimitError`s
    /// named, each exhausted until its `Retry-After`, folded in one by one and
    /// kept through later successful calls (a free model's call succeeds with
    /// a limit spent). `None` when nothing was reported, and on every other
    /// backend. Read after a call — see `hrdr_agent::AgentUsage::quota`.
    pub fn quota_report(&self) -> Option<crate::QuotaReport> {
        self.quota.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Point this client at `backend` regardless of what [`detect_backend`] says
    /// about its `base_url`.
    ///
    /// Test-only, and the only way the native backends can be exercised at all:
    /// detection keys on the **host**, so a mock server bound to `127.0.0.1` is
    /// always [`Backend::OpenAi`] and [`Client::chat_stream`] never dispatches to
    /// [`crate::anthropic`] / [`crate::codex`]. Everything those two do *after*
    /// their event loop — the thinking-block and reasoning-item flushes, the
    /// missing-terminator truncation errors — is unreachable without this, which
    /// is why it is not dead code even though nothing in the crate proper calls
    /// it. It mutates one client instance and touches no shared state, so
    /// parallel tests cannot race through it.
    ///
    /// Used by the library's unit tests and by the
    /// `tests/wire_log_native_backends.rs` integration binary — which needs it
    /// precisely because the wire log's env var forces the tests there, while
    /// host-keyed detection would otherwise route a `127.0.0.1` mock to
    /// [`Backend::OpenAi`].
    #[doc(hidden)]
    pub fn set_backend_for_test(&mut self, backend: Backend) {
        self.backend = backend;
    }

    /// Treat this endpoint as OpenCode Go (or not) regardless of its
    /// `base_url`, for the same reason [`Self::set_backend_for_test`] exists:
    /// a `127.0.0.1` mock is never `opencode.ai`, so a Go refusal could not be
    /// served to a client that reads it without this.
    #[doc(hidden)]
    pub fn set_opencode_go_for_test(&mut self, opencode_go: bool) {
        self.opencode_go = opencode_go;
    }

    /// Replace the API key (or clear it with `None`).
    pub fn set_api_key(&mut self, api_key: Option<String>) {
        self.api_key = api_key;
    }

    /// Identify the provider this client talks to and the admission policy for
    /// its shared gate. Called from the single writer of the agent's identity
    /// ([`crate::Client::set_base_url`]'s callers in hrdr-agent), so the gate a
    /// request resolves follows a mid-session provider switch at once.
    ///
    /// The gate itself is looked up per request from the provider name,
    /// endpoint and key in force (`self.provider_gate`), so a switched client
    /// talks through the new provider's gate without carrying any old state.
    pub fn set_provider_pacing(&mut self, provider: Option<String>, policy: crate::GatePolicy) {
        self.provider_name = provider;
        self.gate_policy = policy;
    }

    /// Tell the client whether its API key is a rotating OAuth access token
    /// (`true`) rather than a stable credential.
    ///
    /// A rotating token is refreshed into a *new* `api_key` mid-session (see
    /// hrdr-agent's `refresh_oauth_if_needed`). The gate key hashes the key so
    /// two accounts at one endpoint get two limits, but hashing a rotating
    /// token would mint a fresh gate on every refresh — dropping the
    /// provider's cool-down, pacing and stagger and leaving the old gate in the
    /// registry forever. With this set, an OAuth client's gate is keyed by
    /// provider and endpoint alone; the account is the stored login, not the
    /// token string.
    pub fn set_oauth_key_rotates(&mut self, rotates: bool) {
        self.oauth_key_rotates = rotates;
    }

    /// The shared admission gate for the provider this client currently
    /// targets: keyed by provider name, endpoint and a digest of the key, so
    /// every agent on one provider — main, sub-agents, compaction — queues
    /// through one gate while another provider is untouched. A rotating OAuth
    /// token is left out of the key ([`Self::set_oauth_key_rotates`]).
    pub fn provider_gate(&self) -> std::sync::Arc<crate::ProviderGate> {
        let api_key = if self.oauth_key_rotates {
            None
        } else {
            self.api_key.as_deref()
        };
        let key = crate::ProviderKey::new(
            self.provider_name.as_deref().unwrap_or(""),
            &self.base_url,
            api_key,
        );
        crate::gate_for(key, self.gate_policy)
    }
}

#[cfg(test)]
mod tests;
