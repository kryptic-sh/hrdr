//! Error text bounds, status classification and `error_from_response`.

use super::*;

#[test]
fn truncate_error_text_bounds_at_a_char_boundary() {
    assert_eq!(truncate_error_text("short"), "short");
    // Exactly at the bound: unchanged.
    let exact = "x".repeat(500);
    assert_eq!(truncate_error_text(&exact), exact);
    // One over: cut to the bound with an omitted marker.
    let over = "x".repeat(501);
    let cut = truncate_error_text(&over);
    assert_eq!(cut, format!("{}… [1 bytes omitted]", "x".repeat(500)));
    assert_eq!(cut.len(), 500 + "… [1 bytes omitted]".len());
    // A multibyte char straddling the bound is not split mid-codepoint.
    let wide = format!("{}é {}", "x".repeat(499), "y".repeat(100));
    let cut = truncate_error_text(&wide);
    assert!(
        cut.contains("… [") && cut.contains("bytes omitted]"),
        "marker present, cut at a boundary: {cut}"
    );
    assert!(
        !cut.contains('é'),
        "the straddling char is cut whole: {cut}"
    );
    assert!(cut.is_char_boundary(cut.len()));
}

// ── Status classification ────────────────────────────────────────────

/// Every arm of [`classify_status`], plus representatives of the default.
///
/// The kind is what hrdr-agent's retry and compaction decisions read, so a
/// dropped arm is not a cosmetic problem: it is a turn that dies instead of
/// retrying, or one that never compacts. The call sites of this
/// function were all indirect before this test — the closest thing to
/// coverage was one end-to-end 413 on the OpenAI path.
#[test]
fn classify_status_maps_every_arm_and_its_default() {
    assert_eq!(classify_status(413), ChatErrorKind::Overflow);

    for status in [408u16, 429, 500, 502, 503, 504, 522, 524, 529] {
        assert_eq!(
            classify_status(status),
            ChatErrorKind::Transient,
            "{status} must be retryable"
        );
    }

    // The default arm. 501/505 pin that 5xx is *not* blanket-transient, and
    // 523 that the Cloudflare pair is two codes rather than a range — both
    // are the shape a careless widening would take.
    for status in [200u16, 400, 401, 403, 404, 422, 501, 505, 523] {
        assert_eq!(
            classify_status(status),
            ChatErrorKind::Other,
            "{status} must classify as Other"
        );
    }

    // Spelled out separately because it is the expensive direction to get
    // wrong: a 400 is a malformed request and a 401 is a bad credential, and
    // retrying either buys the same failure a few backoffs later while
    // looking, to the user, like the provider is slow.
    for status in [400u16, 401] {
        assert_ne!(classify_status(status), ChatErrorKind::Transient);
    }
}

/// Serve one canned non-2xx response — status line, extra header lines (each
/// already `\r\n`-terminated), body.
///
/// Separate from [`serve_once`] above, which always answers `200 OK`: this
/// is the only way to hand [`error_from_response`] a real
/// `reqwest::Response`, since nothing in this crate can construct one.
async fn serve_error_once(
    status_line: &'static str,
    extra_headers: &'static str,
    body: &'static str,
) -> String {
    use tokio::io::{
        AsyncReadExt,
        AsyncWriteExt,
    };
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let mut tmp = [0u8; 4096];
        let _ = stream.read(&mut tmp).await;
        let resp = format!(
            "HTTP/1.1 {status_line}\r\n\
                 Content-Type: application/json\r\n\
                 Content-Length: {len}\r\n\
                 {extra_headers}\
                 Connection: close\r\n\
                 \r\n\
                 {body}",
            len = body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    });
    format!("http://127.0.0.1:{port}/")
}

/// One case per [`ChatErrorKind`]: the typed error must carry the status
/// through, classify it with [`classify_status`], and pick `Retry-After` off
/// the response headers — the fields hrdr-agent reads — while leaving
/// the server's own body in `message` for the untyped fallback scanner.
#[tokio::test]
async fn error_from_response_round_trips_status_kind_and_retry_after() {
    for (status_line, extra_headers, body, status, kind, retry_after) in [
        (
            "413 Payload Too Large",
            "",
            r#"{"error":"prompt is too long"}"#,
            413u16,
            ChatErrorKind::Overflow,
            None,
        ),
        (
            "429 Too Many Requests",
            "Retry-After: 12\r\n",
            r#"{"error":"slow down"}"#,
            429,
            ChatErrorKind::Transient,
            Some(Duration::from_secs(12)),
        ),
        // Same status, quota-only body: bare "quota" wording is a rate
        // limit, so the 429 stays retryable — only explicit usage wording
        // (billing / credit / spend / insufficient_quota) flips it.
        (
            "429 Too Many Requests",
            "",
            r#"{"error":{"message":"You exceeded your current quota"}}"#,
            429,
            ChatErrorKind::Transient,
            None,
        ),
        (
            "400 Bad Request",
            "",
            r#"{"error":"invalid tool schema"}"#,
            400,
            ChatErrorKind::Other,
            None,
        ),
        (
            "400 Bad Request",
            "",
            r#"{"error":{"message":"Your credit balance is too low to access the API"}}"#,
            400,
            ChatErrorKind::UsageLimit,
            None,
        ),
        (
            "400 Bad Request",
            "",
            r#"{"error":{"message":"Invalid schema for function 'billing'"}}"#,
            400,
            ChatErrorKind::Other,
            None,
        ),
    ] {
        let url = serve_error_once(status_line, extra_headers, body).await;
        let resp = crate::client_builder()
            .build()
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap();
        let err = error_from_response(resp, &url).await;
        let chat_err = err.downcast_ref::<ChatError>().expect("typed ChatError");

        assert_eq!(chat_err.status, Some(status), "{status_line}");
        assert_eq!(chat_err.kind, kind, "{status_line}");
        assert_eq!(chat_err.retry_after, retry_after, "{status_line}");
        assert!(
            chat_err.message.contains(body),
            "the server's body must survive into the message: {}",
            chat_err.message
        );
        // A hint also has to reach the text suffix, which is the only form
        // of it an error that never went through the typed path can carry.
        if let Some(d) = retry_after {
            let suffix = format!("(retry-after: {}s)", d.as_secs());
            assert!(
                chat_err.message.contains(&suffix),
                "expected {suffix} in: {}",
                chat_err.message
            );
        }
    }
}
