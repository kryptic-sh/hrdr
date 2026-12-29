//! Hidden `hrdr __acp-mcp-proxy` helper: a stdio MCP bridge forwarding
//! newline-delimited JSON-RPC frames to the in-process loopback HTTP MCP bridge
//! for ACP servers that do not advertise `mcpCapabilities.http`.
//!
//! The bridge URL and per-session bearer token arrive through
//! [`ACP_BRIDGE_URL_ENV`] and [`ACP_BRIDGE_TOKEN_ENV`] from the ACP session's
//! stdio `mcpServers` entry.

use std::net::{
    Ipv4Addr,
    SocketAddr,
};

use anyhow::{
    Context,
    Result,
    bail,
};
use hrdr_agent::acp::{
    ACP_BRIDGE_TOKEN_ENV,
    ACP_BRIDGE_URL_ENV,
};
use hrdr_tools::mcp::protocol::{
    LineRead,
    read_bounded_line,
};
use tokio::io::{
    AsyncReadExt,
    AsyncWriteExt,
    BufReader,
};
use tokio::net::TcpStream;

/// Cap on one JSON-RPC frame body, both stdin frames and bridge responses.
/// Matches the bridge's request-body cap (`MCP_BRIDGE_BODY_MAX_BYTES` in
/// `crates/hrdr-agent/src/acp/mcp_bridge.rs`) so an oversize frame is refused
/// here rather than as a bare HTTP 413.
const ACP_PROXY_BODY_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Cap on buffered response headers from the loopback bridge.
const ACP_PROXY_HEADER_MAX_BYTES: usize = 16 * 1024;

/// Path the loopback bridge serves.
const BRIDGE_PATH: &str = "/mcp";

/// Run the stdio MCP proxy until stdin reaches EOF.
///
/// # Errors
///
/// Returns an error when the bridge environment is missing or invalid, when a
/// frame is too large, or when the loopback bridge cannot be reached or
/// answers with an error status.
pub(crate) async fn run() -> Result<()> {
    let raw_url = match std::env::var(ACP_BRIDGE_URL_ENV) {
        Ok(value) if !value.trim().is_empty() => value,
        Ok(_) => bail!("{ACP_BRIDGE_URL_ENV} is blank"),
        Err(_) => bail!("{ACP_BRIDGE_URL_ENV} is not set"),
    };
    let token = match std::env::var(ACP_BRIDGE_TOKEN_ENV) {
        Ok(value) if !value.trim().is_empty() => value,
        Ok(_) => bail!("{ACP_BRIDGE_TOKEN_ENV} is blank"),
        Err(_) => bail!("{ACP_BRIDGE_TOKEN_ENV} is not set"),
    };
    if !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        bail!("{ACP_BRIDGE_TOKEN_ENV} must contain only printable ASCII characters");
    }
    let target = parse_bridge_url(&raw_url)?;
    serve(target, &token).await
}

/// Parse and strictly validate the loopback bridge URL:
/// `http://127.0.0.1:<port>/mcp`.
///
/// Anything else is refused so a misconfigured or hostile environment cannot
/// point this proxy at a non-loopback host, another path, or a URL carrying
/// userinfo, a query or a fragment.
fn parse_bridge_url(raw: &str) -> Result<SocketAddr> {
    let Some(rest) = raw.strip_prefix("http://") else {
        bail!("{ACP_BRIDGE_URL_ENV} must be http://127.0.0.1:<port>/mcp (got {raw:?})");
    };
    if rest.contains(['?', '#', '@']) {
        bail!(
            "{ACP_BRIDGE_URL_ENV} must be http://127.0.0.1:<port>/mcp with no query, fragment or userinfo (got {raw:?})"
        );
    }
    let Some((authority, path)) = rest.split_once('/') else {
        bail!(
            "{ACP_BRIDGE_URL_ENV} must be http://127.0.0.1:<port>/mcp with the exact path /mcp (got {raw:?})"
        );
    };
    if path != "mcp" {
        bail!(
            "{ACP_BRIDGE_URL_ENV} must be http://127.0.0.1:<port>/mcp with the exact path /mcp (got {raw:?})"
        );
    }
    let Some((host, port_text)) = authority.split_once(':') else {
        bail!(
            "{ACP_BRIDGE_URL_ENV} must be http://127.0.0.1:<port>/mcp with an explicit port (got {raw:?})"
        );
    };
    if host != "127.0.0.1"
        || port_text.is_empty()
        || !port_text.bytes().all(|byte| byte.is_ascii_digit())
    {
        bail!(
            "{ACP_BRIDGE_URL_ENV} must be http://127.0.0.1:<port>/mcp naming the loopback host 127.0.0.1 and an explicit port (got {raw:?})"
        );
    }
    let port: u16 = port_text
        .parse()
        .ok()
        .filter(|port| *port != 0)
        .with_context(|| {
            format!(
                "{ACP_BRIDGE_URL_ENV} must be http://127.0.0.1:<port>/mcp with a non-zero port (got {raw:?})"
            )
        })?;
    Ok(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

async fn serve(target: SocketAddr, token: &str) -> Result<()> {
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();
    loop {
        match read_bounded_line(&mut reader, ACP_PROXY_BODY_MAX_BYTES + 2)
            .await
            .context("read stdin")?
        {
            LineRead::Eof => return Ok(()),
            LineRead::TooLong => {
                bail!("stdin JSON-RPC frame exceeds {ACP_PROXY_BODY_MAX_BYTES} bytes");
            }
            LineRead::Line(line) => {
                let body = line.trim();
                if body.is_empty() {
                    continue;
                }
                if body.len() > ACP_PROXY_BODY_MAX_BYTES {
                    bail!("stdin JSON-RPC frame exceeds {ACP_PROXY_BODY_MAX_BYTES} bytes");
                }
                if let Some(response) = forward_request(target, token, body).await? {
                    stdout
                        .write_all(response.as_bytes())
                        .await
                        .context("write stdout")?;
                    stdout.write_all(b"\n").await.context("write stdout")?;
                    stdout.flush().await.context("flush stdout")?;
                }
            }
        }
    }
}

/// POST one JSON-RPC frame to the loopback bridge and return the response line
/// to emit on stdout, if any (`202 Accepted` notifications emit nothing).
async fn forward_request(target: SocketAddr, token: &str, body: &str) -> Result<Option<String>> {
    let mut stream = TcpStream::connect(target)
        .await
        .with_context(|| format!("connect to hrdr ACP MCP bridge at {target}"))?;
    let request = format!(
        "POST {BRIDGE_PATH} HTTP/1.1\r\n\
         Host: {target}\r\n\
         Authorization: Bearer {token}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .await
        .context("send request to hrdr ACP MCP bridge")?;
    stream
        .flush()
        .await
        .context("flush request to hrdr ACP MCP bridge")?;
    let (status, response_body) = read_http_response(&mut stream).await?;
    match status {
        200 => {
            let text = response_body.trim_end_matches(['\r', '\n']);
            if text.is_empty() {
                Ok(None)
            } else {
                Ok(Some(text.to_string()))
            }
        }
        202 => Ok(None),
        status => bail!(
            "hrdr ACP MCP bridge answered HTTP {status}{}",
            if response_body.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", response_body.trim())
            }
        ),
    }
}

async fn read_http_response(stream: &mut TcpStream) -> Result<(u16, String)> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            if pos + 4 > ACP_PROXY_HEADER_MAX_BYTES {
                bail!(
                    "hrdr ACP MCP bridge response headers exceed {ACP_PROXY_HEADER_MAX_BYTES} bytes"
                );
            }
            break pos;
        }
        if buf.len() > ACP_PROXY_HEADER_MAX_BYTES {
            bail!("hrdr ACP MCP bridge response headers exceed {ACP_PROXY_HEADER_MAX_BYTES} bytes");
        }
        let read = stream
            .read(&mut chunk)
            .await
            .context("read response from hrdr ACP MCP bridge")?;
        if read == 0 {
            bail!("hrdr ACP MCP bridge closed the connection before sending headers");
        }
        buf.extend_from_slice(&chunk[..read]);
    };
    let header_text = std::str::from_utf8(&buf[..header_end])
        .context("hrdr ACP MCP bridge sent non-UTF-8 response headers")?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .with_context(|| {
            format!("unexpected HTTP status line from hrdr ACP MCP bridge: {status_line:?}")
        })?;
    let mut content_length: Option<usize> = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            bail!("hrdr ACP MCP bridge answered with Transfer-Encoding, which is not supported");
        }
        if name.eq_ignore_ascii_case("content-length") {
            let len = value
                .parse::<usize>()
                .context("invalid Content-Length from hrdr ACP MCP bridge")?;
            if let Some(prev) = content_length
                && prev != len
            {
                bail!(
                    "hrdr ACP MCP bridge sent conflicting Content-Length headers ({prev} and {len})"
                );
            }
            if len > ACP_PROXY_BODY_MAX_BYTES {
                bail!(
                    "hrdr ACP MCP bridge response Content-Length {len} exceeds {ACP_PROXY_BODY_MAX_BYTES} bytes"
                );
            }
            content_length = Some(len);
        }
    }
    let mut body = buf[header_end + 4..].to_vec();
    if let Some(len) = content_length {
        if body.len() > len {
            bail!("hrdr ACP MCP bridge sent more body bytes than its Content-Length ({len} bytes)");
        }
        while body.len() < len {
            let to_read = (len - body.len()).min(chunk.len());
            let read = stream
                .read(&mut chunk[..to_read])
                .await
                .context("read response body from hrdr ACP MCP bridge")?;
            if read == 0 {
                bail!("hrdr ACP MCP bridge closed the connection mid-body");
            }
            body.extend_from_slice(&chunk[..read]);
        }
    } else {
        let mut limited = (&mut *stream).take((ACP_PROXY_BODY_MAX_BYTES + 1) as u64);
        limited
            .read_to_end(&mut body)
            .await
            .context("read response body from hrdr ACP MCP bridge")?;
        if body.len() > ACP_PROXY_BODY_MAX_BYTES {
            bail!("hrdr ACP MCP bridge response body exceeds {ACP_PROXY_BODY_MAX_BYTES} bytes");
        }
    }
    let body =
        String::from_utf8(body).context("hrdr ACP MCP bridge sent a non-UTF-8 response body")?;
    Ok((status, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_url_accepts_only_loopback_http_mcp() {
        let valid = parse_bridge_url("http://127.0.0.1:12345/mcp").expect("valid bridge url");
        assert_eq!(valid, SocketAddr::from(([127, 0, 0, 1], 12345)));

        for bad in [
            "",
            "http://example.com/mcp",
            "http://localhost:12345/mcp",
            "http://[::1]:12345/mcp",
            "https://127.0.0.1:12345/mcp",
            "http://127.0.0.1/mcp",
            "http://127.0.0.1:0/mcp",
            "http://127.0.0.1:12345/other",
            "http://127.0.0.1:12345/mcp/",
            "http://127.0.0.1:12345/mcp?x=1",
            "http://127.0.0.1:12345/mcp#frag",
            "http://user@127.0.0.1:12345/mcp",
            "http://127.0.0.1:not-a-port/mcp",
            "ws://127.0.0.1:12345/mcp",
        ] {
            assert!(
                parse_bridge_url(bad).is_err(),
                "{bad:?} must be refused by the bridge URL check"
            );
        }
    }
}
