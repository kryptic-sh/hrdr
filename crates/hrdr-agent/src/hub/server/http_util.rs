use std::fmt::Write as _;
use std::io;
use std::net::SocketAddr;
use std::time::{
    Duration,
    Instant,
};

use serde_json::{
    Value,
    json,
};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use super::config::{
    HUB_BUILD_VERSION_HEADER,
    HubBuildVersion,
};

// ---------------------------------------------------------------------------
// HTTP helpers
// ---------------------------------------------------------------------------

/// Maximum characters of a sanitized HTTP request path kept in access logs.
pub(super) const HUB_ACCESS_LOG_PATH_MAX_CHARS: usize = 256;

/// Maximum HTTP request header block size in bytes.
pub(super) const HUB_HTTP_HEADER_MAX_BYTES: usize = 16 * 1024;

/// Maximum HTTP request body size in bytes.
pub(super) const HUB_HTTP_BODY_MAX_BYTES: usize = 1024 * 1024;

/// Maximum time to wait for an HTTP client to finish sending request headers or body.
pub(super) const HUB_HTTP_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum accepted length of the `Last-Event-ID` request header in bytes.
pub(super) const HUB_LAST_EVENT_ID_MAX_BYTES: usize = 128;

pub(super) fn is_http_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

pub(super) fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

pub(super) fn query_has_param(query: &str, key: &str) -> bool {
    query.split('&').any(|pair| {
        let raw_key = pair.split_once('=').map_or(pair, |(k, _)| k);
        raw_key == key || percent_decode(raw_key).is_ok_and(|decoded| decoded == key)
    })
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(super) fn percent_decode(input: &str) -> Result<String, ()> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(());
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or(())?;
            let lo = hex_nibble(bytes[i + 2]).ok_or(())?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

pub(super) async fn send_static_response(
    stream: &mut TcpStream,
    access: &mut HttpAccessLog,
    build_version: &HubBuildVersion,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<()> {
    access.set_status(200);
    let mut head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{HUB_BUILD_VERSION_HEADER}: {build_version}\r\n",
        body.len()
    );
    for (name, value) in extra_headers {
        let _ = write!(&mut head, "{name}: {value}\r\n");
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

pub(super) async fn send_json_error(
    stream: &mut TcpStream,
    access: &mut HttpAccessLog,
    build_version: &HubBuildVersion,
    status: u16,
    reason: &str,
    message: &str,
) -> io::Result<()> {
    send_json_response(
        stream,
        access,
        build_version,
        status,
        reason,
        &json!({ "error": message }),
    )
    .await
}

pub(super) async fn send_json_response(
    stream: &mut TcpStream,
    access: &mut HttpAccessLog,
    build_version: &HubBuildVersion,
    status: u16,
    reason: &str,
    body: &Value,
) -> io::Result<()> {
    access.set_status(status);
    let bytes =
        serde_json::to_vec(body).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{HUB_BUILD_VERSION_HEADER}: {build_version}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await
}

pub(super) struct HttpAccessLog {
    peer: Option<SocketAddr>,
    pub(super) method: String,
    pub(super) path: String,
    pub(super) status: Option<u16>,
    started: Instant,
}

impl HttpAccessLog {
    pub(super) fn new(peer: Option<SocketAddr>) -> Self {
        Self {
            peer,
            method: "-".to_string(),
            path: "-".to_string(),
            status: None,
            started: Instant::now(),
        }
    }

    pub(super) fn set_request_line(&mut self, method: &str, path: &str) {
        self.method = sanitize_access_log_field(method, HUB_ACCESS_LOG_PATH_MAX_CHARS);
        self.path = sanitize_access_log_field(path, HUB_ACCESS_LOG_PATH_MAX_CHARS);
    }

    pub(super) fn set_status(&mut self, status: u16) {
        self.status = Some(status);
    }

    pub(super) fn warn_early_failure(&self) {
        match self.status {
            Some(status) => tracing::warn!(
                peer = ?self.peer,
                status,
                "hub http request failed before request line"
            ),
            None => tracing::warn!(
                peer = ?self.peer,
                "hub http request failed before request line with no response"
            ),
        }
    }
}

impl Drop for HttpAccessLog {
    fn drop(&mut self) {
        if let Some(status) = self.status {
            tracing::info!(
                peer = ?self.peer,
                method = %self.method,
                path = %self.path,
                status,
                duration_ms = self.started.elapsed().as_millis() as u64,
                "hub http request"
            );
        }
    }
}

fn sanitize_access_log_field(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .take(max_chars)
        .collect()
}
