//! Attachments: the content-part graft, the PDF plugin and the send gate.

use super::*;

/// A message with attachments has its string `content` rewritten into a
/// content-parts array, attachments first.
#[test]
fn attachments_become_content_parts_ahead_of_the_text() {
    use crate::media::tests::{
        pdf_attachment,
        png_attachment,
    };
    let mut m = ChatMessage::user("what is in these");
    m.attachments = vec![png_attachment("a.png"), pdf_attachment("b.pdf")];
    let body = openai_body(&[m]);
    let parts = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0]["type"], "image_url");
    assert_eq!(parts[0]["image_url"]["detail"], "auto");
    assert!(
        parts[0]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"),
        "{body}"
    );
    assert_eq!(parts[1]["type"], "file");
    assert_eq!(parts[1]["file"]["filename"], "b.pdf");
    assert_eq!(
        parts[2],
        json!({ "type": "text", "text": "what is in these" })
    );
    // The role is untouched, and the graft never invents an `attachments`
    // key on the wire.
    assert_eq!(body["messages"][0]["role"], "user");
    assert!(!body.to_string().contains("attachments"), "{body}");
}

/// An attachment-only message becomes a parts array with no `text` part —
/// `content` was absent from the serialized message entirely.
#[test]
fn an_attachment_only_message_becomes_a_bare_parts_array() {
    use crate::media::tests::png_attachment;
    let mut m = ChatMessage::user("");
    m.content = None;
    m.attachments = vec![png_attachment("a.png"), png_attachment("b.png")];
    let body = openai_body(&[m]);
    let parts = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 2, "{body}");
    assert!(parts.iter().all(|p| p["type"] == "image_url"));
}

/// The attachment graft runs after the cache breakpoints and must not
/// destroy one: a marked message's parts array is prepended to, not
/// replaced.
#[test]
fn a_cache_breakpoint_survives_the_attachment_graft() {
    use crate::media::tests::png_attachment;
    let mut m = ChatMessage::user("look at this");
    m.attachments = vec![png_attachment("a.png")];
    let mut client = Client::new("https://api.anthropic.com/v1/openai", None, "claude");
    client.set_cache(CacheMode::Ephemeral);
    let body = client.body_json(&client.request(Some(client.model.clone()), &[m], &[], true));
    let parts = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 2, "{body}");
    assert_eq!(parts[0]["type"], "image_url");
    assert_eq!(parts[1]["type"], "text");
    assert_eq!(
        parts[1]["cache_control"],
        json!({ "type": "ephemeral" }),
        "the rolling breakpoint is still on the text part: {body}"
    );
}

/// The regression that matters most: with no attachments anywhere, the
/// serialized body is exactly what it was before attachments existed —
/// plain string `content`, no `attachments` key, and no graft taken.
#[test]
fn a_history_without_attachments_serializes_unchanged() {
    let messages = vec![
        ChatMessage::system("you are hrdr"),
        ChatMessage::user("hi"),
        ChatMessage::assistant("hello"),
        ChatMessage::tool_result("t1", "output"),
    ];
    let client = Client::new("https://api.openai.com/v1", None, "gpt-5.6");
    assert!(
        !client.grafts_needed(&messages),
        "the fast path is still taken"
    );
    let body = openai_body(&messages);
    assert_eq!(
        body["messages"],
        json!([
            { "role": "system", "content": "you are hrdr" },
            { "role": "user", "content": "hi" },
            { "role": "assistant", "content": "hello" },
            { "role": "tool", "content": "output", "tool_call_id": "t1" },
        ])
    );
    // The field must never reach the wire, empty or not — asserted on the
    // serialized JSON, not on the struct.
    assert!(!body.to_string().contains("attachments"), "{body}");

    // And an attachment anywhere in the history *does* take the graft path,
    // so the assertion above is about the absence of attachments and not
    // about `grafts_needed` never firing.
    let mut with = messages.clone();
    with[1].attachments = vec![crate::media::tests::png_attachment("a.png")];
    assert!(client.grafts_needed(&with));
}

/// OpenRouter's `plugins` array rides on the body of a request that carries
/// a PDF — and on no other request, and to no other host.
///
/// The model id is one no catalog can carry, which is the unknown-model case
/// [`openrouter_pdf_plugins`] exists for: without the field OpenRouter falls
/// back to `mistral-ocr` at $2 per 1,000 pages.
#[test]
fn the_openrouter_pdf_plugin_rides_only_on_an_openrouter_request_with_a_pdf() {
    use crate::media::tests::{
        pdf_attachment,
        png_attachment,
    };
    let with_pdf = |name: &str| {
        let mut m = ChatMessage::user("read this");
        m.attachments = vec![pdf_attachment(name)];
        m
    };
    let body = |url: &str, messages: &[ChatMessage]| {
        let client = Client::new(url, None, "hrdr-test/no-such-model");
        client.body_json(&client.request(Some(client.model.clone()), messages, &[], true))
    };

    let sent = body("https://openrouter.ai/api/v1", &[with_pdf("spec.pdf")]);
    assert_eq!(
        sent["plugins"],
        json!([{ "id": "file-parser", "pdf": { "engine": "cloudflare-ai" } }]),
        "{sent}"
    );
    // Additive: the PDF itself still goes out as a content part.
    assert_eq!(sent["messages"][0]["content"][0]["type"], "file");

    // An image on the same host needs no parser.
    let mut image_only = ChatMessage::user("look");
    image_only.attachments = vec![png_attachment("a.png")];
    let images = body("https://openrouter.ai/api/v1", &[image_only]);
    assert!(images.get("plugins").is_none(), "{images}");

    // No attachments at all, and every other host: no `plugins` field. A
    // server that rejects unknown top-level keys must see the body it always
    // saw.
    let bare = body("https://openrouter.ai/api/v1", &[ChatMessage::user("hi")]);
    assert!(bare.get("plugins").is_none(), "{bare}");
    for url in [
        "https://api.openai.com/v1",
        "https://api.deepseek.com",
        "http://localhost:8080/v1",
        // A lookalike host is not OpenRouter.
        "https://openrouter.ai.evil.com/v1",
    ] {
        let other = body(url, &[with_pdf("spec.pdf")]);
        assert!(other.get("plugins").is_none(), "{url}: {other}");
    }
}

/// Which engine the plugin names, per what the catalog says the model can
/// read: a model listed with `pdf` keeps OpenRouter's native path (no field
/// at all), anything else gets the free parser.
#[test]
fn the_openrouter_pdf_engine_follows_the_models_dev_modalities() {
    let modalities =
        |list: &[&str]| -> Vec<String> { list.iter().map(|s| (*s).to_string()).collect() };
    let native = modalities(&["text", "image", "pdf"]);
    assert_eq!(openrouter_pdf_plugins(Some(&native)), None);

    for accepts in [
        Some(modalities(&["text"])),
        Some(modalities(&["text", "image"])),
    ] {
        assert_eq!(
            openrouter_pdf_plugins(accepts.as_deref()),
            Some(json!([{ "id": "file-parser", "pdf": { "engine": "cloudflare-ai" } }])),
            "a model that cannot read a PDF itself needs the parser named"
        );
    }
    // A model the catalog has never heard of is the same case: OpenRouter
    // would otherwise pick the billed engine.
    assert_eq!(
        openrouter_pdf_plugins(None),
        Some(json!([{ "id": "file-parser", "pdf": { "engine": "cloudflare-ai" } }]))
    );
}

/// The gate is wired into the send path for every backend, and reports a
/// **terminal** [`ChatError`] rather than a bare one.
///
/// Driven by a refusal that needs no catalog (an attachment on an assistant
/// message), because the modality rules themselves are covered in
/// [`crate::media`] — what is under test here is that `chat_stream` asks at
/// all, ahead of the backend split, and how it reports the answer.
#[tokio::test]
async fn the_gate_refuses_before_any_backend_builds_a_request() {
    use crate::media::tests::png_attachment;
    let mut m = ChatMessage::assistant("here you go");
    m.attachments = vec![png_attachment("a.png")];

    // One per backend, all pointed at a port nobody is listening on: a
    // request that got past the gate would fail with a connection error
    // instead, which is what the `downcast` below distinguishes.
    for url in [
        "http://127.0.0.1:1/v1",
        "https://api.anthropic.com/v1",
        "https://chatgpt.com/backend-api/codex",
    ] {
        let client = Client::new(url, None, "some-model");
        let Err(err) = client.chat_stream(std::slice::from_ref(&m), &[]).await else {
            panic!("{url}: the gate must refuse an attachment on an assistant turn");
        };
        let chat: &ChatError = err
            .downcast_ref()
            .unwrap_or_else(|| panic!("{url}: expected a typed ChatError, got {err:#}"));
        assert_eq!(
            chat.kind,
            ChatErrorKind::Other,
            "{url}: terminal — retrying cannot help"
        );
        assert!(
            chat.message.contains("user message"),
            "{url}: {}",
            chat.message
        );
        assert_eq!(chat.status, None, "{url}: nothing was sent");
    }
}

/// The configured per-attachment ceiling is the number the send path
/// actually enforces: the same client refuses an attachment it accepted a
/// moment earlier, and the message names the configured value.
#[tokio::test]
async fn the_configured_attachment_cap_is_what_the_send_path_enforces() {
    use crate::media::tests::png_attachment;
    let mut m = ChatMessage::user("what is this");
    m.attachments = vec![png_attachment("a.png")];
    let encoded = m.attachments[0].encoded_len();

    // A closed port: past the gate this fails with a connection error, which
    // is not a typed `ChatError` — that is how "allowed through" is told
    // apart from "refused".
    let mut client = Client::new("http://127.0.0.1:1/v1", None, "qwen3-vl-local");
    let Err(err) = client.chat_stream(std::slice::from_ref(&m), &[]).await else {
        panic!("a closed port cannot answer");
    };
    assert!(
        err.downcast_ref::<ChatError>().is_none(),
        "with no cap configured this attachment is fine: {err:#}"
    );

    client.set_max_attachment_bytes(Some(encoded - 1));
    assert_eq!(client.max_attachment_bytes(), Some(encoded - 1));
    let Err(err) = client.chat_stream(std::slice::from_ref(&m), &[]).await else {
        panic!("the configured cap must refuse it");
    };
    let chat: &ChatError = err
        .downcast_ref()
        .unwrap_or_else(|| panic!("expected a typed ChatError, got {err:#}"));
    assert_eq!(chat.status, None, "nothing was sent");
    assert!(
        chat.message.contains(&(encoded - 1).to_string()),
        "the refusal names the configured cap: {}",
        chat.message
    );
}

/// A model the catalog has never heard of — a local server, an unlisted id
/// — is **not** refused. The sandboxed XDG roots mean there is no cached
/// catalog here at all, which is exactly the unknown case.
#[tokio::test]
async fn an_unknown_model_may_still_carry_attachments() {
    use crate::media::tests::png_attachment;
    let mut m = ChatMessage::user("what is this");
    m.attachments = vec![png_attachment("a.png")];

    // Gets as far as a connection failure to a closed port — the point
    // being that the gate did not stop it first.
    let client = Client::new("http://127.0.0.1:1/v1", None, "qwen3-vl-local");
    let Err(err) = client.chat_stream(&[m], &[]).await else {
        panic!("a closed port cannot answer");
    };
    assert!(
        err.downcast_ref::<ChatError>().is_none(),
        "an unknown model must not be refused by the gate: {err:#}"
    );
}

#[test]
fn authenticated_astra_modalities_accept_images_but_reject_pdf() {
    use crate::media::tests::{
        pdf_attachment,
        png_attachment,
    };

    let mut client = Client::new("https://chatgpt.com/backend-api/codex", None, "gpt-6-astra");
    client.set_input_modalities(Some(vec!["text".to_string(), "image".to_string()]));
    let mut image = ChatMessage::user("inspect");
    image.attachments.push(png_attachment("image.png"));
    assert!(client.check_attachments(&[image]).is_ok());

    let mut pdf = ChatMessage::user("inspect");
    pdf.attachments.push(pdf_attachment("document.pdf"));
    let error = client.check_attachments(&[pdf]).unwrap_err().to_string();
    assert!(
        error.contains("does not accept application/pdf input"),
        "{error}"
    );
}
