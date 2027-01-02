//! The requests to OpenAI: token grants, documents and revocation.
//!
//! No error here quotes a response body or a request: both carry secrets.

use std::fmt;
use std::time::Duration;

use anyhow::{
    Context,
    Result,
    anyhow,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use hrdr_llm::capped_read::read_capped_json;

use super::secret::Secret;
use super::store::Tokens;

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// Cap on a token response, the discovery document and the key set.
const RESPONSE_MAX_BYTES: usize = 64 * 1024;

/// A client that follows no redirect, which could carry a token elsewhere.
fn client() -> Result<reqwest::Client> {
    hrdr_llm::client_builder()
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("building the sign-in HTTP client")
}

/// A failed request with its causes, and without its URL.
fn network_error(e: reqwest::Error, doing: &str) -> anyhow::Error {
    anyhow::Error::new(e.without_url()).context(doing.to_string())
}

/// `GET` a JSON document.
pub(super) async fn get_json<T: DeserializeOwned>(url: &str, what: &str) -> Result<T> {
    let response = client()?
        .get(url)
        .send()
        .await
        .map_err(|e| network_error(e, &format!("fetching {what}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(anyhow!("fetching {what} failed ({status})"));
    }
    read_capped_json(response, RESPONSE_MAX_BYTES)
        .await
        .map_err(|_| anyhow!("{what} is not the expected JSON, or is too large"))
}

/// Why the token endpoint gave no tokens.
#[derive(Debug)]
pub(super) enum TokenError {
    /// It answered with an error status.
    Refused {
        status: u16,
        /// The OAuth error code, stripped to plain characters.
        code: Option<String>,
        request_id: Option<String>,
    },
    /// No answer, or one that made no sense.
    Failed(anyhow::Error),
}

impl TokenError {
    pub(super) fn code(&self) -> Option<&str> {
        match self {
            Self::Refused { code, .. } => code.as_deref(),
            Self::Failed(_) => None,
        }
    }
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused {
                status,
                code,
                request_id,
            } => {
                write!(f, "OpenAI refused the token request (HTTP {status}")?;
                if let Some(code) = code {
                    write!(f, ", {code}")?;
                }
                if let Some(id) = request_id {
                    write!(f, ", request id {id}")?;
                }
                f.write_str(")")
            }
            Self::Failed(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for TokenError {}

#[derive(Deserialize)]
pub(super) struct TokenResponse {
    access_token: Secret,
    #[serde(default)]
    refresh_token: Option<Secret>,
    #[serde(default)]
    pub(super) id_token: Option<Secret>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    earliest_refresh_at: Option<Value>,
}

impl TokenResponse {
    /// The tokens to store. A refresh that repeats no refresh token or scope
    /// keeps those of `previous`.
    pub(super) fn into_tokens(self, previous: Option<&Tokens>) -> Tokens {
        let lifetime_ms = self.expires_in.unwrap_or(3600).saturating_mul(1000);
        Tokens {
            access: self.access_token,
            refresh: self
                .refresh_token
                .or_else(|| previous.and_then(|p| p.refresh.clone())),
            expires_at_ms: crate::unix_millis().saturating_add(lifetime_ms),
            earliest_refresh_at_ms: self.earliest_refresh_at.as_ref().and_then(epoch_ms),
            scopes: match self.scope {
                Some(scope) => scope.split_whitespace().map(str::to_string).collect(),
                None => previous.map(|p| p.scopes.clone()).unwrap_or_default(),
            },
        }
    }
}

/// `earliest_refresh_at` as epoch milliseconds. OpenAI does not document its
/// form, so epoch seconds, epoch milliseconds and RFC 3339 are all read, and
/// anything else is ignored.
pub(super) fn epoch_ms(value: &Value) -> Option<u64> {
    // Seconds stay below this until the year 5138; milliseconds passed it in
    // 1973.
    const FIRST_MS_VALUE: u64 = 100_000_000_000;
    let number = value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()));
    match number {
        Some(n) if n < FIRST_MS_VALUE => n.checked_mul(1000),
        Some(n) => Some(n),
        None => value
            .as_str()
            .and_then(|s| s.parse::<jiff::Timestamp>().ok())
            .and_then(|t| u64::try_from(t.as_millisecond()).ok()),
    }
}

/// `POST` a grant to the token endpoint.
pub(super) async fn token_grant(
    url: &str,
    form: &[(&str, &str)],
) -> Result<TokenResponse, TokenError> {
    let response = client()
        .map_err(TokenError::Failed)?
        .post(url)
        .form(form)
        .send()
        .await
        .map_err(|e| TokenError::Failed(network_error(e, "requesting tokens")))?;
    let status = response.status();
    let request_id = response
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .and_then(plain);
    let body = read_capped_json::<Value>(response, RESPONSE_MAX_BYTES).await;
    if !status.is_success() {
        // `{"error": "…"}` or `{"error": {"code": "…"}}`.
        let code = body.ok().and_then(|body| {
            let error = &body["error"];
            error
                .as_str()
                .or_else(|| error["code"].as_str())
                .and_then(plain)
        });
        return Err(TokenError::Refused {
            status: status.as_u16(),
            code,
            request_id,
        });
    }
    body.ok()
        .and_then(|body| serde_json::from_value(body).ok())
        .ok_or_else(|| TokenError::Failed(anyhow!("could not read the token response")))
}

/// A server-supplied identifier that is safe to show, or nothing.
fn plain(text: &str) -> Option<String> {
    let plain = !text.is_empty()
        && text.len() <= 64
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    plain.then(|| text.to_string())
}

/// Why a revocation was not confirmed.
#[derive(Debug)]
pub(super) struct RevokeError {
    /// A network failure or a server error, worth another try.
    pub(super) retryable: bool,
    pub(super) reason: String,
}

/// Revoke `refresh_token` at `endpoint`.
pub(super) async fn revoke(
    endpoint: reqwest::Url,
    client_id: &str,
    refresh_token: &Secret,
) -> Result<(), RevokeError> {
    let failed = |retryable, e: anyhow::Error| RevokeError {
        retryable,
        reason: format!("{e:#}"),
    };
    let response = client()
        .map_err(|e| failed(false, e))?
        .post(endpoint)
        .form(&[
            ("token", refresh_token.expose()),
            ("token_type_hint", "refresh_token"),
            ("client_id", client_id),
        ])
        .send()
        .await
        .map_err(|e| failed(true, network_error(e, "revocation request")))?;
    let status = response.status();
    if status == reqwest::StatusCode::OK {
        Ok(())
    } else {
        Err(failed(
            status.is_server_error(),
            anyhow!("revocation was refused ({status})"),
        ))
    }
}
