//! The shared harness: a mock OpenAI, test-only signing keys and a "browser".

mod access;
mod browser;
mod id_token;
mod old_login;
mod sign_in;
mod sign_out;
mod store;

use std::collections::{
    HashMap,
    VecDeque,
};
use std::path::Path;
use std::sync::{
    Arc,
    LazyLock,
    Mutex,
};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use graviola::signing::rsa::{
    KeySize,
    SigningKey,
};
use serde_json::{
    Value,
    json,
};
use tokio::io::{
    AsyncReadExt,
    AsyncWriteExt,
};
use tokio::net::TcpListener;

use super::*;

pub(super) const ISSUED: &str = "oaiapp_test";
pub(super) const ALL_SCOPES: &str = SCOPES;

/// A **test-only** RSA key, generated afresh by every test run.
pub(super) struct TestKey {
    pub(super) kid: &'static str,
    signing: SigningKey,
}

/// The key the mock publishes.
pub(super) static PUBLISHED: LazyLock<TestKey> = LazyLock::new(|| TestKey::new("published"));
/// A key it does not, claiming the published key's id.
pub(super) static FORGER: LazyLock<TestKey> = LazyLock::new(|| TestKey::new("published"));

impl TestKey {
    fn new(kid: &'static str) -> Self {
        Self {
            kid,
            signing: SigningKey::generate(KeySize::Rsa2048).unwrap(),
        }
    }

    pub(super) fn jwk(&self) -> Value {
        let mut buffer = [0u8; 2048];
        let der = self.signing.public_key();
        let der = der.to_pkcs1_der(&mut buffer).unwrap();
        // SEQUENCE { INTEGER n, INTEGER e }
        let mut sequence = der_value(&mut &der[..]);
        let n = der_value(&mut sequence);
        let e = der_value(&mut sequence);
        json!({
            "kty": "RSA", "kid": self.kid, "alg": "RS256", "use": "sig",
            "n": URL_SAFE_NO_PAD.encode(n), "e": URL_SAFE_NO_PAD.encode(e),
        })
    }

    /// A compact JWS over `header` and `claims`, signed RS256 whatever the
    /// header says.
    pub(super) fn token(&self, header: &Value, claims: &Value) -> String {
        let signed = format!("{}.{}", encode(header), encode(claims));
        let mut buffer = [0u8; 512];
        let signature = self
            .signing
            .sign_pkcs1_sha256(&mut buffer, signed.as_bytes())
            .unwrap();
        format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature))
    }
}

/// Take one DER element's content off the front of `input`.
fn der_value<'a>(input: &mut &'a [u8]) -> &'a [u8] {
    let first = usize::from(input[1]);
    let (len, header) = if first < 0x80 {
        (first, 2)
    } else {
        let count = first & 0x7f;
        let len = input[2..2 + count]
            .iter()
            .fold(0, |len, &b| len << 8 | usize::from(b));
        (len, 2 + count)
    };
    let value = &input[header..header + len];
    *input = &input[header + len..];
    value
}

pub(super) fn encode(value: &Value) -> String {
    URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).unwrap())
}

pub(super) fn now_secs() -> u64 {
    crate::unix_millis() / 1000
}

/// One request the mock received.
#[derive(Clone)]
pub(super) struct Request {
    pub(super) path: String,
    pub(super) form: HashMap<String, String>,
}

pub(super) type Hook = Box<dyn FnOnce() + Send>;

pub(crate) struct MockState {
    pub(super) issuer: String,
    pub(super) requests: Vec<Request>,
    /// Replies to the next token requests; when empty they succeed.
    pub(crate) token_replies: VecDeque<(u16, Value)>,
    /// Runs while the next token request is being answered.
    pub(super) on_token: Option<Hook>,
    /// Hold a refresh until a second one arrives, or this long.
    pub(super) hold_refresh: Duration,
    pub(super) nonce: String,
    pub(super) sub: String,
    pub(crate) scope: Option<String>,
    pub(super) expires_in: u64,
    pub(super) revoke_status: u16,
    /// Replaces the revocation endpoint in the discovery document.
    pub(super) revocation_endpoint: Option<String>,
    /// Replaces the issuer in the discovery document.
    pub(super) discovery_issuer: Option<String>,
    /// Answer token and revocation requests with a redirect to this server.
    pub(super) redirect_to: Option<String>,
    /// Keep a revocation waiting this long.
    pub(crate) hold_revoke: Duration,
    refresh_tokens_used: Vec<String>,
    issued: u32,
}

impl MockState {
    fn refreshes(&self) -> usize {
        self.requests
            .iter()
            .filter(|r| {
                r.form
                    .get("grant_type")
                    .is_some_and(|g| g == "refresh_token")
            })
            .count()
    }

    fn grant(&mut self, form: &HashMap<String, String>) -> (u16, Value) {
        if let Some(reply) = self.token_replies.pop_front() {
            return reply;
        }
        if let Some(used) = form.get("refresh_token") {
            // A refresh token works once.
            if self.refresh_tokens_used.contains(used) {
                return (400, json!({"error": "invalid_grant"}));
            }
            self.refresh_tokens_used.push(used.clone());
        }
        self.issued += 1;
        let n = self.issued;
        let mut body = json!({
            "access_token": format!("access-secret-{n}"),
            "refresh_token": format!("refresh-secret-{n}"),
            "token_type": "Bearer",
            "expires_in": self.expires_in,
        });
        if let Some(scope) = &self.scope {
            body["scope"] = json!(scope);
        }
        if form["grant_type"] == "authorization_code" {
            let claims = json!({
                "iss": self.issuer, "aud": form["client_id"], "sub": self.sub,
                "nonce": self.nonce, "exp": now_secs() + 600, "email": "user@example.com",
            });
            let header = json!({"alg": "RS256", "kid": PUBLISHED.kid});
            body["id_token"] = json!(PUBLISHED.token(&header, &claims));
        }
        (200, body)
    }
}

/// A mock of OpenAI's token, key, discovery and revocation endpoints.
pub(crate) struct Mock {
    pub(super) base: String,
    state: Arc<Mutex<MockState>>,
}

impl Mock {
    pub(crate) async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(MockState {
            issuer: base.clone(),
            requests: Vec::new(),
            token_replies: VecDeque::new(),
            on_token: None,
            hold_refresh: Duration::ZERO,
            nonce: String::new(),
            sub: "subject-1".into(),
            scope: Some(ALL_SCOPES.into()),
            expires_in: 3600,
            revoke_status: 200,
            revocation_endpoint: None,
            discovery_issuer: None,
            redirect_to: None,
            hold_revoke: Duration::ZERO,
            refresh_tokens_used: Vec::new(),
            issued: 0,
        }));
        let shared = state.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, shared.clone()));
            }
        });
        Self { base, state }
    }

    pub(crate) fn state(&self) -> std::sync::MutexGuard<'_, MockState> {
        self.state.lock().unwrap()
    }

    pub(crate) fn requests_to(&self, path: &str) -> Vec<HashMap<String, String>> {
        self.state()
            .requests
            .iter()
            .filter(|r| r.path == path)
            .map(|r| r.form.clone())
            .collect()
    }

    /// A handle whose files are under `dir` and whose endpoints are this mock.
    pub(crate) fn sign_in(&self, dir: &Path) -> ChatGptSignIn {
        sign_in_at(&self.base, dir)
    }
}

pub(super) fn sign_in_at(base: &str, dir: &Path) -> ChatGptSignIn {
    ChatGptSignIn {
        endpoints: Endpoints {
            issuer: base.to_string(),
            authorize: format!("{base}/authorize"),
            token: format!("{base}/token"),
            discovery: format!("{base}/discovery"),
            jwks: format!("{base}/jwks"),
            resource: format!("{base}/v1"),
        },
        credentials: dir.join("chatgpt-auth.json"),
        host_id: dir.join("data/chatgpt-host.json"),
        callback_timeout: Duration::from_secs(20),
        lock_timeout: Duration::from_secs(20),
        early_refresh_timeout: Duration::from_secs(2),
        early_refresh_retry_delay: Duration::from_secs(60),
        revoke_timeout: Duration::from_secs(10),
    }
}

async fn serve(mut stream: tokio::net::TcpStream, state: Arc<Mutex<MockState>>) {
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    let (head_len, body_len) = loop {
        let n = stream.read(&mut buffer).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        data.extend_from_slice(&buffer[..n]);
        let text = String::from_utf8_lossy(&data);
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text[..end]
                .lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, v)| v.trim().parse().unwrap());
            break (end + 4, length);
        }
    };
    while data.len() < head_len + body_len {
        let n = stream.read(&mut buffer).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        data.extend_from_slice(&buffer[..n]);
    }
    let head = String::from_utf8_lossy(&data[..head_len]).into_owned();
    let path = head.split_whitespace().nth(1).unwrap().to_string();
    let body = String::from_utf8_lossy(&data[head_len..]).into_owned();
    let url = reqwest::Url::parse(&format!("http://x/?{body}")).unwrap();
    let form: HashMap<String, String> = url.query_pairs().into_owned().collect();

    let refresh = form.get("grant_type").is_some_and(|g| g == "refresh_token");
    let hold = {
        let mut state = state.lock().unwrap();
        state.requests.push(Request {
            path: path.clone(),
            form: form.clone(),
        });
        state.hold_refresh
    };
    if refresh {
        let started = tokio::time::Instant::now();
        while started.elapsed() < hold && state.lock().unwrap().refreshes() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    if path == "/revoke" {
        let hold = state.lock().unwrap().hold_revoke;
        tokio::time::sleep(hold).await;
    }
    let redirect = state.lock().unwrap().redirect_to.clone();
    if let Some(target) = redirect.filter(|_| path == "/token" || path == "/revoke") {
        let response = format!(
            "HTTP/1.1 307 X\r\nLocation: {target}{path}\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n"
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
        return;
    }
    let (status, reply) = {
        let mut state = state.lock().unwrap();
        match path.as_str() {
            "/token" => {
                if let Some(hook) = state.on_token.take() {
                    hook();
                }
                state.grant(&form)
            }
            "/jwks" => (200, json!({"keys": [PUBLISHED.jwk()]})),
            "/discovery" => {
                let endpoint = state
                    .revocation_endpoint
                    .clone()
                    .unwrap_or_else(|| format!("{}/revoke", state.issuer));
                (
                    200,
                    json!({
                        "issuer": state.discovery_issuer.as_ref().unwrap_or(&state.issuer),
                        "revocation_endpoint": endpoint,
                    }),
                )
            }
            "/revoke" => (state.revoke_status, Value::Null),
            _ => (404, Value::Null),
        }
    };
    let reply = if reply.is_null() {
        String::new()
    } else {
        reply.to_string()
    };
    let response = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nx-request-id: req-1\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// A query parameter of `url`.
pub(super) fn param(url: &str, name: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// `GET url`, as a browser would, giving the status.
pub(super) async fn get(url: &str) -> u16 {
    hrdr_llm::client_builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(url)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// The callback URL for the attempt at `authorize_url`, carrying its state.
pub(super) fn callback_url(authorize_url: &str, extra: &[(&str, &str)]) -> String {
    let redirect = param(authorize_url, "redirect_uri").unwrap();
    let state = param(authorize_url, "state").unwrap();
    let mut params = vec![("state", state.as_str())];
    params.extend_from_slice(extra);
    reqwest::Url::parse_with_params(&redirect, params)
        .unwrap()
        .to_string()
}

/// Finish `pending` with a callback carrying `extra`.
pub(super) async fn answer(
    mock: &Mock,
    pending: PendingSignIn,
    extra: &[(&str, &str)],
) -> Result<Finished, SignInError> {
    let url = pending.authorize_url().expose().to_string();
    mock.state().nonce = param(&url, "nonce").unwrap();
    let callback = callback_url(&url, extra);
    let (finished, _) = tokio::join!(pending.finish(), get(&callback));
    finished
}

pub(super) const REGISTERED: &[(&str, &str)] = &[("code", "code-secret"), ("client_id", ISSUED)];

/// Register and sign in, giving the account.
pub(crate) async fn register(mock: &Mock, sign_in: &ChatGptSignIn) -> AccountSummary {
    let pending = sign_in.begin(SignInTarget::New).unwrap();
    match answer(mock, pending, REGISTERED).await.unwrap() {
        Finished::SignedIn(signed) => signed.account,
        Finished::Retry(_) => panic!("unexpected retry"),
    }
}
