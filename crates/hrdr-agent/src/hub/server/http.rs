use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::net::{
    TcpListener,
    TcpStream,
};
use tokio::sync::{
    mpsc,
    oneshot,
    watch,
};
use tokio::time::timeout;

use super::auth::is_http_authorized;
use super::config::{
    HUB_COMMAND_ACK_TIMEOUT,
    HUB_MAX_PENDING_ACKS,
    HubHttpAuth,
    generate_request_id,
};
use super::http_util::{
    HUB_HTTP_BODY_MAX_BYTES,
    HUB_HTTP_HEADER_MAX_BYTES,
    HUB_HTTP_READ_TIMEOUT,
    HUB_LAST_EVENT_ID_MAX_BYTES,
    HttpAccessLog,
    find_header_end,
    is_http_token_byte,
    percent_decode,
    query_has_param,
    send_json_error,
    send_json_response,
    send_static_response,
};
use super::lifecycle::wait_for_shutdown;
use super::pwa::{
    HUB_ICON_180_PNG,
    HUB_ICON_192_PNG,
    HUB_ICON_512_PNG,
    HUB_PWA_ASSET_CACHE_CONTROL,
    HUB_PWA_ASSETS,
    HUB_PWA_CSP,
    HUB_PWA_HTML,
    HUB_SW_JS,
    HUB_WEBMANIFEST_JSON,
};
use super::sse::serve_sse_stream;
use super::state::{
    HubCommandAckResponse,
    HubServerState,
    PendingAck,
};
use crate::hub::protocol::{
    HubCapabilities,
    HubCommand,
    SignedHubCommand,
};
use crate::messaging::identity::unix_now_secs;

// ---------------------------------------------------------------------------
// HTTP/1.1 + SSE API listener
// ---------------------------------------------------------------------------

pub(super) async fn http_accept_loop(
    listener: TcpListener,
    state: Arc<HubServerState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => break,
            accepted = listener.accept() => {
                let (stream, _peer) = match accepted {
                    Ok(conn) => conn,
                    Err(err) => {
                        tracing::warn!(listener = "http", error = %err, "hub listener accept failed");
                        continue;
                    }
                };
                let _ = stream.set_nodelay(true);
                let conn_state = Arc::clone(&state);
                let conn_shutdown = shutdown_rx.clone();
                let guard = state.begin_connection();
                tokio::spawn(async move {
                    let _guard = guard;
                    let _ = handle_http_connection(stream, conn_state, conn_shutdown).await;
                });
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PromptRequest {
    text: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AskReplyRequest {
    #[serde(default)]
    option: Option<usize>,
    #[serde(default)]
    chat_about_it: bool,
}

enum Route {
    Auth,
    PwaIndex,
    PwaManifest,
    PwaAsset {
        path: String,
    },
    PwaIcon180,
    PwaIcon192,
    PwaIcon512,
    ServiceWorker,
    Health,
    Sessions,
    SessionStream {
        hub_session_id: String,
    },
    SessionPrompt {
        hub_session_id: String,
    },
    SessionCancel {
        hub_session_id: String,
    },
    SessionAsk {
        hub_session_id: String,
        request_id: String,
    },
}

/// Maximum length in characters of a hub session id the PWA takes from its
/// path, matching `SESSION_ID_RE` in `crates/hrdr-agent/web/hub/src/lib/session-url.js`.
pub(super) const HUB_PWA_SESSION_ID_MAX_CHARS: usize = 128;

// Root paths the app serves itself. A session id spelled like one of these
// names no deep link; the PWA's `RESERVED_SEGMENTS` keeps the same list.
const PWA_RESERVED_SEGMENTS: [&str; 8] = [
    "api",
    "assets",
    "sw.js",
    "manifest.webmanifest",
    "index.html",
    "icon-180.png",
    "icon-192.png",
    "icon-512.png",
];

/// Whether a root path segment spells a hub session id, so `/<id>` is a PWA
/// deep link for the app shell: 1 to 128 ASCII letters, digits, `-`, `_`, `.`
/// or `:` after percent-decoding, not a dot segment and not a reserved app
/// path. No deeper path matches.
pub(super) fn is_pwa_session_path(segment: &str) -> bool {
    if segment.is_empty() || segment.contains('/') {
        return false;
    }
    let Ok(decoded) = percent_decode(segment) else {
        return false;
    };
    if decoded.is_empty() || decoded.len() > HUB_PWA_SESSION_ID_MAX_CHARS {
        return false;
    }
    if !decoded
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        return false;
    }
    if decoded == "." || decoded == ".." {
        return false;
    }
    !PWA_RESERVED_SEGMENTS.contains(&decoded.as_str())
}

fn match_route(path: &str) -> Result<Option<Route>, ()> {
    if path == "/" || path == "/index.html" {
        return Ok(Some(Route::PwaIndex));
    }
    if path == "/manifest.webmanifest" {
        return Ok(Some(Route::PwaManifest));
    }
    if let Some(rest) = path.strip_prefix("/assets/") {
        if !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Ok(Some(Route::PwaAsset {
                path: path.to_string(),
            }));
        }
        return Ok(None);
    }
    if path == "/icon-180.png" {
        return Ok(Some(Route::PwaIcon180));
    }
    if path == "/icon-192.png" {
        return Ok(Some(Route::PwaIcon192));
    }
    if path == "/icon-512.png" {
        return Ok(Some(Route::PwaIcon512));
    }
    if path == "/sw.js" {
        return Ok(Some(Route::ServiceWorker));
    }
    if path == "/api/auth" {
        return Ok(Some(Route::Auth));
    }
    if path == "/api/health" {
        return Ok(Some(Route::Health));
    }
    if path == "/api/sessions" {
        return Ok(Some(Route::Sessions));
    }
    let Some(rest) = path.strip_prefix("/api/sessions/") else {
        // A single root path segment spelling a hub session id is a PWA deep
        // link: the shell serves it and the page reads the id from its URL.
        return Ok(path
            .strip_prefix('/')
            .filter(|segment| is_pwa_session_path(segment))
            .map(|_| Route::PwaIndex));
    };
    let segments: Vec<&str> = rest.split('/').collect();
    match segments.as_slice() {
        [raw_id, "stream"] if !raw_id.is_empty() => Ok(Some(Route::SessionStream {
            hub_session_id: percent_decode(raw_id)?,
        })),
        [raw_id, "prompt"] if !raw_id.is_empty() => Ok(Some(Route::SessionPrompt {
            hub_session_id: percent_decode(raw_id)?,
        })),
        [raw_id, "cancel"] if !raw_id.is_empty() => Ok(Some(Route::SessionCancel {
            hub_session_id: percent_decode(raw_id)?,
        })),
        [raw_id, "ask", raw_req] if !raw_id.is_empty() && !raw_req.is_empty() => {
            Ok(Some(Route::SessionAsk {
                hub_session_id: percent_decode(raw_id)?,
                request_id: percent_decode(raw_req)?,
            }))
        }
        _ => Ok(None),
    }
}

async fn handle_http_connection(
    mut stream: TcpStream,
    state: Arc<HubServerState>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    let mut access = HttpAccessLog::new(stream.peer_addr().ok());
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];

    let header_end = tokio::select! {
        biased;
        _ = wait_for_shutdown(&mut shutdown_rx) => return Ok(()),
        read = timeout(HUB_HTTP_READ_TIMEOUT, async {
            loop {
                if let Some(pos) = find_header_end(&buf) {
                    if pos + 4 > HUB_HTTP_HEADER_MAX_BYTES {
                        return Ok(None);
                    }
                    return Ok(Some(pos));
                }
                if buf.len() > HUB_HTTP_HEADER_MAX_BYTES {
                    return Ok(None);
                }
                let n = stream.read(&mut chunk).await?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "eof before headers",
                    ));
                }
                buf.extend_from_slice(&chunk[..n]);
            }
        }) => match read {
            Ok(Ok(Some(pos))) => pos,
            Ok(Ok(None)) => {
                send_json_error(&mut stream, &mut access, &state.build_version, 431,
                    "Request Header Fields Too Large",
                    "request headers exceed size limit",
                )
                .await?;
                access.warn_early_failure();
                return Ok(());
            }
            Ok(Err(_)) | Err(_) => {
                access.warn_early_failure();
                return Ok(());
            }
        },
    };

    let Ok(header_text) = std::str::from_utf8(&buf[..header_end]) else {
        send_json_error(
            &mut stream,
            &mut access,
            &state.build_version,
            400,
            "Bad Request",
            "invalid utf-8 headers",
        )
        .await?;
        access.warn_early_failure();
        return Ok(());
    };

    let mut lines = header_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        send_json_error(
            &mut stream,
            &mut access,
            &state.build_version,
            400,
            "Bad Request",
            "missing request line",
        )
        .await?;
        access.warn_early_failure();
        return Ok(());
    };
    let mut req_parts = request_line.split_whitespace();
    let (Some(method), Some(raw_target), Some(_version)) =
        (req_parts.next(), req_parts.next(), req_parts.next())
    else {
        send_json_error(
            &mut stream,
            &mut access,
            &state.build_version,
            400,
            "Bad Request",
            "malformed request line",
        )
        .await?;
        access.warn_early_failure();
        return Ok(());
    };

    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_target, None),
    };
    access.set_request_line(method, path);

    let mut authorization: Option<&str> = None;
    let mut tailscale_user_login: Option<&str> = None;
    let mut last_event_id: Option<&str> = None;
    let mut content_length: Option<usize> = None;
    let mut has_transfer_encoding = false;
    for line in lines {
        if line.starts_with(' ') || line.starts_with('\t') {
            send_json_error(
                &mut stream,
                &mut access,
                &state.build_version,
                400,
                "Bad Request",
                "obs-fold header continuation is not supported",
            )
            .await?;
            return Ok(());
        }
        let Some((name, raw_value)) = line.split_once(':') else {
            send_json_error(
                &mut stream,
                &mut access,
                &state.build_version,
                400,
                "Bad Request",
                "malformed header line",
            )
            .await?;
            return Ok(());
        };
        if name.is_empty() || !name.bytes().all(is_http_token_byte) {
            send_json_error(
                &mut stream,
                &mut access,
                &state.build_version,
                400,
                "Bad Request",
                "invalid header name",
            )
            .await?;
            return Ok(());
        }
        let value = raw_value.trim();
        if name.eq_ignore_ascii_case("authorization") {
            if authorization.is_some() {
                send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    400,
                    "Bad Request",
                    "duplicate Authorization header",
                )
                .await?;
                return Ok(());
            }
            authorization = Some(value);
        } else if name.eq_ignore_ascii_case("tailscale-user-login") {
            if tailscale_user_login.is_some() {
                send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    400,
                    "Bad Request",
                    "duplicate Tailscale-User-Login header",
                )
                .await?;
                return Ok(());
            }
            tailscale_user_login = Some(value);
        } else if name.eq_ignore_ascii_case("last-event-id") {
            if last_event_id.is_some() {
                send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    400,
                    "Bad Request",
                    "duplicate Last-Event-ID header",
                )
                .await?;
                return Ok(());
            }
            if value.is_empty() || value.len() > HUB_LAST_EVENT_ID_MAX_BYTES {
                send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    400,
                    "Bad Request",
                    "invalid Last-Event-ID header length",
                )
                .await?;
                return Ok(());
            }
            last_event_id = Some(value);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            has_transfer_encoding = true;
        } else if name.eq_ignore_ascii_case("content-length") {
            let Ok(len) = value.parse::<usize>() else {
                send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    400,
                    "Bad Request",
                    "invalid Content-Length",
                )
                .await?;
                return Ok(());
            };
            if let Some(prev) = content_length
                && prev != len
            {
                send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    400,
                    "Bad Request",
                    "conflicting Content-Length headers",
                )
                .await?;
                return Ok(());
            }
            content_length = Some(len);
        }
    }

    if has_transfer_encoding {
        send_json_error(
            &mut stream,
            &mut access,
            &state.build_version,
            501,
            "Not Implemented",
            "Transfer-Encoding is not supported",
        )
        .await?;
        return Ok(());
    }

    if (path == "/api" || path.starts_with("/api/"))
        && query.is_some_and(|q| query_has_param(q, "token"))
    {
        let message = match &state.http_auth {
            HubHttpAuth::Bearer(_) => {
                "query-string token authentication is not supported; use the Authorization: Bearer <token> header"
            }
            HubHttpAuth::Tailscale { .. } | HubHttpAuth::TailscaleAnyUser => {
                "query-string token authentication is not supported; Tailscale auth uses the Tailscale-User-Login header"
            }
        };
        send_json_error(
            &mut stream,
            &mut access,
            &state.build_version,
            400,
            "Bad Request",
            message,
        )
        .await?;
        return Ok(());
    }

    let route = match match_route(path) {
        Ok(Some(r)) => r,
        Ok(None) => {
            send_json_error(
                &mut stream,
                &mut access,
                &state.build_version,
                404,
                "Not Found",
                "not found",
            )
            .await?;
            return Ok(());
        }
        Err(()) => {
            send_json_error(
                &mut stream,
                &mut access,
                &state.build_version,
                400,
                "Bad Request",
                "invalid percent-encoding",
            )
            .await?;
            return Ok(());
        }
    };

    // Static PWA shell, icons, service worker, webmanifest, public auth-mode
    // metadata, and `/api/health` are intentionally unauthenticated (no secrets
    // or session data); all `/api/*` data endpoints remain strictly
    // authenticated below.
    match route {
        Route::Auth => {
            if method != "GET" {
                send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    405,
                    "Method Not Allowed",
                    "method not allowed",
                )
                .await?;
                return Ok(());
            }
            let body = json!({ "mode": state.http_auth.mode_name() }).to_string();
            send_static_response(
                &mut stream,
                &mut access,
                &state.build_version,
                "application/json",
                &[
                    ("Cache-Control", "no-store"),
                    ("X-Content-Type-Options", "nosniff"),
                ],
                body.as_bytes(),
            )
            .await?;
            return Ok(());
        }
        Route::PwaIndex => {
            if method != "GET" {
                send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    405,
                    "Method Not Allowed",
                    "method not allowed",
                )
                .await?;
                return Ok(());
            }
            send_static_response(
                &mut stream,
                &mut access,
                &state.build_version,
                "text/html; charset=utf-8",
                &[
                    ("Content-Security-Policy", HUB_PWA_CSP),
                    ("X-Content-Type-Options", "nosniff"),
                    ("Cache-Control", "no-cache"),
                ],
                HUB_PWA_HTML.as_bytes(),
            )
            .await?;
            return Ok(());
        }
        Route::PwaAsset { path } => {
            if method != "GET" {
                send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    405,
                    "Method Not Allowed",
                    "method not allowed",
                )
                .await?;
                return Ok(());
            }
            let Some((_, content_type, body)) = HUB_PWA_ASSETS
                .iter()
                .find(|(asset_path, _, _)| *asset_path == path)
            else {
                send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    404,
                    "Not Found",
                    "not found",
                )
                .await?;
                return Ok(());
            };
            send_static_response(
                &mut stream,
                &mut access,
                &state.build_version,
                content_type,
                &[
                    ("X-Content-Type-Options", "nosniff"),
                    ("Cache-Control", HUB_PWA_ASSET_CACHE_CONTROL),
                ],
                body,
            )
            .await?;
            return Ok(());
        }
        Route::PwaManifest => {
            if method != "GET" {
                send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    405,
                    "Method Not Allowed",
                    "method not allowed",
                )
                .await?;
                return Ok(());
            }
            send_static_response(
                &mut stream,
                &mut access,
                &state.build_version,
                "application/manifest+json; charset=utf-8",
                &[
                    ("X-Content-Type-Options", "nosniff"),
                    ("Cache-Control", "no-cache"),
                ],
                HUB_WEBMANIFEST_JSON.as_bytes(),
            )
            .await?;
            return Ok(());
        }
        Route::PwaIcon180 | Route::PwaIcon192 | Route::PwaIcon512 => {
            if method != "GET" {
                send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    405,
                    "Method Not Allowed",
                    "method not allowed",
                )
                .await?;
                return Ok(());
            }
            let body = match route {
                Route::PwaIcon180 => HUB_ICON_180_PNG,
                Route::PwaIcon192 => HUB_ICON_192_PNG,
                Route::PwaIcon512 => HUB_ICON_512_PNG,
                _ => unreachable!("matched icon routes only"),
            };
            send_static_response(
                &mut stream,
                &mut access,
                &state.build_version,
                "image/png",
                &[
                    ("X-Content-Type-Options", "nosniff"),
                    ("Cache-Control", "no-cache"),
                ],
                body,
            )
            .await?;
            return Ok(());
        }
        Route::ServiceWorker => {
            if method != "GET" {
                send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    405,
                    "Method Not Allowed",
                    "method not allowed",
                )
                .await?;
                return Ok(());
            }
            send_static_response(
                &mut stream,
                &mut access,
                &state.build_version,
                "text/javascript; charset=utf-8",
                &[
                    ("Cache-Control", "no-cache"),
                    ("X-Content-Type-Options", "nosniff"),
                    ("Service-Worker-Allowed", "/"),
                ],
                HUB_SW_JS.as_bytes(),
            )
            .await?;
            return Ok(());
        }
        Route::Health => {
            if method != "GET" {
                send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    405,
                    "Method Not Allowed",
                    "method not allowed",
                )
                .await?;
                return Ok(());
            }
            send_json_response(
                &mut stream,
                &mut access,
                &state.build_version,
                200,
                "OK",
                &json!({ "ok": true }),
            )
            .await?;
            return Ok(());
        }
        _ => {}
    }

    if !is_http_authorized(&state.http_auth, authorization, tailscale_user_login) {
        send_json_error(
            &mut stream,
            &mut access,
            &state.build_version,
            401,
            "Unauthorized",
            "unauthorized",
        )
        .await?;
        return Ok(());
    }

    let expected_method = match route {
        Route::Auth
        | Route::PwaIndex
        | Route::PwaManifest
        | Route::PwaAsset { .. }
        | Route::PwaIcon180
        | Route::PwaIcon192
        | Route::PwaIcon512
        | Route::ServiceWorker
        | Route::Health
        | Route::Sessions
        | Route::SessionStream { .. } => "GET",
        Route::SessionPrompt { .. } | Route::SessionCancel { .. } | Route::SessionAsk { .. } => {
            "POST"
        }
    };
    if method != expected_method {
        send_json_error(
            &mut stream,
            &mut access,
            &state.build_version,
            405,
            "Method Not Allowed",
            "method not allowed",
        )
        .await?;
        return Ok(());
    }

    let body = if method == "POST" {
        let content_len = content_length.unwrap_or(0);
        if content_len > HUB_HTTP_BODY_MAX_BYTES {
            send_json_error(
                &mut stream,
                &mut access,
                &state.build_version,
                413,
                "Payload Too Large",
                "request body exceeds size limit",
            )
            .await?;
            return Ok(());
        }
        let body_start = header_end + 4;
        let mut body = buf[body_start..].to_vec();
        if body.len() > content_len {
            body.truncate(content_len);
        }
        let read_res = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => return Ok(()),
            res = timeout(HUB_HTTP_READ_TIMEOUT, async {
                while body.len() < content_len {
                    let remaining = content_len - body.len();
                    let to_read = remaining.min(chunk.len());
                    let n = stream.read(&mut chunk[..to_read]).await?;
                    if n == 0 {
                        return Ok(false);
                    }
                    body.extend_from_slice(&chunk[..n]);
                }
                Ok::<bool, io::Error>(true)
            }) => res,
        };
        match read_res {
            Ok(Ok(true)) => body,
            _ => {
                send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    400,
                    "Bad Request",
                    "incomplete request body",
                )
                .await?;
                return Ok(());
            }
        }
    } else {
        Vec::new()
    };

    match route {
        Route::Auth
        | Route::PwaIndex
        | Route::PwaManifest
        | Route::PwaAsset { .. }
        | Route::PwaIcon180
        | Route::PwaIcon192
        | Route::PwaIcon512
        | Route::ServiceWorker
        | Route::Health => unreachable!("handled above"),
        Route::Sessions => {
            let summaries = state.list_sessions();
            let value = serde_json::to_value(&summaries)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            send_json_response(
                &mut stream,
                &mut access,
                &state.build_version,
                200,
                "OK",
                &value,
            )
            .await
        }
        Route::SessionStream { hub_session_id } => {
            serve_sse_stream(
                &mut stream,
                &mut access,
                &state,
                &hub_session_id,
                last_event_id,
                shutdown_rx,
            )
            .await
        }
        Route::SessionPrompt { hub_session_id } => {
            let req: PromptRequest = match serde_json::from_slice(&body) {
                Ok(r) => r,
                Err(err) => {
                    return send_json_error(
                        &mut stream,
                        &mut access,
                        &state.build_version,
                        400,
                        "Bad Request",
                        &format!("invalid prompt body: {err}"),
                    )
                    .await;
                }
            };
            if req.text.trim().is_empty() {
                return send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    400,
                    "Bad Request",
                    "text must not be empty",
                )
                .await;
            }
            let cmd = HubCommand::Prompt { text: req.text };
            dispatch_http_command(
                &mut stream,
                &mut access,
                &state,
                &hub_session_id,
                cmd,
                shutdown_rx,
            )
            .await
        }
        Route::SessionCancel { hub_session_id } => {
            dispatch_http_command(
                &mut stream,
                &mut access,
                &state,
                &hub_session_id,
                HubCommand::Cancel,
                shutdown_rx,
            )
            .await
        }
        Route::SessionAsk {
            hub_session_id,
            request_id,
        } => {
            let req: AskReplyRequest = match serde_json::from_slice(&body) {
                Ok(r) => r,
                Err(err) => {
                    return send_json_error(
                        &mut stream,
                        &mut access,
                        &state.build_version,
                        400,
                        "Bad Request",
                        &format!("invalid ask reply body: {err}"),
                    )
                    .await;
                }
            };
            if req.option.is_some() && req.chat_about_it {
                return send_json_error(
                    &mut stream,
                    &mut access,
                    &state.build_version,
                    400,
                    "Bad Request",
                    "ask reply must specify either option or chat_about_it, not both",
                )
                .await;
            }
            let cmd = HubCommand::AskReply {
                request_id,
                option: req.option,
                chat_about_it: req.chat_about_it,
            };
            dispatch_http_command(
                &mut stream,
                &mut access,
                &state,
                &hub_session_id,
                cmd,
                shutdown_rx,
            )
            .await
        }
    }
}

fn command_capability_error(
    command: &HubCommand,
    capabilities: &HubCapabilities,
) -> Option<&'static str> {
    match command {
        HubCommand::Cancel if !capabilities.interrupt => {
            Some("session does not support interrupt/cancel")
        }
        HubCommand::AskReply { .. } if !capabilities.ask => Some("session does not support ask"),
        _ => None,
    }
}

pub(super) fn hub_command_kind(command: &HubCommand) -> &'static str {
    match command {
        HubCommand::Prompt { .. } => "prompt",
        HubCommand::Cancel => "cancel",
        HubCommand::AskReply { .. } => "ask_reply",
    }
}

pub(super) async fn dispatch_http_command(
    stream: &mut TcpStream,
    access: &mut HttpAccessLog,
    state: &HubServerState,
    hub_session_id: &str,
    command: HubCommand,
    mut shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    let request_id = generate_request_id();
    let command_kind = hub_command_kind(&command);
    let (ack_tx, ack_rx) = oneshot::channel();
    // Session lookup, pending-ack admission, insertion, and the non-blocking
    // command send are atomic under the sessions -> pending_acks lock order, so
    // a concurrent `mark_connection_offline` either rejects before insertion or
    // removes the pending entry and fails the ack immediately instead of
    // leaving the HTTP request to time out with 504.
    let dispatch: Result<
        oneshot::Receiver<HubCommandAckResponse>,
        (u16, &'static str, &'static str),
    > = {
        let sessions = state.sessions.lock().unwrap();
        match sessions.get(hub_session_id) {
            None => Err((404, "Not Found", "session not found")),
            Some(record) if record.parent_hub_session_id.is_some() => {
                Err((403, "Forbidden", "child sessions are view-only"))
            }
            Some(record) if !record.connected => Err((409, "Conflict", "session is offline")),
            Some(record) => match record.command_tx.as_ref() {
                None => Err((409, "Conflict", "session is offline")),
                Some(tx) => {
                    if let Some(message) =
                        command_capability_error(&command, &record.registration.capabilities)
                    {
                        Err((409, "Conflict", message))
                    } else {
                        // Nodes verify `SignedHubCommand::session_id` against
                        // their own local slug.
                        let signed = SignedHubCommand::new_signed(
                            &state.install_key,
                            request_id.clone(),
                            unix_now_secs(),
                            record.registration.session_id.clone(),
                            command,
                        );
                        let mut pending = state.pending_acks.lock().unwrap();
                        if pending.len() >= HUB_MAX_PENDING_ACKS {
                            state
                                .metrics
                                .pending_ack_rejections
                                .fetch_add(1, Ordering::Relaxed);
                            Err((503, "Service Unavailable", "too many pending commands"))
                        } else {
                            pending.insert(
                                request_id.clone(),
                                PendingAck {
                                    connection_id: record.connection_id,
                                    tx: ack_tx,
                                },
                            );
                            match tx.try_send(signed) {
                                Ok(()) => Ok(ack_rx),
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    pending.remove(&request_id);
                                    state
                                        .metrics
                                        .command_queue_rejections
                                        .fetch_add(1, Ordering::Relaxed);
                                    Err((503, "Service Unavailable", "session command queue full"))
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    pending.remove(&request_id);
                                    Err((409, "Conflict", "session is offline"))
                                }
                            }
                        }
                    }
                }
            },
        }
    };
    let ack_rx = match dispatch {
        Ok(rx) => rx,
        Err((status, reason, message)) => {
            tracing::info!(
                command = %command_kind,
                hub_session_id = %hub_session_id,
                request_id = %request_id,
                status,
                "hub command dispatch"
            );
            return send_json_error(
                stream,
                access,
                &state.build_version,
                status,
                reason,
                message,
            )
            .await;
        }
    };

    let ack_outcome = tokio::select! {
        biased;
        _ = wait_for_shutdown(&mut shutdown_rx) => {
            state.pending_acks.lock().unwrap().remove(&request_id);
            tracing::info!(
                command = %command_kind,
                hub_session_id = %hub_session_id,
                request_id = %request_id,
                status = 503,
                "hub command dispatch"
            );
            return send_json_error(
                stream,
                access,
                &state.build_version,
                503,
                "Service Unavailable",
                "hub is shutting down",
            )
            .await;
        }
        res = timeout(HUB_COMMAND_ACK_TIMEOUT, ack_rx) => res,
    };

    match ack_outcome {
        Ok(Ok(ack)) if ack.ok => {
            tracing::info!(
                command = %command_kind,
                hub_session_id = %hub_session_id,
                request_id = %request_id,
                status = 200,
                "hub command dispatch"
            );
            let body = serde_json::to_value(&ack)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            send_json_response(stream, access, &state.build_version, 200, "OK", &body).await
        }
        Ok(Ok(ack)) => {
            tracing::info!(
                command = %command_kind,
                hub_session_id = %hub_session_id,
                request_id = %request_id,
                status = 409,
                "hub command dispatch"
            );
            let message = ack
                .error
                .unwrap_or_else(|| "session rejected command".to_string());
            send_json_error(
                stream,
                access,
                &state.build_version,
                409,
                "Conflict",
                &message,
            )
            .await
        }
        Ok(Err(_)) => {
            state.pending_acks.lock().unwrap().remove(&request_id);
            tracing::info!(
                command = %command_kind,
                hub_session_id = %hub_session_id,
                request_id = %request_id,
                status = 409,
                "hub command dispatch"
            );
            send_json_error(
                stream,
                access,
                &state.build_version,
                409,
                "Conflict",
                "session disconnected before acknowledging command",
            )
            .await
        }
        Err(_) => {
            state.pending_acks.lock().unwrap().remove(&request_id);
            tracing::info!(
                command = %command_kind,
                hub_session_id = %hub_session_id,
                request_id = %request_id,
                status = 504,
                "hub command dispatch"
            );
            send_json_error(
                stream,
                access,
                &state.build_version,
                504,
                "Gateway Timeout",
                "timed out waiting for session command acknowledgement",
            )
            .await
        }
    }
}
