//! OAuth mechanics for a provider login that doesn't use a pasted API key.
//!
//! The OpenRouter browser PKCE flow, which mints a normal API key: the caller
//! saves it via the ordinary [`auth`](crate::auth) store, and nothing
//! OAuth-specific is persisted. PKCE and the localhost callback server here
//! also serve the ChatGPT sign-in ([`crate::chatgpt_sign_in`]).
//!
//! The wire details match opencode's `packages/llm/src/providers/openrouter.ts`.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{
    Context,
    Result,
    anyhow,
    bail,
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngExt;
use sha2::{
    Digest,
    Sha256,
};
use tokio::io::{
    AsyncReadExt,
    AsyncWriteExt,
};
use tokio::net::{
    TcpListener,
    TcpStream,
};

use hrdr_llm::capped_read::{
    MAX_DIAGNOSTIC_BYTES,
    read_capped_text,
};

/// The unreserved character set for a PKCE verifier (RFC 7636 §4.1).
const PKCE_CHARSET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
/// Verifier length. Sits comfortably inside the spec's 43–128 range.
const PKCE_VERIFIER_LEN: usize = 64;
/// The OpenRouter callback server gives up after this long (matches codex.ts).
pub const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Total-request timeout for the OpenRouter key exchange, so a black-holed
/// network cannot hang the login forever.
const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Build the shared `reqwest::Client` used for token HTTP requests, with
/// [`OAUTH_HTTP_TIMEOUT`] applied. `Client::builder().build()` can fail (e.g.
/// TLS backend init), so this returns a recoverable error rather than
/// `.unwrap()`-ing a panic where `Client::new()` used to be infallible.
fn oauth_http_client() -> Result<reqwest::Client> {
    hrdr_llm::client_builder()
        .timeout(OAUTH_HTTP_TIMEOUT)
        .build()
        .context("building the OAuth HTTP client")
}

// ── PKCE ────────────────────────────────────────────────────────────────────

/// Generate a PKCE `(verifier, challenge)` pair.
///
/// The verifier is `PKCE_VERIFIER_LEN` characters drawn from the unreserved
/// set `[A-Za-z0-9-._~]`. The challenge is `base64url-nopad(SHA-256(verifier))`
/// (the S256 method).
pub fn generate_pkce() -> (String, String) {
    let mut rng = rand::rng();
    let verifier: String = (0..PKCE_VERIFIER_LEN)
        .map(|_| {
            let idx = rng.random_range(0..PKCE_CHARSET.len());
            PKCE_CHARSET[idx] as char
        })
        .collect();
    let challenge = pkce_challenge(&verifier);
    (verifier, challenge)
}

/// The S256 challenge for `verifier`: `base64url-nopad(SHA-256(verifier))`.
fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// A URL-safe random state token (32 bytes, base64url-nopad) for CSRF defence.
pub fn generate_state() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

// ── Localhost callback server ───────────────────────────────────────────────

/// Bind `127.0.0.1:<port>` as the OAuth callback listener, returning the
/// synchronous std listener. `port == 0` asks the OS for an ephemeral port —
/// read the actual port back via [`local_addr`](std::net::TcpListener::local_addr).
///
/// The caller MUST bind BEFORE opening the browser: a port that is already
/// taken — e.g. pre-squatted by another local process — fails the login right
/// here, instead of letting the browser's redirect land on the squatter's
/// listener and then failing our own bind (a login DoS).
pub fn bind_callback_listener(port: u16) -> std::io::Result<std::net::TcpListener> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", port))?;
    // `TcpListener::from_std` (in `await_oauth_code_on`) panics on a blocking
    // socket; non-blocking mode is exactly what the tokio listener needs.
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// On a listener already bound (see [`bind_callback_listener`]): wait up to
/// `timeout` for the browser's OAuth
/// redirect and return the `code` once `state` matches `expected_state`.
pub async fn await_oauth_code_on(
    listener: std::net::TcpListener,
    expected_state: &str,
    timeout: Duration,
) -> Result<String> {
    let listener =
        TcpListener::from_std(listener).context("converting the OAuth callback listener")?;
    match tokio::time::timeout(timeout, accept_callback(&listener, expected_state)).await {
        Ok(res) => res,
        Err(_) => bail!(
            "timed out waiting for the OAuth callback ({}s)",
            timeout.as_secs()
        ),
    }
}

/// Accept connections until one is an OAuth callback carrying the state this
/// login minted. Callback-shaped requests with another state are local probes,
/// not authoritative provider responses, so reject them without letting them
/// terminate the real login.
async fn accept_callback(listener: &TcpListener, expected_state: &str) -> Result<String> {
    loop {
        let (mut stream, _) = listener
            .accept()
            .await
            .context("accepting an OAuth callback connection")?;
        let line = tokio::time::timeout(Duration::from_secs(2), read_request_line(&mut stream))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        let query = request_target(&line)
            .and_then(|t| t.split_once('?').map(|(_, q)| q))
            .unwrap_or("");
        let params = parse_query(query);
        // Not the callback (e.g. a browser favicon probe) — keep waiting.
        if !(params.contains_key("code") || params.contains_key("error")) {
            let _ = write_response(&mut stream, "Waiting for authorization…").await;
            continue;
        }
        // A process which did not start this login does not know its state. It
        // must not be able to end the listener before the browser gets here.
        if params.get("state").map(String::as_str).unwrap_or("") != expected_state {
            let err = parse_callback(&line, expected_state)
                .unwrap_err()
                .to_string();
            let _ = write_response(&mut stream, &error_page(&err)).await;
            continue;
        }
        match parse_callback(&line, expected_state) {
            Ok(code) => {
                let _ = write_response(&mut stream, SUCCESS_PAGE).await;
                return Ok(code);
            }
            Err(e) => {
                let _ = write_response(&mut stream, &error_page(&e.to_string())).await;
                // A provider error with our state is authoritative. A malformed
                // code callback is not: keep listening for the browser retry.
                if params.contains_key("error") {
                    return Err(e);
                }
            }
        }
    }
}

/// The request target (second whitespace-separated token) of an HTTP request
/// line, e.g. `/auth/callback?code=…` from `GET /auth/callback?code=… HTTP/1.1`.
pub(crate) fn request_target(request_line: &str) -> Option<&str> {
    request_line.split_whitespace().nth(1)
}

/// Read the first HTTP request line, tolerating TCP fragmentation. The fixed
/// buffer bounds local memory and the caller supplies a short socket deadline.
pub(crate) async fn read_request_line(stream: &mut TcpStream) -> Result<String> {
    let mut buf = [0u8; 8192];
    let mut used = 0;
    while used < buf.len() {
        let n = stream.read(&mut buf[used..]).await?;
        if n == 0 {
            break;
        }
        used += n;
        if buf[..used].windows(2).any(|bytes| bytes == b"\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf[..used]);
    Ok(text.lines().next().unwrap_or("").to_string())
}

/// Write a minimal `text/html` `200 OK` response and close the connection.
async fn write_response(stream: &mut TcpStream, body: &str) -> Result<()> {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

/// Constant-time string comparison to avoid timing side-channels on the CSRF
/// state. A timing difference that leaks the length of `a` is acceptable here
/// because the expected state has a fixed length and that length is already
/// obvious from the URL.
pub(crate) fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Parse an OAuth callback request line into the authorization `code`, verifying
/// the returned `state` matches `expected_state`.
///
/// Errors on: an `error` query param (surfacing `error_description` when
/// present), a missing/empty `code`, or a `state` mismatch (possible CSRF).
/// Factored out of the server so the query + state logic is unit-testable.
fn parse_callback(request_line: &str, expected_state: &str) -> Result<String> {
    let target = request_target(request_line).ok_or_else(|| anyhow!("malformed request line"))?;
    let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
    let params = parse_query(query);

    let state = params.get("state").map(String::as_str).unwrap_or("");
    if !constant_time_eq(state, expected_state) {
        // Do NOT echo `expected_state` — this message is written into the HTML
        // page returned to whoever hit the localhost port and into the
        // transcript, so disclosing our own CSRF token to a local prober is
        // gratuitous. The received value is enough to diagnose.
        bail!("state mismatch — possible CSRF (got {state:?})");
    }
    if let Some(err) = params.get("error") {
        let desc = params.get("error_description").unwrap_or(err);
        bail!("authorization failed: {desc}");
    }
    let code = params
        .get("code")
        .filter(|c| !c.is_empty())
        .ok_or_else(|| anyhow!("callback is missing the authorization code"))?;
    Ok(code.clone())
}

const SUCCESS_PAGE: &str = "<!doctype html><html><head><meta charset=\"utf-8\">\
<title>hrdr — signed in</title></head>\
<body style=\"font-family:system-ui,sans-serif;text-align:center;padding:3rem\">\
<h1>You're signed in ✓</h1><p>You can close this tab and return to hrdr.</p>\
</body></html>";

fn error_page(msg: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
<title>hrdr — sign-in failed</title></head>\
<body style=\"font-family:system-ui,sans-serif;text-align:center;padding:3rem\">\
<h1>Sign-in failed</h1><p>{}</p></body></html>",
        html_escape(msg)
    )
}

fn html_escape(s: &str) -> String {
    // `&` MUST be replaced first so the `&` it introduces is not re-escaped by
    // the later replacements.
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

// ── OpenRouter flow (produces a normal API key) ─────────────────────────────

/// The OpenRouter loopback callback URL, carrying the CSRF `state` token.
///
/// OpenRouter's OAuth PKCE flow supports `state` by preserving a `state` query
/// parameter embedded in the `callback_url` you hand it (per OpenRouter's OAuth
/// upgrade — the flow has no separate top-level `state` param the way OpenAI's
/// does). It appends `code` to this URL on redirect, so the callback returns as
/// `…/auth/callback?state=<state>&code=<code>` and `parse_callback` verifies
/// the round-trip. `state` is base64url ([`generate_state`]), so it is already
/// URL-safe and needs no extra encoding here.
pub fn openrouter_callback_url(port: u16, state: &str) -> String {
    format!("http://localhost:{port}/auth/callback?state={state}")
}

/// The OpenRouter authorization URL to open in the browser. `callback_url` is
/// the loopback URL (see [`openrouter_callback_url`], which embeds the CSRF
/// `state`); it is form-encoded whole, so any query it carries survives.
pub fn openrouter_authorize_url(callback_url: &str, challenge: &str) -> String {
    format!(
        "https://openrouter.ai/auth?callback_url={}&code_challenge={}&code_challenge_method=S256",
        form_encode(callback_url),
        form_encode(challenge),
    )
}

/// Exchange an OpenRouter authorization `code` for a plain API key (POST
/// `/api/v1/auth/keys`). The key is returned for the caller to persist.
pub async fn openrouter_exchange(code: &str, verifier: &str) -> Result<String> {
    let body = serde_json::json!({
        "code": code,
        "code_verifier": verifier,
        "code_challenge_method": "S256",
    });
    let resp = oauth_http_client()?
        .post("https://openrouter.ai/api/v1/auth/keys")
        .json(&body)
        .send()
        .await
        .context("requesting an OpenRouter API key")?;
    let status = resp.status();
    if !status.is_success() {
        // Read capped diagnostic but never include the body in the error
        // message: the OpenRouter key-exchange response body IS the API key
        // (`{"key":"sk-or-v1-..."}`), or at minimum contains partial secrets.
        let _ = read_capped_text(resp, MAX_DIAGNOSTIC_BYTES).await;
        bail!("OpenRouter key exchange failed ({status})");
    }
    let v: serde_json::Value =
        serde_json::from_str(&read_capped_text(resp, MAX_DIAGNOSTIC_BYTES).await)
            .context("parsing the OpenRouter key response")?;
    v.get("key")
        .and_then(|k| k.as_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("OpenRouter key exchange response missing `key`"))
}

// ── URL encoding helpers ────────────────────────────────────────────────────

/// `application/x-www-form-urlencoded` encoding, matching JS `URLSearchParams`:
/// alphanumerics and `*-._` pass through, space becomes `+`, everything else is
/// percent-encoded with uppercase hex.
fn form_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'*' | b'-' | b'.' | b'_' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Parse a `k=v&k2=v2` query string into a map, percent-decoding both keys and
/// values (and treating `+` as space).
fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(pair), String::new()),
        })
        .collect()
}

/// Percent-decode a query component (`+` → space, `%XX` → byte).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => match (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push(h * 16 + l);
                    i += 3;
                }
                _ => {
                    out.push(bytes[i]);
                    i += 1;
                }
            },
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── PKCE ────────────────────────────────────────────────────────────────

    #[test]
    fn pkce_verifier_length_and_charset() {
        let (verifier, challenge) = generate_pkce();
        assert!(verifier.len() >= 43, "verifier must be at least 43 chars");
        assert!(
            verifier.bytes().all(|b| PKCE_CHARSET.contains(&b)),
            "verifier must be drawn from the unreserved set"
        );
        // The challenge is the S256 of exactly this verifier.
        assert_eq!(challenge, pkce_challenge(&verifier));
    }

    #[test]
    fn pkce_challenge_matches_rfc7636_vector() {
        // RFC 7636 Appendix B worked example.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(pkce_challenge(verifier), expected);
    }

    #[test]
    fn pkce_pairs_are_random() {
        assert_ne!(generate_pkce().0, generate_pkce().0);
        assert_ne!(generate_state(), generate_state());
    }

    // ── Callback parsing ─────────────────────────────────────────────────────

    #[test]
    fn parse_callback_valid_code_and_state() {
        let line = "GET /auth/callback?code=abc123&state=xyz HTTP/1.1";
        assert_eq!(parse_callback(line, "xyz").unwrap(), "abc123");
    }

    #[test]
    fn parse_callback_url_decodes_the_code() {
        let line = "GET /auth/callback?code=a%2Fb%2Bc&state=xyz HTTP/1.1";
        assert_eq!(parse_callback(line, "xyz").unwrap(), "a/b+c");
    }

    #[test]
    fn parse_callback_rejects_wrong_state() {
        let line = "GET /auth/callback?code=abc&state=bad HTTP/1.1";
        let err = parse_callback(line, "expected").unwrap_err().to_string();
        assert!(err.contains("state mismatch"), "got: {err}");
    }

    #[test]
    fn parse_callback_surfaces_error_param() {
        let line = "GET /auth/callback?error=access_denied&error_description=User+said+no&state=xyz HTTP/1.1";
        let err = parse_callback(line, "xyz").unwrap_err().to_string();
        assert!(err.contains("User said no"), "got: {err}");
    }

    #[test]
    fn parse_callback_rejects_missing_code() {
        let line = "GET /auth/callback?state=xyz HTTP/1.1";
        let err = parse_callback(line, "xyz").unwrap_err().to_string();
        assert!(err.contains("missing the authorization code"), "got: {err}");
    }

    // ── HTML escaping ────────────────────────────────────────────────────────

    #[test]
    fn html_escape_covers_all_five_entities() {
        assert_eq!(html_escape("&"), "&amp;");
        assert_eq!(html_escape("<"), "&lt;");
        assert_eq!(html_escape(">"), "&gt;");
        assert_eq!(html_escape("\""), "&quot;");
        assert_eq!(html_escape("'"), "&#39;");

        // Combined input exercises every entity together.
        assert_eq!(
            html_escape("he said \"<a href='x'>&\""),
            "he said &quot;&lt;a href=&#39;x&#39;&gt;&amp;&quot;"
        );

        // `&` is escaped exactly once — a literal `&amp;` round-trips to
        // `&amp;amp;`, not `&amp;amp;amp;...`.
        assert_eq!(html_escape("&amp;"), "&amp;amp;");
    }

    // ── URL builders ─────────────────────────────────────────────────────────

    #[test]
    fn openrouter_authorize_url_is_pinned() {
        let url = openrouter_authorize_url("http://localhost:8976/callback", "chal_abc");
        assert_eq!(
            url,
            "https://openrouter.ai/auth?callback_url=http%3A%2F%2Flocalhost%3A8976%2Fcallback\
             &code_challenge=chal_abc&code_challenge_method=S256"
        );
    }

    /// The OpenRouter callback URL embeds the CSRF `state`, and the callback
    /// OpenRouter returns (`state` + appended `code`) round-trips through
    /// `parse_callback` — while a forged or missing `state` is refused. This is
    /// the CSRF defence the flow previously lacked (it awaited with an empty
    /// `expected_state`, accepting any callback).
    #[test]
    fn openrouter_callback_carries_state_that_parse_callback_validates() {
        // `generate_state` is base64url, so a token like this needs no encoding.
        let state = "Xy_9-abcDEF";
        assert_eq!(
            openrouter_callback_url(1456, state),
            "http://localhost:1456/auth/callback?state=Xy_9-abcDEF"
        );

        // OpenRouter redirects to that URL with `code` appended (with `&`, since
        // the callback already carries `?state=`): the round-trip validates.
        let good = format!("GET /auth/callback?state={state}&code=THE_CODE HTTP/1.1");
        assert_eq!(parse_callback(&good, state).unwrap(), "THE_CODE");

        // A forged callback with a different state is rejected as possible CSRF.
        let forged = "GET /auth/callback?state=attacker&code=EVIL HTTP/1.1";
        assert!(parse_callback(forged, state).is_err());

        // A callback with NO state (the pre-fix always-accept path) is rejected.
        let bare = "GET /auth/callback?code=THE_CODE HTTP/1.1";
        assert!(parse_callback(bare, state).is_err());
    }

    /// No callback ever arrives, so only the caller's deadline ends the wait.
    #[tokio::test]
    async fn a_callback_wait_ends_at_its_deadline() {
        let listener = bind_callback_listener(0).unwrap();
        let error = await_oauth_code_on(listener, "state", Duration::from_millis(120))
            .await
            .expect_err("nothing calls back");
        assert!(error.to_string().contains("timed out"), "{error}");
    }

    #[test]
    fn bind_callback_listener_binds_an_ephemeral_port() {
        // Port 0 = OS-assigned: the OpenRouter flow's callback URL is built by
        // us and handed to the provider, so any port works.
        let listener = bind_callback_listener(0).expect("an ephemeral callback port binds");
        assert_ne!(
            listener.local_addr().unwrap().port(),
            0,
            "an ephemeral bind reports a real port"
        );
    }

    #[test]
    fn bind_callback_listener_refuses_an_in_use_port() {
        // A pre-squatted port must fail the bind — this is what turns a
        // squatter's capture of the browser redirect into a login failure
        // instead of a login DoS.
        let squatter = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = squatter.local_addr().unwrap().port();
        let err = bind_callback_listener(port)
            .expect_err("binding a port another listener already holds must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse, "got: {err}");
    }

    #[tokio::test]
    async fn wrong_state_callback_cannot_end_the_real_login() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let waiter = tokio::spawn(async move { accept_callback(&listener, "right").await });

        for target in [
            "/auth/callback?code=forged&state=wrong",
            "/auth/callback?error=access_denied&state=wrong",
            "/auth/callback?code=&state=right",
        ] {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(format!("GET {target} HTTP/1.1\r\n\r\n").as_bytes())
                .await
                .unwrap();
        }

        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET /auth/callback?code=real&state=right HTTP/1.1\r\n\r\n")
            .await
            .unwrap();

        assert_eq!(waiter.await.unwrap().unwrap(), "real");
    }

    #[tokio::test]
    async fn oauth_http_client_has_a_bounded_timeout() {
        // `reqwest::Client::new()` has NO total-request timeout, so a
        // black-holed network would hang the key exchange. Pin the constant and
        // confirm the fallible builder succeeds.
        assert_eq!(OAUTH_HTTP_TIMEOUT, Duration::from_secs(30));
        oauth_http_client().expect("the OAuth HTTP client builds");

        // Prove the underlying mechanism (`.timeout(...)` on the client) really
        // bounds a hung request rather than hanging forever: a listener that
        // accepts the connection but never responds must still fail fast.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            // Accept and hold the connection open without ever responding.
            if let Ok((stream, _)) = listener.accept() {
                std::mem::forget(stream);
            }
        });
        let short_timeout_client = hrdr_llm::client_builder()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let res = short_timeout_client
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await;
        let err = res.expect_err("a black-holed server must time out, not hang forever");
        assert!(err.is_timeout(), "got: {err}");
    }

    // ── encoding helpers ─────────────────────────────────────────────────────

    #[test]
    fn form_encode_matches_urlsearchparams() {
        assert_eq!(form_encode("a b"), "a+b");
        assert_eq!(form_encode("http://x/y"), "http%3A%2F%2Fx%2Fy");
        assert_eq!(form_encode("keep-._*"), "keep-._*");
    }
}
