//! The loopback listener the browser is redirected to.

use std::collections::HashMap;
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio::io::AsyncWriteExt;
use tokio::net::{
    TcpListener,
    TcpStream,
};

use crate::oauth::{
    constant_time_eq,
    read_request_line,
    request_target,
};

use super::STARTER_CLIENT_ID;
use super::flow::SignInError;
use super::secret::Secret;

pub(super) const CALLBACK_PATH: &str = "/auth/callback";

/// How long one connection has to send its request line.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);
/// Connections served at once, which bounds the sockets a local process can
/// make hrdr hold. Idle ones past it hold the browser off only until one
/// times out.
const CONNECTIONS_CAPACITY: usize = 32;

/// What the attempt's callback must match.
pub(super) struct Expected<'a> {
    pub(super) state: &'a str,
    pub(super) issuer: &'a str,
    /// The saved client id of a returning sign-in; `None` when registering.
    pub(super) client_id: Option<&'a str>,
}

pub(super) struct Callback {
    pub(super) code: Secret,
    /// The issued (or saved) client id to exchange the code with.
    pub(super) client_id: String,
}

/// Serve the listener until a request with this attempt's `state` decides it.
/// Anything else is answered and ignored.
pub(super) async fn wait(
    listener: &TcpListener,
    expected: &Expected<'_>,
) -> Result<Callback, SignInError> {
    let mut connections = FuturesUnordered::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if connections.len() < CONNECTIONS_CAPACITY => {
                match accepted {
                    Ok((stream, _)) => connections.push(serve(stream, expected)),
                    // The caller's timeout bounds a listener that stays broken.
                    Err(_) => tokio::time::sleep(ACCEPT_RETRY_DELAY).await,
                }
            }
            Some(outcome) = connections.next() => {
                if let Some(outcome) = outcome {
                    return outcome;
                }
            }
        }
    }
}

async fn serve(
    mut stream: TcpStream,
    expected: &Expected<'_>,
) -> Option<Result<Callback, SignInError>> {
    let line = tokio::time::timeout(REQUEST_TIMEOUT, read_request_line(&mut stream))
        .await
        .ok()?
        .ok()?;
    let outcome = judge(&line, expected);
    let (status, text) = match &outcome {
        Some(Ok(_)) => ("200 OK", "Received. Return to hrdr to finish signing in."),
        Some(Err(_)) => ("400 Bad Request", "Sign-in failed. Return to hrdr."),
        None => ("404 Not Found", "Not the sign-in hrdr is waiting for."),
    };
    // The browser's page is a courtesy; the outcome stands without it.
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{text}",
        text.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
    outcome
}

/// `None` for a request that is not this attempt's callback.
fn judge(line: &str, expected: &Expected<'_>) -> Option<Result<Callback, SignInError>> {
    if !line.starts_with("GET ") {
        return None;
    }
    let (path, query) = request_target(line)?.split_once('?')?;
    if path != CALLBACK_PATH {
        return None;
    }
    let url = reqwest::Url::parse(&format!("http://127.0.0.1/?{query}")).ok()?;
    let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
    // A process that did not start this attempt does not know its state.
    if !constant_time_eq(params.get("state")?, expected.state) {
        return None;
    }
    let failed = |why: &str| Some(Err(SignInError::failed(why)));
    if params.get("iss").is_some_and(|iss| iss != expected.issuer) {
        return failed("the callback came from another issuer");
    }
    if let Some(error) = params.get("error") {
        return match error.as_str() {
            "access_denied" => Some(Err(SignInError::Denied)),
            _ => failed("OpenAI reported an error instead of signing in"),
        };
    }
    let named = params.get("client_id").map(String::as_str);
    let client_id = match (expected.client_id, named) {
        (Some(saved), Some(named)) if named != saved => {
            return failed("the callback named a different client id");
        }
        (Some(saved), _) => saved,
        (None, Some(issued)) if issued != STARTER_CLIENT_ID && is_client_id(issued) => issued,
        (None, _) => return failed("no client id was issued, so registration is incomplete"),
    };
    let code = params.get("code").filter(|code| !code.is_empty())?;
    Some(Ok(Callback {
        code: code.clone().into(),
        client_id: client_id.to_string(),
    }))
}

fn is_client_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}
