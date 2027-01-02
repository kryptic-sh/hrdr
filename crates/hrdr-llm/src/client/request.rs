//! Building the request body: the wire model, the per-endpoint grafts and the
//! attachment gate.

use anyhow::Result;

use super::backend::is_openrouter;
use super::{
    Backend,
    ChatError,
    ChatErrorKind,
    Client,
    UNNAMED_MODEL,
    url_host,
};
use crate::types::{
    CacheMode,
    ChatMessage,
    ChatRequest,
    Role,
    ToolDef,
};

/// Last-resort `max_tokens` for the native Anthropic backend (the API requires
/// the field). Only used when the models.dev catalog can't name the model's real
/// cap — see [`Client::anthropic_max_tokens`]. It is *far* below every current
/// model's cap (128k on Opus 5 / Sonnet 5 / Opus 4.6-4.8, 64k on the 4.5 family,
/// 32k on Opus 4.1), so relying on it truncates real work.
pub(super) const ANTHROPIC_MAX_TOKENS: u32 = 8192;

/// Whether `model` is an OpenAI reasoning model that wants `max_completion_tokens`
/// instead of `max_tokens` (o-series, gpt-5, gpt-6). Handles a provider prefix like
/// `openai/o3-mini`. Non-OpenAI models are unaffected (they use `max_tokens`).
pub(super) fn uses_max_completion_tokens(model: &str) -> bool {
    let m = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.starts_with("o5")
        || m.starts_with("gpt-5")
        || m.starts_with("gpt-6")
}

/// Whether a request to `base_url` for `model` must pass each assistant turn's
/// `reasoning_content` back to the API.
///
/// DeepSeek's thinking mode returns its chain-of-thought as
/// `reasoning_content`, and for requests carrying `tools` — always, in hrdr's
/// agent loop — it requires every assistant turn's `reasoning_content` back on
/// every subsequent request. Omitting it is a 400: *"The reasoning_content in
/// the thinking mode must be passed back to the API."*
///
/// That requirement follows the MODEL wherever it is served, so testing the
/// host alone is not enough — gateways are how most people reach DeepSeek, and
/// each has a host of its own while proxying the same upstream that 400s:
/// OpenCode Zen (`deepseek-v4-flash-free`), OpenRouter
/// (`deepseek/deepseek-chat`), Together (`deepseek-ai/DeepSeek-R1`), LiteLLM.
/// So the wire model id is matched by name, case-insensitively (`DeepSeek-R1`
/// counts), and DeepSeek's own host stays in the test for the ids a name test
/// would miss — a served-model alias, the [`UNNAMED_MODEL`] sentinel.
///
/// Kept this narrow deliberately: replaying whatever reasoning a provider
/// streamed us on every endpoint would send `reasoning_content` to whichever
/// model the session is switched to next, and to OpenAI-compatible servers
/// that reject unknown message fields.
pub(super) fn replays_reasoning_content(base_url: &str, model: &str) -> bool {
    url_host(base_url) == "api.deepseek.com" || model.to_ascii_lowercase().contains("deepseek")
}

/// The `plugins` array an OpenRouter request carrying a PDF needs, or `None`
/// for the requests that are better off without one.
///
/// OpenRouter parses a PDF itself for models that cannot read one, and picks
/// the parser when the request names none: *"If you don't explicitly specify an
/// engine, OpenRouter will default first to the model's native file processing
/// capabilities, and if that's not available, we will use the `mistral-ocr`
/// engine"* — which is *"$2 per 1,000 pages"*, and billed to the OpenRouter
/// account even under BYOK. So the field is sent exactly when that fallback is
/// what would otherwise happen, naming the free engine instead
/// (*"cloudflare-ai: Converts PDFs to markdown using Cloudflare Workers AI
/// (Free)"*).
///
/// `accepts` is the model's models.dev input-modality list — the same list the
/// attachment gate reads. A model listed with `pdf` takes the file natively, so
/// no plugin is sent and OpenRouter's own native default applies: pinning an
/// engine there would replace the model's own reading of the pages with
/// markdown text. A model the catalog does not know (the gate lets those
/// through — see [`crate::media::check_attachments`]) is the case the free
/// engine is for.
///
/// <https://openrouter.ai/docs/features/multimodal/pdfs>
pub(super) fn openrouter_pdf_plugins(accepts: Option<&[String]>) -> Option<serde_json::Value> {
    let native = accepts.is_some_and(|a| a.iter().any(|m| m == "pdf"));
    (!native)
        .then(|| serde_json::json!([{ "id": "file-parser", "pdf": { "engine": "cloudflare-ai" } }]))
}

impl Client {
    pub(super) fn wire_effort(&self) -> Option<&str> {
        match self.effort.as_deref() {
            Some(effort) if effort.trim().eq_ignore_ascii_case("ultra") => {
                self.ultra_effort_override.as_deref()
            }
            effort => effort,
        }
    }

    /// Whether this endpoint is one that reads OpenAI's `prompt_cache_key`:
    /// OpenAI itself, an Azure OpenAI deployment, or the Responses backend
    /// (xAI's API, which takes the same top-level key, and a ChatGPT plan).
    ///
    /// An allowlist, deliberately. Anything else is either an
    /// OpenAI-*compatible* server that self-hosts its own prefix cache — which
    /// may perfectly well be a vLLM box behind private DNS rather than on
    /// `localhost` — or a gateway that has no reason to understand the field.
    fn consumes_prompt_cache_key(&self) -> bool {
        if self.backend == Backend::Responses || self.api_version.is_some() {
            return true;
        }
        let host = url_host(&self.base_url);
        host == "api.openai.com" || host.ends_with(".openai.com")
    }

    /// The model id to put on the wire, resolving [`UNNAMED_MODEL`] against the
    /// endpoint the first time it is needed.
    ///
    /// The sentinel means "whatever this server serves", and `/v1/models` is
    /// where a server says what that is — llama.cpp returns exactly one entry
    /// (its `id` the gguf path, which its own router then accepts), vLLM returns
    /// its `--served-model-name`. Asking is what makes hrdr work against a stock
    /// vLLM, which validates `model` and 404s anything it doesn't serve.
    ///
    /// Only a **single-model** listing is adopted. A server offering several has
    /// no "the" model, and picking the first would be the same guess that made
    /// the context-window probe adopt a stranger's window (see
    /// [`Client::context_from_models`]). Then, and whenever the endpoint can't be
    /// reached, the field is omitted entirely instead: vLLM's `model` is nullable
    /// and falls back to its served model, and llama.cpp ignores it — both
    /// strictly better than a placeholder no one knows.
    ///
    /// One request per endpoint, cached; a named model never asks at all.
    pub(super) async fn wire_model(&self) -> Option<String> {
        if self.model != UNNAMED_MODEL {
            return Some(self.model.clone());
        }
        if let Some(cached) = self
            .resolved_model
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return cached;
        }
        let ids = self.list_models().await.unwrap_or_default();
        let resolved = match ids.as_slice() {
            [only] => Some(only.clone()),
            _ => None,
        };
        *self
            .resolved_model
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(resolved.clone());
        resolved
    }

    pub(super) fn request(
        &self,
        model: Option<String>,
        messages: &[ChatMessage],
        tools: &[ToolDef],
        stream: bool,
    ) -> ChatRequest {
        // OpenAI reasoning models want `max_completion_tokens`, not `max_tokens`.
        // Route on the resolved wire model, not `self.model`: the configured id
        // (possibly the `UNNAMED_MODEL` sentinel) is not what `wire_model`
        // resolved and put on the wire.
        let (max_tokens, max_completion_tokens) = match self.params.max_tokens {
            Some(n) if model.as_deref().is_some_and(uses_max_completion_tokens) => (None, Some(n)),
            other => (other, None),
        };
        ChatRequest {
            // Already resolved by `wire_model`: the configured id, the one the
            // endpoint named for the sentinel, or nothing at all.
            model,
            messages: messages.to_vec(),
            tools: tools.to_vec(),
            temperature: self.temperature,
            reasoning_effort: self.wire_effort().and_then(crate::normalize_effort),
            max_tokens,
            max_completion_tokens,
            top_p: self.params.top_p,
            seed: self.params.seed,
            stop: self.params.stop.clone(),
            stream,
            // Ask for token usage on streamed turns (for the live loader stats),
            // unless a strict server rejects `stream_options`.
            stream_options: (stream && self.params.include_usage).then_some(
                crate::types::StreamOptions {
                    include_usage: true,
                },
            ),
        }
    }

    pub(super) fn post_bytes(&self, body: Vec<u8>) -> reqwest::RequestBuilder {
        self.auth(
            self.http
                .post(self.url("chat/completions"))
                // `.json()` set this implicitly; `.body(bytes)` sets no
                // Content-Type at all, and OpenAI-compatible endpoints 415 a
                // JSON body without it.
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body),
        )
    }

    /// The `max_tokens` to send on the native Anthropic backend when the user
    /// configured none. The Messages API makes the field mandatory, so this is
    /// the model's real output cap or nothing — a fixed default either truncates
    /// long answers (and, on the manual-thinking path, starves the answer of the
    /// room the budget scales out of) or 400s for exceeding the model's cap.
    ///
    /// Asked with `provider: None` on purpose: `Client` only knows a base URL
    /// and a model id, never hrdr's provider name — and even that name would be
    /// the wrong key, since models.dev's provider namespace is a different one
    /// (hrdr's `zen` is models.dev's `opencode`). `None` selects the catalog's
    /// cross-provider scan, which takes the *smallest* cap on offer; overstating
    /// `max_tokens` past a model's real cap is a 400, so low is the safe miss.
    /// Cache-only: this runs while building a request inside a live turn, where
    /// an out-of-band fetch would interleave with the stream about to open.
    pub(super) fn anthropic_max_tokens(&self) -> u32 {
        crate::catalog::max_output_cached(None, &self.model).unwrap_or(ANTHROPIC_MAX_TOKENS)
    }

    /// Whether the OpenAI request body needs a post-serialization graft:
    /// cache breakpoints (Ephemeral mode), the `prompt_cache_key` routing hint,
    /// the DeepSeek `reasoning_content` replay (see
    /// [`replays_reasoning_content`]), or attachments to render into
    /// content parts (which is also what carries OpenRouter's PDF-parser
    /// selection). With none of these the body is the request serialized
    /// as-is — which is what `chat_stream`'s fast path sends, skipping the
    /// `serde_json::Value` tree entirely. The single source of truth for both
    /// [`Self::body_json`] and that fast path.
    pub(super) fn grafts_needed(&self, messages: &[ChatMessage]) -> bool {
        self.cache == CacheMode::Ephemeral
            || (self.prompt_cache_key.is_some() && self.consumes_prompt_cache_key())
            || replays_reasoning_content(&self.base_url, &self.model)
            || messages.iter().any(|m| !m.attachments.is_empty())
    }

    /// Serialize a request and apply cache breakpoints per the active [`CacheMode`].
    pub(super) fn body_json(&self, body: &ChatRequest) -> serde_json::Value {
        let mut json = serde_json::to_value(body).unwrap_or_default();
        if !self.grafts_needed(&body.messages) {
            return json;
        }
        if self.cache == CacheMode::Ephemeral {
            crate::types::apply_cache_breakpoints(
                &mut json,
                self.cache_1h,
                self.system_cache_split,
            );
        }
        // `prompt_cache_key` is grafted onto the serialized body rather than
        // carried as a `ChatRequest` field, for the same reason the cache
        // breakpoints above are: it is an OpenAI-shape-only parameter, and
        // `ChatRequest` is the shared struct every backend serializes from.
        // Skipped entirely when unset, so an OpenAI-compatible server that has
        // never heard of the field sees no change. See
        // [`Client::set_prompt_cache_key`] for why it is set at all.
        //
        // Sent only to the endpoints that actually READ it — an allowlist, not
        // "everything that isn't localhost". A self-hosted llama.cpp, vLLM or
        // Ollama is just as likely to sit behind real DNS on another machine as
        // on `localhost`, and none of them consume this field: they cache by
        // prompt prefix inside the one server already (llama.cpp ignores unknown
        // keys, vLLM logs them as ignored). Keying on the host would have sent
        // it to exactly those servers whenever they weren't local.
        if let Some(key) = &self.prompt_cache_key
            && self.consumes_prompt_cache_key()
            && let Some(obj) = json.as_object_mut()
        {
            obj.insert("prompt_cache_key".to_string(), serde_json::json!(key));
        }
        // DeepSeek's `reasoning_content` replay, for the endpoints and models
        // that 400 without it — see [`replays_reasoning_content`].
        // `ChatMessage.reasoning_content` is `skip_serializing` for every other
        // backend, so the graft is the only route, and it happens here keyed by
        // index off the ORIGINAL messages (which still hold the field). It runs
        // only for a DeepSeek model or host, so an OpenAI-compatible server that
        // rejects unknown message fields sees the unchanged body.
        //
        // The field is required per assistant TURN, not per thought: once the
        // conversation is in thinking mode every assistant message must carry
        // `reasoning_content`, and a turn the model answered without thinking
        // carries the empty string. Grafting only where reasoning exists is what
        // made the 400 look intermittent — a run died exactly when some turn in
        // its history happened to produce none. Both DeepSeek's own host and the
        // gateways were measured accepting the empty string, on assistant turns
        // with and without tool calls. Non-assistant messages never grow the
        // field on any endpoint.
        if replays_reasoning_content(&self.base_url, &self.model)
            && let Some(messages) = json
                .get_mut("messages")
                .and_then(serde_json::Value::as_array_mut)
        {
            for (msg, original) in messages.iter_mut().zip(&body.messages) {
                if original.role == Role::Assistant
                    && let Some(obj) = msg.as_object_mut()
                {
                    let reasoning = original.reasoning_content.as_deref().unwrap_or_default();
                    obj.insert(
                        "reasoning_content".to_string(),
                        serde_json::json!(reasoning),
                    );
                }
            }
        }
        graft_attachments(&mut json, &body.messages);
        // OpenRouter's PDF parser selection, once a PDF is actually on the wire
        // — a top-level field, so unlike the attachment parts above it neither
        // reads nor disturbs what the cache breakpoints did to `messages`. See
        // [`openrouter_pdf_plugins`] for why it is conditional on the model.
        if is_openrouter(&self.base_url)
            && body
                .messages
                .iter()
                .flat_map(|m| &m.attachments)
                .any(|a| a.media_type() == crate::media::MediaType::Pdf)
        {
            // Cache-only, for the reason [`Self::check_attachments`] gives: this
            // runs inside a live turn, where an out-of-band catalog fetch would
            // interleave with the stream about to open.
            let accepts = crate::catalog::input_modalities_cached(None, &self.model);
            if let Some(plugins) = openrouter_pdf_plugins(accepts.as_deref())
                && let Some(obj) = json.as_object_mut()
            {
                obj.insert("plugins".to_string(), plugins);
            }
        }
        json
    }

    /// Refuse a request whose attachments the model cannot take, or that are
    /// over the configured per-attachment ceiling, before it goes out. See
    /// [`crate::media::check_attachments`] — including why the size cap is
    /// enforced here rather than at construction, and why a model the catalog
    /// has never heard of is allowed through.
    ///
    /// Reported as a [`ChatError`] with [`ChatErrorKind::Other`] rather than a
    /// bare error: that is the shape hrdr-agent already classifies, and `Other`
    /// is terminal — no amount of retrying makes a text-only model see a
    /// picture.
    pub(super) fn check_attachments(&self, messages: &[ChatMessage]) -> Result<()> {
        // Cache-only, deliberately: this runs while building a request inside a
        // live turn, where an out-of-band catalog fetch would interleave with
        // the stream about to open. `None` (no catalog, or no entry) is the
        // allow case.
        let accepts = self
            .input_modalities
            .clone()
            .or_else(|| crate::catalog::input_modalities_cached(None, &self.model));
        crate::media::check_attachments(
            &self.model,
            accepts.as_deref(),
            messages,
            self.max_attachment_bytes,
        )
        .map_err(|e| {
            anyhow::Error::new(ChatError {
                status: None,
                retry_after: None,
                kind: ChatErrorKind::Other,
                message: e.to_string(),
            })
        })
    }
}

/// Rewrite `content` into a content-parts array for every message carrying
/// attachments, and leave every other message untouched.
///
/// A post-serialization graft, for the same reason the DeepSeek
/// `reasoning_content` replay above is one: `ChatMessage.attachments` is
/// `skip_serializing`, so the derived body never mentions it, and each dialect
/// renders it itself. Keyed by index off the ORIGINAL messages — which still
/// hold the attachments — exactly as that graft is.
///
/// Runs **after** [`crate::types::apply_cache_breakpoints`], and handles the
/// array `content` that leaves behind by prepending to it rather than replacing
/// it: the breakpoint has already been placed on the text part, and rebuilding
/// the array would silently drop it. Attachments go first, matching the other
/// two dialects.
fn graft_attachments(json: &mut serde_json::Value, originals: &[ChatMessage]) {
    let Some(messages) = json
        .get_mut("messages")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    for (msg, original) in messages.iter_mut().zip(originals) {
        if original.attachments.is_empty() {
            continue;
        }
        let mut parts: Vec<serde_json::Value> = original
            .attachments
            .iter()
            .map(crate::media::Attachment::openai_part)
            .collect();
        match msg.get_mut("content") {
            // Already a parts array (a cache breakpoint landed here): keep it.
            Some(serde_json::Value::Array(existing)) => parts.append(existing),
            // The ordinary case: a plain string becomes a `text` part.
            Some(serde_json::Value::String(text)) => parts.push(serde_json::json!({
                "type": "text",
                "text": std::mem::take(text),
            })),
            // Absent or null — an attachment-only message. The parts array is
            // the whole content.
            _ => {}
        }
        msg["content"] = serde_json::Value::Array(parts);
    }
}
