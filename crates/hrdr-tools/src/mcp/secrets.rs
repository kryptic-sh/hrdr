//! The credentials one configured server is reached with, which its error text
//! can quote back.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hrdr_llm::secrets::{
    is_plain,
    percent_decoded,
    query_secrets,
    userinfo_secrets,
    with_quoted_forms,
};

use crate::env_name_holds_credential;

/// The shortest URL path segment taken for a token on its own.
const PATH_TOKEN_MIN_BYTES: usize = 16;

/// Headers that carry no credential, and whose values are ordinary words.
const PLAIN_HEADERS: [&str; 3] = ["accept", "content-type", "user-agent"];

/// The words that open an authorization value, which name its kind.
const AUTH_SCHEMES: [&str; 5] = ["apikey", "basic", "bearer", "digest", "token"];

/// What an HTTP or SSE server is reached with: header values, and the URL's
/// userinfo, query values, path and long path segments.
pub(crate) fn url_secrets(url: &str, headers: &[(String, String)]) -> Vec<String> {
    let mut secrets = Vec::new();
    for (name, value) in headers {
        header_secrets(name, value, &mut secrets);
    }
    let Ok(url) = reqwest::Url::parse(url) else {
        return with_quoted_forms(secrets);
    };
    secrets.extend(userinfo_secrets(&url, true));
    secrets.extend(query_secrets(&url));
    // The whole path, which a "not found" reply quotes, and any segment long
    // enough to be a key, for a reply that quotes it alone. The path is quoted
    // without its outer slashes too, but one segment alone, such as `messages`,
    // is an ordinary word.
    let path = (url.path() != "/").then_some(url.path());
    let inner = Some(url.path().trim_matches('/')).filter(|inner| inner.contains('/'));
    let segments = url
        .path()
        .split('/')
        .filter(|segment| segment.len() >= PATH_TOKEN_MIN_BYTES);
    for part in path.into_iter().chain(inner).chain(segments) {
        secrets.push(part.to_string());
        secrets.push(percent_decoded(part));
    }
    with_quoted_forms(secrets)
}

/// What a command-started server is given: the environment values named as
/// credentials.
pub(crate) fn env_secrets(env: &[(String, String)]) -> Vec<String> {
    with_quoted_forms(
        env.iter()
            .filter(|(name, value)| env_name_holds_credential(name) && !is_plain(value))
            .map(|(_, value)| value.clone())
            .collect(),
    )
}

/// A header's value, and the pieces of it a server can quote on their own.
fn header_secrets(name: &str, value: &str, secrets: &mut Vec<String>) {
    if PLAIN_HEADERS
        .iter()
        .any(|plain| name.eq_ignore_ascii_case(plain))
    {
        return;
    }
    let quotes = ['"', '\''];
    let mut parts = vec![value.to_string()];
    let mut tokens = value
        .split(|c: char| c.is_whitespace() || c == ';' || c == ',')
        .filter(|token| !token.is_empty())
        .peekable();
    let first = tokens.peek().copied().unwrap_or_default();
    let scheme = AUTH_SCHEMES
        .iter()
        .find(|scheme| first.eq_ignore_ascii_case(scheme));
    if scheme.is_some() {
        tokens.next();
    }
    // A scheme with nothing after it is the value, which is already kept.
    for token in tokens {
        parts.push(token.trim_matches(quotes).to_string());
        // What a `name=value` pair holds. The name is no credential.
        if let Some((_, held)) = token.split_once('=') {
            parts.push(held.trim_matches(quotes).to_string());
            parts.extend(held.split(['=', '"', '\'']).map(str::to_string));
        }
    }
    if !name.eq_ignore_ascii_case("authorization") {
        parts.retain(|part| !is_plain(part));
    }
    secrets.append(&mut parts);
    if scheme == Some(&"basic")
        && let Some(encoded) = value.split_whitespace().nth(1)
        && let Ok(bytes) = STANDARD.decode(encoded)
        && let Ok(pair) = String::from_utf8(bytes)
    {
        if let Some((user, password)) = pair.split_once(':') {
            secrets.extend([user.to_string(), password.to_string()]);
        }
        secrets.push(pair);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact_secrets;

    /// `text` as it is shown for a server at `url` sent `header`.
    fn shown(url: &str, header: (&str, &str), text: &str) -> String {
        let headers = [(header.0.to_string(), header.1.to_string())];
        redact_secrets(text, &url_secrets(url, &headers))
    }

    #[test]
    fn a_credential_quoted_in_another_form_is_redacted() {
        const NO_HEADER: (&str, &str) = ("Accept", "*/*");
        // (URL, header, what the server says, what must not be shown)
        let cases = [
            (
                "http://h/mcp?key=Zm9v/YmFy+cXV4",
                NO_HEADER,
                r#"{"error":"bad key Zm9v\/YmFy+cXV4"}"#,
                r"Zm9v\/YmFy+cXV4",
            ),
            (
                "http://h/mcp?key=Zm9v/YmFy==",
                NO_HEADER,
                "login?next=%2Fmcp%3Fkey%3DZm9v%2FYmFy%3D%3D",
                "Zm9v%2FYmFy%3D%3D",
            ),
            (
                "http://h/mcp?key=Zm9v/YmFy==",
                NO_HEADER,
                "login?next=%2fmcp%3fkey%3dZm9v%2fYmFy%3d%3d",
                "Zm9v%2fYmFy%3d%3d",
            ),
            (
                "http://h/mcp",
                ("Cookie", "session=S3cr3tValue; theme=dark"),
                "unknown session S3cr3tValue",
                "S3cr3tValue",
            ),
            (
                "http://h/mcp",
                ("Authorization", "Token token=\"S3cr3tValue\""),
                "invalid token S3cr3tValue",
                "S3cr3tValue",
            ),
            (
                "http://h/mcp",
                ("Authorization", "Basic bWU6aHVudGVyMjI="),
                "wrong password hunter22 for me",
                "hunter22",
            ),
            (
                "http://h/s/k9x2q/mcp",
                NO_HEADER,
                "The route s/k9x2q/mcp could not be found.",
                "k9x2q",
            ),
        ];
        for (url, header, said, secret) in cases {
            let shown = shown(url, header, said);
            assert!(!shown.contains(secret), "{secret} in: {shown}");
        }
    }

    #[test]
    fn a_setting_that_is_no_credential_is_left_in_the_text() {
        let said = "send application/json; should be true or false";
        assert_eq!(
            shown(
                "http://h/?read_only=true",
                ("Accept", "application/json"),
                said
            ),
            said
        );
        assert_eq!(shown("http://h/", ("X-Read-Only", "false"), said), said);
        // An endpoint of one short segment is an ordinary word.
        let said = "Invalid messages array";
        assert_eq!(shown("http://h/messages/", ("Accept", "*/*"), said), said);
        // `Authorization` is redacted whatever it holds.
        assert_eq!(
            shown("http://h/", ("Authorization", "default"), "by default"),
            "by [redacted]"
        );
    }
}
