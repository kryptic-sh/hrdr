//! The `/v1/models` listing and the context-window probe.

use anyhow::{
    Context,
    Result,
};
use serde::Deserialize;

use super::{
    ChatError,
    Client,
    classify_status,
};
use crate::capped_read::{
    MAX_DIAGNOSTIC_BYTES,
    MAX_STRUCTURED_JSON_BYTES,
};

impl Client {
    /// List available models from `GET {base_url}/models`.
    /// Returns model ids sorted alphabetically.
    pub async fn list_models(&self) -> Result<Vec<String>> {
        let req = self.auth(self.http.get(self.url("models")));
        let resp = req
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("models request failed")?;
        let status = resp.status();
        if !status.is_success() {
            let text = crate::capped_read::read_capped_text(resp, MAX_DIAGNOSTIC_BYTES).await;
            let text = crate::endpoint::scrub_text(&self.base_url, text);
            return Err(anyhow::Error::new(ChatError {
                status: Some(status.as_u16()),
                retry_after: None,
                kind: classify_status(status.as_u16()),
                message: format!("models endpoint returned {status}: {text}"),
            }));
        }
        let parsed: ModelsResponse =
            crate::capped_read::read_capped_json(resp, MAX_STRUCTURED_JSON_BYTES)
                .await
                .context("decoding models response")?;
        let mut ids: Vec<String> = parsed.data.into_iter().map(|m| m.id).collect();
        ids.sort();
        Ok(ids)
    }

    /// Best-effort probe of the server's context window in tokens (for the status
    /// bar's "X of Y" + the auto-compaction threshold). This is **not** part of
    /// the OpenAI spec, but many OpenAI-compatible servers advertise it:
    ///
    /// - on the `/v1/models` entry as a non-standard field — vLLM's
    ///   `max_model_len`, LM Studio's `max_context_length`, and similar;
    /// - or, for llama.cpp, via `GET /props`
    ///   (`default_generation_settings.n_ctx`).
    ///
    /// Returns `None` when nothing exposes it (e.g. OpenAI itself, or infr
    /// today), so the caller can fall back to a configured/default value.
    ///
    /// # Known gap: Ollama
    ///
    /// Ollama's OpenAI-compatible surface publishes no window anywhere this
    /// probe can see it. Its `/v1/models` entries are `{id, object, created,
    /// owned_by}` and nothing more (`openai.go`'s `Model` struct), and it serves
    /// no `/props`, so both branches come back empty and an Ollama user has to
    /// set `context_window` in config.
    ///
    /// Deliberately not worked around here. Reaching the number means leaving
    /// the OpenAI shape entirely — `POST /api/show`, reading
    /// `model_info["<arch>.context_length"]` — and even that answers the wrong
    /// question: it reports what the MODEL supports, while what a request
    /// actually gets is Ollama's own `num_ctx`, which defaults far below the
    /// model's maximum unless the user raises it. A probe that confidently
    /// returned the model's ceiling would overstate the real window, which is
    /// the direction that overflows rather than compacts (the same trap as
    /// llama.cpp's `n_ctx_train` — see [`context_field`]). An explicitly
    /// configured value is both more honest and more correct.
    pub async fn context_window(&self) -> Option<u32> {
        if let Some(n) = self.context_from_models().await {
            return Some(n);
        }
        self.context_from_props().await
    }

    /// Look for a context-length field on this client's model in `/v1/models`.
    ///
    /// The no-match fallback applies **only when the server lists exactly one
    /// model** — the local-server case it was written for (llama.cpp / vLLM
    /// serving a single model under a name the user's config may not spell the
    /// same way). On a multi-model list it is actively harmful: OpenRouter's
    /// `/v1/models` returns hundreds of entries whose first is an unrelated
    /// 1M-context model, so any id typo, alias, or variant suffix would silently
    /// adopt a 1M window — and because this probe outranks the models.dev
    /// catalog, the agent would then never compact and overflow instead. Return
    /// `None` there and let the catalog answer.
    pub(super) async fn context_from_models(&self) -> Option<u32> {
        let v = self.get_json(&self.url("models")).await?;
        let data = v.get("data")?.as_array()?;
        let entry = match data
            .iter()
            .find(|e| e.get("id").and_then(|i| i.as_str()) == Some(self.model.as_str()))
        {
            Some(e) => e,
            None if data.len() == 1 => data.first()?,
            None => return None,
        };
        context_field(entry)
    }

    /// llama.cpp exposes the loaded context via `GET /props` (served at the root,
    /// not under `/v1`), either top-level or under `default_generation_settings`.
    ///
    /// `GET /props` is available by default — the `--props` flag only unlocks the
    /// POST form — so this works against a stock `llama-server`.
    ///
    /// The number it reports is the **per-slot** context: a server started
    /// `--parallel 4 -c 32768` gives each concurrent request 8192, and 8192 is
    /// what lands here. That is the right figure for hrdr (one request occupies
    /// one slot), and it is why a user who raises `--parallel` sees the context
    /// gauge shrink by the same factor.
    async fn context_from_props(&self) -> Option<u32> {
        let root = self.base_url.strip_suffix("/v1").unwrap_or(&self.base_url);
        let v = self.get_json(&format!("{root}/props")).await?;
        context_field(&v).or_else(|| v.get("default_generation_settings").and_then(context_field))
    }

    /// GET `url` with the backend's auth and decode JSON; `None` on any error
    /// (unreachable endpoint, non-2xx, unparseable body, or one over the
    /// structured cap) — detection is best-effort and never fails the caller.
    /// The body is bounded by the same [`MAX_STRUCTURED_JSON_BYTES`] cap the
    /// models list uses, so a hostile endpoint cannot make the probe buffer an
    /// unbounded body.
    pub(super) async fn get_json(&self, url: &str) -> Option<serde_json::Value> {
        let resp = self.auth(self.http.get(url)).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        crate::capped_read::read_capped_json(resp, MAX_STRUCTURED_JSON_BYTES)
            .await
            .ok()
    }
}

// --- /v1/models response types (local to this module) ---

#[derive(Deserialize)]
pub(super) struct ModelsResponse {
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
}

/// Pull a context-window value from a JSON object, trying the field names the
/// various OpenAI-compatible servers use. Accepts a number or a numeric string;
/// ignores non-positive values.
///
/// Note what is *not* here, in both directions:
///
/// * Anthropic's `/v1/models` publishes both `max_input_tokens` (the window,
///   listed below) and `max_tokens` (the largest value the `max_tokens` request
///   param may take). Reading the latter as a window would understate it by an
///   order of magnitude, so only the former is a key.
/// * llama.cpp's `/v1/models` publishes `meta.n_ctx_train` — the context the
///   model was **trained** at, not the one the server was started with. It is
///   deliberately not read (nor is `meta` descended into): a server run with
///   `-c 8192` on a 131072-train model would otherwise advertise 131072, and the
///   agent would fill a window four times larger than the one that exists. The
///   loaded figure comes from `/props` instead — see
///   [`Client::context_from_props`]. Do not "fix" this omission.
///
/// The result is clamped at [`MAX_ADVERTISED_CONTEXT`]: a hostile or
/// misconfigured local server could otherwise advertise a window of up to
/// `u32::MAX` and inflate the compaction threshold.
pub(super) fn context_field(v: &serde_json::Value) -> Option<u32> {
    const KEYS: &[&str] = &[
        "max_model_len",      // vLLM
        "max_context_length", // LM Studio et al.
        "context_length",     // Ollama-style model_info; OpenRouter
        "max_input_tokens",   // Anthropic's own /v1/models
        "context_window",     // generic
        "n_ctx",              // llama.cpp
        "context_size",
        "max_context",
    ];
    let find = |obj: &serde_json::Value| {
        KEYS.iter()
            .find_map(|k| obj.get(k).and_then(json_u32).filter(|n| *n > 0))
    };
    // OpenRouter nests a second copy of the window under `top_provider`
    // (`top_provider.context_length`), which is the one that survives when the
    // top-level field is absent for a given entry.
    find(v)
        .or_else(|| v.get("top_provider").and_then(find))
        .map(|n| n.min(MAX_ADVERTISED_CONTEXT))
}

/// Sanity ceiling on a server-advertised context window. No real model
/// approaches this (the largest shipped windows are ~2M tokens), so a larger
/// claim is a misconfiguration or a hostile local server — clamping it keeps
/// the compaction threshold sane without rejecting the server.
pub(super) const MAX_ADVERTISED_CONTEXT: u32 = 4_000_000;

/// Read a `u32` from a JSON number or numeric string.
pub(super) fn json_u32(v: &serde_json::Value) -> Option<u32> {
    v.as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}
