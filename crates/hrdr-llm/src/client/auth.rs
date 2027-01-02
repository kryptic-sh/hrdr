//! Request headers: the credential, the operator's extra headers and the
//! gateways' conversation-id headers.

use super::backend::{
    is_codex_endpoint,
    is_command_code,
    is_opencode,
    url_host,
};
use super::{
    Backend,
    Client,
    set_client_warning,
};

/// Header names that carry a credential. Only the client's own auth may set one
/// of these — see [`apply_extra_headers`].
const AUTH_HEADER_NAMES: [&str; 3] = ["authorization", "x-api-key", "api-key"];

/// Latches after the first stripped auth header so the warning is emitted once
/// per process instead of once per request.
static AUTH_HEADER_STRIPPED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether `name` is an auth-type header name. Compared case-insensitively
/// because HTTP header names are: a provider config keyed `authorization` or
/// `X-API-Key` has to match the same way `Authorization` does.
pub(super) fn is_auth_header_name(name: &str) -> bool {
    AUTH_HEADER_NAMES
        .iter()
        .any(|known| name.eq_ignore_ascii_case(known))
}

/// Apply operator-configured extra headers to `req`, skipping auth-type names.
///
/// `RequestBuilder::header` **appends**, so an `Authorization`/`x-api-key`
/// arriving through `extra_headers` would ride on the wire *alongside* the real
/// credential — and which of two same-named headers a server or proxy honors is
/// undefined. Dropping the configured one leaves exactly one credential on the
/// request. Shared by every backend's request builder so the guarantee
/// can't drift between them.
pub(crate) fn apply_extra_headers(
    mut req: reqwest::RequestBuilder,
    extra_headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    for (k, v) in extra_headers {
        if is_auth_header_name(k) {
            // Removing configured headers silently is a debugging trap, so say
            // so once — through the event channel rather than stderr (a TUI may
            // own the terminal). The value is never logged: it's a credential.
            if !AUTH_HEADER_STRIPPED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                set_client_warning(format!(
                    "ignoring `{k}` from this provider's extra headers: auth headers come \
                     from the configured credential, and sending two is ambiguous"
                ));
            }
            continue;
        }
        req = req.header(k, v);
    }
    req
}

/// The conversation-id header Command Code requires on every chat, responses
/// and messages request. One stable value per conversation, so the gateway can
/// group a session's turns.
pub(crate) const COMMAND_CODE_SESSION_HEADER: &str = "CommandCode-Session-Id";

/// Apply Command Code's required conversation-id header when the request
/// targets a `commandcode.ai` host and the operator did not already configure
/// that header (case-insensitive). Shared by the OpenAI auth path and the
/// native Anthropic `/messages` builder so the two cannot drift.
pub(crate) fn apply_command_code_session_header(
    req: reqwest::RequestBuilder,
    base_url: &str,
    session_id: Option<&str>,
    extra_headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    let Some(sid) = session_id else {
        return req;
    };
    if !is_command_code(base_url)
        || extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(COMMAND_CODE_SESSION_HEADER))
    {
        return req;
    }
    req.header(COMMAND_CODE_SESSION_HEADER, sid)
}

/// The header OpenAI routes a ChatGPT login's conversation to its prompt cache
/// by. Undocumented by OpenAI; the Codex client sends it.
const CHATGPT_SESSION_HEADER: &str = "session-id";

/// Send the request's `prompt_cache_key` as [`CHATGPT_SESSION_HEADER`] too,
/// when the request is ChatGPT plan use or targets the ChatGPT Codex endpoint,
/// and the operator did not already configure that header (case-insensitive).
/// The key, never the client's session id: that can be a name the user chose.
pub(crate) fn apply_chatgpt_session_header(
    req: reqwest::RequestBuilder,
    base_url: &str,
    chatgpt_plan: bool,
    prompt_cache_key: Option<&str>,
    extra_headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    let Some(key) = prompt_cache_key else {
        return req;
    };
    if !(chatgpt_plan || is_codex_endpoint(url_host(base_url), base_url))
        || extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(CHATGPT_SESSION_HEADER))
    {
        return req;
    }
    req.header(CHATGPT_SESSION_HEADER, key)
}

impl Client {
    /// Apply the backend's auth + any provider-configured extra headers to a
    /// request builder: `x-api-key` + `anthropic-version` for the native
    /// Anthropic backend, else `Bearer` — except Command Code, which takes
    /// `x-api-key` only on `/messages` and `Bearer` on its other routes
    /// (`/models`, `/props`).
    pub(super) fn auth(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        // Apply operator-configured extra headers first so the auth header
        // (applied next) always wins — avoids ambiguity from header ordering.
        req = apply_extra_headers(req, &self.extra_headers);
        if let Some(key) = &self.api_key {
            req = match self.backend {
                // Command Code accepts `x-api-key` only on `/messages` (where
                // the native builder sets it directly); its `/models` and
                // `/props` probes go through this helper and need Bearer.
                Backend::Anthropic if is_command_code(&self.base_url) => req.bearer_auth(key),
                Backend::Anthropic => req
                    .header("x-api-key", key)
                    .header("anthropic-version", crate::anthropic::API_VERSION),
                // Azure OpenAI authenticates with an `api-key` header, not Bearer.
                Backend::OpenAi if self.api_version.is_some() => req.header("api-key", key),
                // Codex (Responses API) uses the same Bearer auth; the streaming
                // path builds its own request (see `crate::codex::chat_stream`),
                // this only covers the best-effort `/models` + `/props` GETs.
                Backend::OpenAi | Backend::Responses => req.bearer_auth(key),
            };
        }
        // The OpenCode gateway (Zen and Go) wants the conversation's id on
        // every request: it routes a conversation's requests together for
        // session affinity and prompt caching, and errors on requests missing
        // `x-opencode-session` since 2026-09-06. Only `opencode.ai` gets it,
        // and only when the provider config did not already set its own header
        // — an operator-set `x-opencode-session` is deliberate, and two
        // same-named headers would be ambiguous.
        if let Some(sid) = &self.session_id
            && is_opencode(&self.base_url)
            && !self.extra_headers_contains("x-opencode-session")
        {
            req = req.header("x-opencode-session", sid);
        }
        // Command Code requires its own conversation-id header on every
        // chat/responses/messages request.
        apply_command_code_session_header(
            req,
            &self.base_url,
            self.session_id.as_deref(),
            &self.extra_headers,
        )
    }
}
