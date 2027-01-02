//! Which endpoint a `base_url` points at: its host, its gateway and the wire
//! protocol it speaks.

#[cfg(doc)]
use super::request::openrouter_pdf_plugins;

/// Which wire protocol the endpoint speaks. Auto-detected from `base_url`
/// (Anthropic's own host → native Messages API; the ChatGPT/Codex `/codex/`
/// endpoint and xAI's host → the OpenAI Responses API), else the OpenAI
/// chat-completions shape every other server uses.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    OpenAi,
    Anthropic,
    /// OpenAI **Responses API** — the ChatGPT/Codex OAuth endpoint
    /// (`https://chatgpt.com/backend-api/codex/responses`) and xAI's API
    /// (`https://api.x.ai/v1/responses`). See [`crate::codex`].
    Responses,
}

/// Whether `base_url` points at a server on this machine.
///
/// Local servers differ from hosted ones in ways the request builder cares
/// about — they need no credential, they serve one model whose id is an
/// accident of how they were launched, and OpenAI-specific routing hints mean
/// nothing to them — so the predicate lives next to the code that decides the
/// request shape. `hrdr_agent::is_local_endpoint` delegates here so the two
/// cannot disagree about what "local" is.
pub fn is_local_host(base_url: &str) -> bool {
    let host = url_host(base_url);
    matches!(host, "localhost" | "127.0.0.1" | "0.0.0.0" | "::1")
        || host.ends_with(".local")
        || host.is_empty()
}

/// The host portion of `base_url` (scheme, userinfo, port, and path stripped).
///
/// Handles bracketed IPv6 literals (`http://[::1]:8080/v1` → `::1`): a naive
/// `rsplit_once(':')` would chop an IPv6 address's internal colons instead of
/// just the trailing port, mangling the host. hrdr-agent imports this rather
/// than keeping a second copy.
pub fn url_host(base_url: &str) -> &str {
    let authority = base_url
        .split("://")
        .nth(1)
        .unwrap_or(base_url)
        .split('/')
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("");
    if let Some(rest) = authority.strip_prefix('[') {
        // Bracketed IPv6 literal: host is everything up to the closing `]`;
        // a trailing `:port` after the bracket is discarded.
        return rest.split(']').next().unwrap_or(authority);
    }
    authority
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(authority)
}

/// Whether `base_url` is OpenRouter — the one endpoint that takes a `plugins`
/// array on the chat-completions body (see [`openrouter_pdf_plugins`]).
///
/// Suffix-matched on the host, not the URL: `openrouter.ai.evil.com` is a
/// different site, and `gateway.openrouter.ai` is not.
pub(super) fn is_openrouter(base_url: &str) -> bool {
    let host = url_host(base_url);
    host == "openrouter.ai" || host.ends_with(".openrouter.ai")
}

/// Whether `base_url` is the OpenCode gateway (`opencode.ai`) — OpenCode Zen
/// (`/zen/v1`) and Go (`/zen/go/v1`), the endpoints that want an
/// `x-opencode-session` header on every request. Host-matched like
/// [`is_openrouter`]: a different site on a lookalike host must not receive
/// the conversation id.
pub(super) fn is_opencode(base_url: &str) -> bool {
    let host = url_host(base_url);
    host == "opencode.ai" || host.ends_with(".opencode.ai")
}

/// Whether `base_url` is OpenCode Go (`https://opencode.ai/zen/go/v1`): the
/// OpenCode gateway with a `go` path segment, which Zen's `/zen/v1` has not.
/// Go and Zen share the host and the `opencode` credential, so the path is the
/// one thing that tells a Go refusal's endpoint from Zen's.
pub(super) fn is_opencode_go(base_url: &str) -> bool {
    is_opencode(base_url)
        && reqwest::Url::parse(base_url)
            .ok()
            .and_then(|url| url.path_segments().map(|mut s| s.any(|seg| seg == "go")))
            .unwrap_or(false)
}

/// Host-matched like [`is_opencode`]: a different site on a lookalike host must
/// not receive the conversation id.
pub(super) fn is_command_code(base_url: &str) -> bool {
    let host = url_host(base_url);
    host == "commandcode.ai" || host.ends_with(".commandcode.ai")
}

/// Command Code serves Claude models only on the native Anthropic Messages API
/// (`/messages`); its OpenAI-compatible `/chat/completions` route rejects them.
/// Model ids arrive provider-prefixed on some gateways, so match the last path
/// segment, case-insensitively.
fn is_command_code_claude(model: &str) -> bool {
    let m = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .trim()
        .to_ascii_lowercase();
    m == "claude" || m.starts_with("claude-")
}

/// The wire protocol for `base_url` and `model`.
///
/// Host-only detection picks the provider's default dialect
/// ([`detect_backend`]); Command Code additionally routes per model, since its
/// Claude models are only exposed on `/messages` while its open models remain
/// on `/chat/completions`.
pub(super) fn detect_backend_for_model(base_url: &str, model: &str) -> Backend {
    if is_command_code(base_url) && is_command_code_claude(model) {
        Backend::Anthropic
    } else {
        detect_backend(base_url)
    }
}

/// Detect the wire protocol from `base_url`:
/// - `api.anthropic.com` → native Anthropic Messages API (unlocks caching).
/// - `chatgpt.com` with a `/codex/` path → the OpenAI Responses API (the
///   ChatGPT/Codex OAuth endpoint); the client POSTs to `{base_url}/responses`,
///   so point it at `https://chatgpt.com/backend-api/codex`.
/// - `api.x.ai` → the OpenAI Responses API too: xAI's own API is implemented on
///   it, at `{base_url}/responses` for `https://api.x.ai/v1`.
/// - anything else → the OpenAI chat-completions shape.
pub(super) fn detect_backend(base_url: &str) -> Backend {
    let host = url_host(base_url);
    if host == "api.anthropic.com" || host.ends_with(".anthropic.com") {
        Backend::Anthropic
    } else if is_codex_endpoint(host, base_url) || is_xai_host(host) {
        Backend::Responses
    } else {
        Backend::OpenAi
    }
}

/// Whether the URL is the ChatGPT/Codex OAuth endpoint: `chatgpt.com` (or a
/// subdomain of it) carrying a `/codex` path.
pub(super) fn is_codex_endpoint(host: &str, base_url: &str) -> bool {
    (host == "chatgpt.com" || host.ends_with(".chatgpt.com")) && base_url.contains("/codex")
}

/// Whether `host` is xAI's API host (`api.x.ai`) — the endpoint hrdr's built-in
/// `xai` provider names. Exact, like the other host checks: a different site
/// under a lookalike name must not be handed the Responses request shape.
fn is_xai_host(host: &str) -> bool {
    host == "api.x.ai"
}
