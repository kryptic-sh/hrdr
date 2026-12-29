//! A canned single-response HTTP server for the streaming and error-path tests.

/// Minimal in-process HTTP server used to exercise the SSE decoding and error
/// paths in the `chat_stream` implementations (mirrors the mock server in
/// hrdr-agent's test module, trimmed to a single canned response).
///
/// Lives outside `mod tests` because [`crate::anthropic`] and [`crate::codex`]
/// drive their own streams through it too — the path is ignored, so the same
/// server answers `/v1/chat/completions`, `/v1/messages` and `/v1/responses`.
/// The response carries no `Content-Length` and closes the connection, so the
/// client reads to EOF: a body that stops short of its terminator is exactly a
/// truncated stream.
///
/// `status_line` is the raw HTTP status line (`"HTTP/1.1 200 OK"`, or a non-2xx
/// like `"HTTP/1.1 401 Unauthorized"`), so the same server can serve a healthy
/// SSE stream or the error body a provider sends for a rejected request. The
/// `Content-Type` stays `text/event-stream` either way — the native code paths
/// read the body as text regardless of status.
///
/// Public (`#[doc(hidden)]`) for the `tests/wire_log_native_backends.rs`
/// integration binary, which drives the native backends through a `127.0.0.1`
/// mock to assert the wire log's `sse` and `error_response` records.
#[doc(hidden)]
pub async fn serve_response(status_line: &'static str, body: impl Into<String>) -> String {
    serve_response_with_headers(status_line, "", body).await
}

/// [`serve_response`] with `extra_headers` inserted verbatim after the status
/// line — each one `Name: value\r\n`-terminated, or `""` for none. Needed to
/// serve a `Retry-After` alongside a 200 SSE body, which is how a rate limit
/// delivered mid-stream carries its delay.
pub(crate) async fn serve_response_with_headers(
    status_line: &'static str,
    extra_headers: &'static str,
    body: impl Into<String>,
) -> String {
    use tokio::io::{
        AsyncReadExt,
        AsyncWriteExt,
    };
    use tokio::net::TcpListener;

    let body = body.into();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        // Read (and discard) the request headers + body; we don't care
        // about the request shape for this test.
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let headers_end = loop {
            match stream.read(&mut tmp).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p + 4;
                    }
                }
            }
        };
        let hdrs = String::from_utf8_lossy(&buf[..headers_end]);
        let content_len: usize = hdrs
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
            })
            .unwrap_or(0);
        let body_so_far = buf.len().saturating_sub(headers_end);
        let remaining = content_len.saturating_sub(body_so_far);
        if remaining > 0 {
            let mut body_buf = vec![0u8; remaining];
            let _ = stream.read_exact(&mut body_buf).await;
        }
        let resp = format!(
            "{status_line}\r\n\
             {extra_headers}\
             Content-Type: text/event-stream\r\n\
             Connection: close\r\n\
             \r\n\
             {body}"
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    });
    format!("http://127.0.0.1:{port}/v1")
}

/// Serve one canned `200 OK` SSE body like [`serve_response`], for the
/// library's own unit tests.
#[cfg(test)]
pub(crate) async fn serve_once(body: impl Into<String>) -> String {
    serve_response("HTTP/1.1 200 OK", body).await
}

/// Accept connections, read each request, and never write a single byte of
/// response headers — the TTFB stall. Serves any number of connections (so a
/// retry can be issued too) until the test runtime drops the task.
#[cfg(test)]
pub(crate) async fn serve_hang() -> String {
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut tmp = [0u8; 4096];
                // Once request bytes arrive, hold the socket open and write nothing.
                if !matches!(stream.read(&mut tmp).await, Ok(n) if n > 0) {
                    return;
                }
                std::future::pending::<()>().await;
            });
        }
    });
    format!("http://127.0.0.1:{port}/v1")
}

/// Accept connections, send `200 OK` SSE headers plus `body`, flush, and then
/// hold the connection open without sending another byte — the mid-stream
/// idle stall.
#[cfg(test)]
pub(crate) async fn serve_sse_then_hang(body: impl Into<String>) -> String {
    use tokio::io::{
        AsyncReadExt,
        AsyncWriteExt,
    };
    use tokio::net::TcpListener;

    let body = body.into();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let headers_end = loop {
                    match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break p + 4;
                            }
                        }
                    }
                };
                let hdrs = String::from_utf8_lossy(&buf[..headers_end]);
                let content_len: usize = hdrs
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                let body_so_far = buf.len().saturating_sub(headers_end);
                let remaining = content_len.saturating_sub(body_so_far);
                if remaining > 0 {
                    let mut body_buf = vec![0u8; remaining];
                    let _ = stream.read_exact(&mut body_buf).await;
                }
                let head = "HTTP/1.1 200 OK\r\n\
                            Content-Type: text/event-stream\r\n\
                            Connection: close\r\n\
                            \r\n";
                if stream.write_all(head.as_bytes()).await.is_err()
                    || stream.write_all(body.as_bytes()).await.is_err()
                    || stream.flush().await.is_err()
                {
                    return;
                }
                std::future::pending::<()>().await;
            });
        }
    });
    format!("http://127.0.0.1:{port}/v1")
}
