//! Endpoint detection: the backend, the token target and the URL host.

use super::*;

#[test]
fn backend_detected_from_host() {
    assert_eq!(
        detect_backend("https://api.anthropic.com/v1"),
        Backend::Anthropic
    );
    assert_eq!(detect_backend("https://api.openai.com/v1"), Backend::OpenAi);
    assert_eq!(detect_backend("http://localhost:8080/v1"), Backend::OpenAi);
    // ChatGPT/Codex OAuth endpoint → the Responses API backend.
    assert_eq!(
        detect_backend("https://chatgpt.com/backend-api/codex"),
        Backend::Responses
    );
    // chatgpt.com without a `/codex/` path is not the Responses backend.
    assert_eq!(
        detect_backend("https://chatgpt.com/backend-api"),
        Backend::OpenAi
    );
}

/// xAI's API is implemented on the OpenAI Responses API, so its host selects
/// that backend. The match is on the host itself: a lookalike domain is a
/// different site and keeps the chat-completions shape.
#[test]
fn the_xai_api_is_on_the_responses_backend() {
    assert_eq!(detect_backend("https://api.x.ai/v1"), Backend::Responses);
    for lookalike in [
        "https://api.x.ai.evil.com/v1",
        "https://notapi.x.ai/v1",
        "https://api.xai.com/v1",
    ] {
        assert_eq!(detect_backend(lookalike), Backend::OpenAi, "{lookalike}");
    }
}

/// How an image is priced follows the detected backend and nothing else, so
/// a request's shape and its token estimate cannot disagree about which
/// provider they are talking to. Both OpenAI dialects price alike; only the
/// native Messages API is charged Anthropic's 28px patches.
#[test]
fn the_token_target_follows_the_detected_backend() {
    let target = |url: &str| Client::new(url, None, "m").token_target();
    assert_eq!(
        target("https://api.anthropic.com/v1"),
        crate::media::TokenTarget::Anthropic
    );
    for url in [
        "https://api.openai.com/v1",
        "https://openrouter.ai/api/v1",
        "http://localhost:8080/v1",
        "https://chatgpt.com/backend-api/codex",
        "https://api.x.ai/v1",
    ] {
        assert_eq!(target(url), crate::media::TokenTarget::OpenAi, "{url}");
    }
    // Forced past detection, the estimate follows the force.
    let mut client = Client::new("http://127.0.0.1:9/v1", None, "m");
    client.set_backend_for_test(Backend::Anthropic);
    assert_eq!(client.token_target(), crate::media::TokenTarget::Anthropic);
}

#[test]
fn url_host_handles_bracketed_ipv6_literal() {
    // A naive `rsplit_once(':')` would chop this into `[:` / `:1]:8080`,
    // mangling the address. The bracket-aware parse must return the bare
    // address with the port stripped.
    assert_eq!(url_host("http://[::1]:8080/v1"), "::1");
    assert_eq!(url_host("https://[2001:db8::1]/v1"), "2001:db8::1");
    // Plain hostname + port still works.
    assert_eq!(url_host("http://localhost:8080/v1"), "localhost");
    // Anthropic detection must still work through the shared helper.
    assert_eq!(
        detect_backend("http://[::1]:8080/v1"),
        Backend::OpenAi,
        "an IPv6-literal endpoint must not mis-detect as Anthropic"
    );
}

#[test]
fn command_code_backend_follows_the_model() {
    let cc = "https://api.commandcode.ai/provider/v1";
    // Claude models answer only on `/messages`.
    for model in [
        "claude-sonnet-4-5",
        "Claude-Opus-5",
        "anthropic/claude-haiku-4-5",
    ] {
        let client = Client::new(cc, None, model);
        assert_eq!(client.backend, Backend::Anthropic, "{model}");
        assert_eq!(
            client.token_target(),
            crate::media::TokenTarget::Anthropic,
            "{model}"
        );
    }
    // Other Command Code models stay on chat completions; a Claude-lookalike
    // id only counts as Claude when it is exactly `claude` or `claude-*`.
    for model in ["gpt-5", "glm-5-flash", "deepseek-v4-flash", "claudette-1"] {
        let client = Client::new(cc, None, model);
        assert_eq!(client.backend, Backend::OpenAi, "{model}");
        assert_eq!(
            client.token_target(),
            crate::media::TokenTarget::OpenAi,
            "{model}"
        );
    }
    assert_eq!(Client::new(cc, None, "claude").backend, Backend::Anthropic);
    // Host-only detection is unchanged.
    assert_eq!(Client::backend_for(cc), Backend::OpenAi);

    // Non-Command-Code hosts ignore the model name.
    assert_eq!(
        Client::new("https://api.anthropic.com/v1", None, "gpt-5").backend,
        Backend::Anthropic
    );
    assert_eq!(
        Client::new("https://api.openai.com/v1", None, "claude-sonnet-4-5").backend,
        Backend::OpenAi
    );
    assert_eq!(
        Client::new(
            "https://chatgpt.com/backend-api/codex",
            None,
            "claude-sonnet-4-5"
        )
        .backend,
        Backend::Responses
    );

    // Switching base URL re-detects the backend for the current model.
    let mut client = Client::new("https://api.openai.com/v1", None, "claude-sonnet-4-5");
    assert_eq!(client.backend, Backend::OpenAi);
    client.set_base_url(cc);
    assert_eq!(client.backend, Backend::Anthropic);
    assert_eq!(client.token_target(), crate::media::TokenTarget::Anthropic);
    client.set_base_url("https://api.openai.com/v1");
    assert_eq!(client.backend, Backend::OpenAi);
    assert_eq!(client.token_target(), crate::media::TokenTarget::OpenAi);

    // Switching model re-detects the backend on the same endpoint.
    let mut client = Client::new(cc, None, "gpt-5");
    assert_eq!(client.backend, Backend::OpenAi);
    client.set_model("claude-sonnet-4-5");
    assert_eq!(client.backend, Backend::Anthropic);
    assert_eq!(client.token_target(), crate::media::TokenTarget::Anthropic);
    client.set_model("glm-5-flash");
    assert_eq!(client.backend, Backend::OpenAi);
    assert_eq!(client.token_target(), crate::media::TokenTarget::OpenAi);

    // A model switch on another host does not change its backend.
    let mut client = Client::new("https://api.anthropic.com/v1", None, "gpt-5");
    client.set_model("claude-sonnet-4-5");
    assert_eq!(client.backend, Backend::Anthropic);
}
