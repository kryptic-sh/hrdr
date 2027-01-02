//! The rows of a model list: the model, its parser, and the capped read of the
//! body they come in.

use anyhow::{
    Result,
    anyhow,
};
use futures_util::{
    Stream,
    StreamExt,
};
use serde::{
    Deserialize,
    Serialize,
};
use serde_json::Value;

/// Where an entitled catalog came from — surfaced to the selector so the UI can
/// distinguish live data from a cached or degraded list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogSource {
    /// Live from the endpoint (or a fresh, matching cache).
    Fresh,
    /// A previous cache served because the endpoint was unreachable.
    Stale,
    /// The built-in ChatGPT preset (endpoint unreachable/unentitled, no cache).
    BuiltInFallback,
}

/// One entitled model. Every field is non-secret (safe to cache).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatGptModel {
    /// Model id to switch to.
    pub slug: String,
    /// Friendly display name (falls back to the slug).
    pub label: String,
    /// Advertised context window, when the endpoint reports one.
    pub context_window: Option<u32>,
    /// Whether this model requires Codex's Responses Lite request framing.
    #[serde(default)]
    pub use_responses_lite: bool,
    /// Catalog tool exposure mode (`direct`, `code_mode`, or `code_mode_only`).
    /// hrdr transports its existing direct functions through AdditionalTools;
    /// this metadata does not imply Codex's code-mode interpreter is present.
    #[serde(default)]
    pub tool_mode: Option<String>,
    /// Catalog wire effort used for Astra's multi-agent `ultra` display level.
    #[serde(default)]
    pub multi_agent_reasoning_effort: Option<String>,
    /// Reasoning effort values advertised by this model, in catalog order.
    #[serde(default)]
    pub supported_reasoning_efforts: Vec<String>,
    /// Input modalities accepted by the authenticated ChatGPT model.
    #[serde(default = "default_input_modalities")]
    pub input_modalities: Vec<String>,
    /// Whether this row should appear in model pickers and listings. Hidden rows
    /// remain cached so an explicit selection can use their protocol metadata.
    #[serde(default = "default_picker_visible")]
    pub picker_visible: bool,
}

fn default_input_modalities() -> Vec<String> {
    vec!["text".to_string(), "image".to_string()]
}

fn default_picker_visible() -> bool {
    true
}

impl Default for ChatGptModel {
    fn default() -> Self {
        Self {
            slug: String::new(),
            label: String::new(),
            context_window: None,
            use_responses_lite: false,
            tool_mode: None,
            multi_agent_reasoning_effort: None,
            supported_reasoning_efforts: Vec::new(),
            input_modalities: default_input_modalities(),
            picker_visible: true,
        }
    }
}

/// The catalog plus provenance and an optional user-facing warning.
pub struct ChatGptCatalogResult {
    pub models: Vec<ChatGptModel>,
    pub source: CatalogSource,
    pub warning: Option<String>,
    /// The endpoint rejected the credential (HTTP 401/403), so a replaced
    /// credential may succeed; never served from a prior cache.
    pub credential_rejected: bool,
}

// ── Parser ──────────────────────────────────────────────────────────────────

/// Model features hrdr's OpenAI-compatible chat path cannot serve. A catalog row
/// that *requires* one of these is unusable, so it is hidden from the picker.
///
/// Deliberately a deny-list, not an allow-list: the upstream feature vocabulary
/// is not a contract we control, and an allow-list would hide any model that
/// named a feature we had not enumerated yet — including entitled models the
/// user is paying for. Matched case-insensitively.
const UNSUPPORTED_FEATURES: &[&str] = &[
    // The synthetic marker the catalog fixtures use for "hrdr cannot run this".
    "unsupported",
];

/// Whether a `required_features` entry names something hrdr cannot serve.
/// Unrecognised features are treated as supported — see [`UNSUPPORTED_FEATURES`].
fn is_unsupported_feature(feature: &str) -> bool {
    UNSUPPORTED_FEATURES
        .iter()
        .any(|f| f.eq_ignore_ascii_case(feature))
}

/// Parse a Codex `/models` success payload into usable models, in upstream
/// order. Tolerant: unknown fields are ignored and missing optional fields
/// defaulted. Hidden rows remain available for explicit selection and capability
/// lookup; picker/list callers filter `picker_visible`. Rows with an empty slug or
/// a feature hrdr cannot serve (`UNSUPPORTED_FEATURES`) are dropped.
///
/// Errors only on a structurally malformed payload (no models array at all), so
/// the caller can distinguish "parsed, possibly empty" from "not a catalog".
pub fn parse_catalog(v: &Value) -> Result<Vec<ChatGptModel>> {
    let arr = v
        .get("models")
        .or_else(|| v.get("data"))
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("catalog payload has no models array"))?;

    let mut out = Vec::with_capacity(arr.len());
    for m in arr {
        // Current catalogs use `visibility: "list"`. When it is explicit, only
        // that value is picker-visible; legacy payloads retain `list_visible`.
        let visibility = m.get("visibility").and_then(Value::as_str);
        let picker_visible = visibility.map_or_else(
            || {
                m.get("list_visible")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
            },
            |value| value.eq_ignore_ascii_case("list"),
        );
        let slug = m
            .get("slug")
            .or_else(|| m.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if slug.is_empty() {
            continue;
        }
        // A row declaring a feature we know we cannot serve is dropped. The
        // upstream feature vocabulary is not contractual, so this is a deny-list
        // of features hrdr is known to lack, never an allow-list: an unrecognised
        // feature keeps the row (hiding an entitled model the user paid for is
        // worse than a request that fails at send time and says why).
        if let Some(reqs) = m.get("required_features").and_then(Value::as_array)
            && reqs
                .iter()
                .filter_map(Value::as_str)
                .any(is_unsupported_feature)
        {
            continue;
        }
        let label = m
            .get("label")
            .or_else(|| m.get("display_name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(slug)
            .to_string();
        // Reject a window we cannot act on: `as u32` would wrap a >=2^32 value to
        // a small number (or to 0), and `Some(0)` propagates into `apply_choice`
        // as "window known", suppressing the endpoint probe and silently
        // disabling the context gauge and auto-compaction for the whole session.
        let context_window = m
            .get("context_window")
            .or_else(|| m.get("max_context_window"))
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|w| *w > 0);
        let supported_reasoning_efforts = m
            .get("supported_reasoning_levels")
            .or_else(|| m.get("supported_reasoning_efforts"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|value| {
                value
                    .as_str()
                    .or_else(|| value.get("effort").and_then(Value::as_str))
            })
            .filter(|effort| !effort.is_empty())
            .map(str::to_string)
            .collect();
        let input_modalities = m
            .get("input_modalities")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|modality| !modality.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(default_input_modalities);
        out.push(ChatGptModel {
            slug: slug.to_string(),
            label,
            context_window,
            use_responses_lite: m
                .get("use_responses_lite")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            tool_mode: m
                .get("tool_mode")
                .and_then(Value::as_str)
                .filter(|mode| !mode.is_empty())
                .map(str::to_string),
            multi_agent_reasoning_effort: m
                .get("multi_agent_reasoning_effort")
                .and_then(Value::as_str)
                .filter(|effort| !effort.is_empty())
                .map(str::to_string),
            supported_reasoning_efforts,
            input_modalities,
            picker_visible,
        });
    }
    Ok(out)
}

/// Read a byte stream into a `Vec`, aborting the moment the accumulated length
/// would exceed `cap`. Peak memory stays at or below `cap` (an over-cap chunk is
/// never appended), so a hostile endpoint streaming a huge body cannot exhaust
/// memory before the check fires. Generic over the chunk/error types so it is
/// unit-testable with `futures_util::stream::iter`.
///
/// Returns `Err(e)` on a transport error mid-stream, `Ok(Err(TooLarge))` when the
/// cap is crossed, and `Ok(Ok(body))` with the full body otherwise.
pub async fn read_body_capped<S, B, E>(mut stream: S, cap: usize) -> Result<Vec<u8>, ReadError<E>>
where
    S: Stream<Item = std::result::Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
{
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(ReadError::Transport)?;
        let chunk = chunk.as_ref();
        if buf.len() + chunk.len() > cap {
            return Err(ReadError::TooLarge);
        }
        buf.extend_from_slice(chunk);
    }
    Ok(buf)
}

/// Why a capped body read failed: a transport error, or the size cap being hit.
pub enum ReadError<E> {
    Transport(E),
    TooLarge,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(models: Value) -> Value {
        serde_json::json!({ "models": models })
    }

    #[test]
    fn parse_preserves_gpt_6_astra_transport_and_capabilities() {
        let v = payload(serde_json::json!([
            {
                "slug": "gpt-6-astra",
                "display_name": "GPT-6 Astra",
                "visibility": "list",
                "context_window": 272000,
                "input_modalities": ["text", "image"],
                "use_responses_lite": true,
                "tool_mode": "code_mode_only",
                "multi_agent_reasoning_effort": "xhigh",
                "supported_reasoning_levels": [
                    {"effort": "none", "description": ""},
                    {"effort": "minimal", "description": ""},
                    {"effort": "low", "description": ""},
                    {"effort": "medium", "description": ""},
                    {"effort": "high", "description": ""},
                    {"effort": "xhigh", "description": ""},
                    {"effort": "max", "description": ""},
                    {"effort": "ultra", "description": "display-only"}
                ]
            },
            {"slug": "hidden", "visibility": "hide", "list_visible": true},
            {"slug": "not-listed", "visibility": "none", "list_visible": true},
            {"slug": "legacy-visible", "list_visible": true},
            {"slug": "legacy-hidden", "list_visible": false}
        ]));

        let out = parse_catalog(&v).unwrap();
        assert_eq!(
            out.iter()
                .map(|model| model.slug.as_str())
                .collect::<Vec<_>>(),
            [
                "gpt-6-astra",
                "hidden",
                "not-listed",
                "legacy-visible",
                "legacy-hidden"
            ]
        );
        let astra = &out[0];
        assert_eq!(astra.context_window, Some(272_000));
        assert_eq!(astra.input_modalities, ["text", "image"]);
        assert!(astra.use_responses_lite);
        assert_eq!(astra.tool_mode.as_deref(), Some("code_mode_only"));
        assert_eq!(astra.multi_agent_reasoning_effort.as_deref(), Some("xhigh"));
        assert_eq!(
            astra.supported_reasoning_efforts,
            [
                "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"
            ]
        );
        assert!(astra.picker_visible);
        assert!(!out[1].picker_visible);
        assert!(!out[2].picker_visible);
        assert!(out[3].picker_visible);
        assert!(!out[4].picker_visible);
        assert!(!astra.input_modalities.iter().any(|value| value == "pdf"));
    }

    #[test]
    fn parse_keeps_list_visible_in_upstream_order_ignoring_unknown_fields() {
        let v = payload(serde_json::json!([
            { "slug": "gpt-5.5", "display_name": "GPT-5.5", "context_window": 400000, "surprise": 1 },
            { "slug": "gpt-5.5-codex", "context_window": 272000 },
        ]));
        let out = parse_catalog(&v).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].slug, "gpt-5.5");
        assert_eq!(out[0].label, "GPT-5.5");
        assert_eq!(out[0].context_window, Some(400_000));
        // Missing display_name falls back to the slug; order preserved.
        assert_eq!(out[1].slug, "gpt-5.5-codex");
        assert_eq!(out[1].label, "gpt-5.5-codex");
        assert_eq!(out[1].context_window, Some(272_000));
    }

    #[test]
    fn parse_keeps_hidden_rows_but_drops_empty_slug_and_unsupported_rows() {
        let v = payload(serde_json::json!([
            { "slug": "shown" },
            { "slug": "hidden", "list_visible": false },
            { "slug": "" },
            { "display_name": "no slug at all" },
            { "slug": "needs-feature", "required_features": ["unsupported"] },
        ]));
        let out = parse_catalog(&v).unwrap();
        assert_eq!(
            out.iter().map(|m| m.slug.as_str()).collect::<Vec<_>>(),
            ["shown", "hidden"]
        );
        assert!(out[0].picker_visible);
        assert!(!out[1].picker_visible);
    }

    #[test]
    fn parse_tolerates_missing_optional_fields() {
        let out = parse_catalog(&payload(serde_json::json!([{ "slug": "m" }]))).unwrap();
        assert_eq!(out[0].context_window, None);
        assert_eq!(out[0].label, "m");
    }

    #[test]
    fn parse_preserves_explicit_empty_input_modalities() {
        let out = parse_catalog(&payload(serde_json::json!([
            { "slug": "explicit-empty", "input_modalities": [] },
            { "slug": "absent" }
        ])))
        .unwrap();
        assert!(out[0].input_modalities.is_empty());
        assert_eq!(out[1].input_modalities, ["text", "image"]);
    }

    #[test]
    fn parse_keeps_rows_whose_required_features_are_unrecognised() {
        // The feature gate is a deny-list, not an allow-list: a feature we have
        // never heard of must not hide an entitled model from the picker.
        let v = payload(serde_json::json!([
            { "slug": "novel", "required_features": ["some_future_feature"] },
            { "slug": "mixed", "required_features": ["some_future_feature", "UNSUPPORTED"] },
        ]));
        let out = parse_catalog(&v).unwrap();
        assert_eq!(
            out.iter().map(|m| m.slug.as_str()).collect::<Vec<_>>(),
            ["novel"],
            "unknown feature keeps the row; a known-unsupported one (any case) drops it"
        );
    }

    #[test]
    fn parse_rejects_a_context_window_we_cannot_act_on() {
        // `Some(0)` would tell `apply_choice` the window is known, suppressing the
        // endpoint probe and silently disabling the context gauge and
        // auto-compaction for the session. A >=2^32 value must not wrap into one.
        let v = payload(serde_json::json!([
            { "slug": "zero", "context_window": 0 },
            { "slug": "huge", "context_window": 4_294_967_296u64 },
            { "slug": "wraps", "context_window": 4_294_967_297u64 },
            { "slug": "sane", "context_window": 400_000 },
        ]));
        let out = parse_catalog(&v).unwrap();
        let windows: Vec<(&str, Option<u32>)> = out
            .iter()
            .map(|m| (m.slug.as_str(), m.context_window))
            .collect();
        assert_eq!(
            windows,
            [
                ("zero", None),
                ("huge", None),
                ("wraps", None),
                ("sane", Some(400_000)),
            ],
            "an unusable window is None (probe it), never Some(0)"
        );
    }

    #[test]
    fn parse_errors_on_malformed_payload() {
        assert!(parse_catalog(&serde_json::json!({ "nope": 1 })).is_err());
        assert!(parse_catalog(&serde_json::json!("not even an object")).is_err());
    }

    #[test]
    fn parse_accepts_data_array_and_id_field_aliases() {
        let v = serde_json::json!({ "data": [{ "id": "aliased", "max_context_window": 8000 }] });
        let out = parse_catalog(&v).unwrap();
        assert_eq!(out[0].slug, "aliased");
        assert_eq!(out[0].context_window, Some(8000));
    }

    // ── Capped streaming body read ───────────────────────────────────────────

    /// A stream whose total exceeds `cap` aborts early with `TooLarge`, and the
    /// aborting chunk is never appended — so peak allocation stays at or below
    /// `cap` (well under the full body it refused to buffer).
    #[tokio::test]
    async fn read_body_capped_aborts_over_cap_without_buffering_whole_body() {
        let cap = 10;
        // Total 12 bytes across 4-byte chunks: 4, 8, then the third would hit 12.
        let chunks: Vec<std::result::Result<Vec<u8>, ()>> =
            vec![Ok(vec![b'a'; 4]), Ok(vec![b'b'; 4]), Ok(vec![b'c'; 4])];
        let stream = futures_util::stream::iter(chunks);
        match read_body_capped(stream, cap).await {
            Err(ReadError::TooLarge) => {}
            _ => panic!("expected TooLarge"),
        }
    }

    /// A single chunk larger than `cap` is rejected without being appended.
    #[tokio::test]
    async fn read_body_capped_rejects_first_oversized_chunk() {
        let cap = 8;
        let chunks: Vec<std::result::Result<Vec<u8>, ()>> = vec![Ok(vec![b'x'; 100])];
        let stream = futures_util::stream::iter(chunks);
        assert!(matches!(
            read_body_capped(stream, cap).await,
            Err(ReadError::TooLarge)
        ));
    }

    /// A stream at or under `cap` yields the full body intact, in order.
    #[tokio::test]
    async fn read_body_capped_under_cap_returns_full_body() {
        let cap = 10;
        let chunks: Vec<std::result::Result<Vec<u8>, ()>> =
            vec![Ok(b"hel".to_vec()), Ok(b"lo".to_vec())];
        let stream = futures_util::stream::iter(chunks);
        let body = read_body_capped(stream, cap).await.ok().unwrap();
        assert_eq!(body, b"hello");
    }

    /// A body exactly `cap` bytes is accepted (matches the original `<=` bound).
    #[tokio::test]
    async fn read_body_capped_accepts_exactly_cap() {
        let cap = 6;
        let chunks: Vec<std::result::Result<Vec<u8>, ()>> =
            vec![Ok(b"abc".to_vec()), Ok(b"def".to_vec())];
        let stream = futures_util::stream::iter(chunks);
        let body = read_body_capped(stream, cap).await.ok().unwrap();
        assert_eq!(body, b"abcdef");
    }

    /// A transport error mid-stream surfaces as `Transport`, not `TooLarge`.
    #[tokio::test]
    async fn read_body_capped_propagates_transport_error() {
        let cap = 100;
        let chunks: Vec<std::result::Result<Vec<u8>, &str>> = vec![Ok(b"ok".to_vec()), Err("boom")];
        let stream = futures_util::stream::iter(chunks);
        assert!(matches!(
            read_body_capped(stream, cap).await,
            Err(ReadError::Transport("boom"))
        ));
    }
}
