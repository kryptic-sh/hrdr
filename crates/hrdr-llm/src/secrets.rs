//! The credentials a URL holds, and the forms in which a server's reply can
//! write them back. Shared by the provider client and the MCP client.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

/// The shortest secret substituted in error text. Short values are likely
/// ordinary words or single characters and would shred unrelated messages.
pub const MIN_SECRET_LEN: usize = 4;

/// Settings that are no credential. Userinfo and `Authorization` are redacted
/// whatever they hold.
const PLAIN_VALUES: [&str; 5] = ["true", "false", "null", "none", "default"];

/// Whether `value` is an ordinary setting, no credential.
pub fn is_plain(value: &str) -> bool {
    PLAIN_VALUES
        .iter()
        .any(|plain| value.eq_ignore_ascii_case(plain))
}

/// The userinfo of `url`, as written, decoded and as basic authentication sends
/// it. Without `with_username`, the name is left out on its own.
pub fn userinfo_secrets(url: &reqwest::Url, with_username: bool) -> Vec<String> {
    let mut secrets = Vec::new();
    let user = percent_decoded(url.username());
    let password = percent_decoded(url.password().unwrap_or_default());
    if !url.username().is_empty() || url.password().is_some() {
        // As basic authentication sends it.
        secrets.push(STANDARD.encode(format!("{user}:{password}")));
    }
    if with_username {
        secrets.push(user);
        secrets.push(url.username().to_string());
    }
    secrets.push(password);
    secrets.extend(url.password().map(str::to_string));
    secrets
}

/// The query values of `url`, as written and decoded, without the plain ones.
pub fn query_secrets(url: &reqwest::Url) -> Vec<String> {
    let written = url
        .query()
        .unwrap_or_default()
        .split('&')
        .map(|pair| pair.split_once('=').map_or(pair, |(_, value)| value))
        .map(str::to_string);
    let decoded = url.query_pairs().map(|(_, value)| value.into_owned());
    written
        .chain(decoded)
        .filter(|value| !is_plain(value))
        .collect()
}

/// Each secret, and the ways a reply can write it: percent-encoded, with either
/// case of hex digit, and with its slashes escaped as JSON allows.
pub fn with_quoted_forms(secrets: Vec<String>) -> Vec<String> {
    let mut all = Vec::new();
    // Judged by its own length: a form of a short value is longer than it.
    for secret in secrets
        .into_iter()
        .filter(|secret| secret.len() >= MIN_SECRET_LEN)
    {
        let encoded = percent_encode(&secret);
        all.push(lower_hex(&encoded));
        all.push(encoded);
        all.push(secret.replace('/', "\\/"));
        all.push(secret);
    }
    all
}

/// Percent-encode a query string (RFC 3986 unreserved kept; space → `%20`).
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `encoded` with the digits of its escapes in lower case.
fn lower_hex(encoded: &str) -> String {
    let mut digits_left = 0;
    encoded
        .chars()
        .map(|c| {
            if c == '%' {
                digits_left = 2;
                c
            } else if digits_left > 0 {
                digits_left -= 1;
                c.to_ascii_lowercase()
            } else {
                c
            }
        })
        .collect()
}

/// Percent-decode userinfo or a path. Not a query's decoder, which turns `+`
/// into a space: here a `+` is itself.
pub fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%')
            .then(|| text.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(escaped.unwrap_or(bytes[i]));
        i += if escaped.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}
