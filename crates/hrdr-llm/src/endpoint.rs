//! A provider endpoint as it may be shown: the configured URL can hold a
//! credential in its userinfo or query, which only the request may carry.

use crate::capped_read::TRUNCATION_MARKER;
use crate::client::truncate_error_text;
use crate::secrets::{
    MIN_SECRET_LEN,
    percent_decoded,
    query_secrets,
    userinfo_secrets,
    with_quoted_forms,
};
use crate::{
    ChatError,
    ChatErrorKind,
    is_context_overflow,
    retry_after_hint,
    unsupported_param,
};

/// Shown for a URL that cannot be taken apart and may hold a credential.
const UNSHOWN_ENDPOINT: &str = "[unreadable endpoint]";

/// The form of the endpoint `url` for messages, logs and saved files: scheme,
/// host, port and path, without userinfo, query or fragment. A URL with none of
/// those is returned as written.
pub fn display_endpoint(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut parsed) if parsed.has_host() => {
            if parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.query().is_none()
                && parsed.fragment().is_none()
            {
                return url.to_string();
            }
            // Neither can fail on a URL with a host, save for `file:`, which
            // has no userinfo to remove.
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.as_str().trim_end_matches('/').to_string()
        }
        _ if url.contains(['@', '?', '#']) => UNSHOWN_ENDPOINT.to_string(),
        _ => url.to_string(),
    }
}

/// The credentials `base_url` holds, longest first. A username beside a
/// password is a name, not a credential.
fn endpoint_secrets(base_url: &str) -> Vec<String> {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return Vec::new();
    };
    let mut secrets = userinfo_secrets(&url, url.password().is_none());
    secrets.extend(query_secrets(&url));
    // A bare `?key` has no value for `query_secrets` to decode.
    let bare = url.query().unwrap_or_default().split('&');
    secrets.extend(bare.filter(|pair| !pair.contains('=')).map(percent_decoded));
    let mut secrets = with_quoted_forms(secrets);
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets.dedup();
    secrets
}

/// `text`, which a server may have filled with what it was sent, without the
/// credentials of `base_url`.
pub(crate) fn scrub_text(base_url: &str, text: String) -> String {
    let secrets = endpoint_secrets(base_url);
    let mut text = secrets
        .iter()
        .fold(text, |text, secret| text.replace(secret, "[redacted]"));
    // A body cut at its read cap can end in the first part of a secret.
    if let Some(end) = text.find(TRUNCATION_MARKER) {
        let head = &text[..end];
        let partial = secrets
            .iter()
            .filter_map(|secret| {
                (MIN_SECRET_LEN..secret.len())
                    .rev()
                    .find(|&len| secret.get(..len).is_some_and(|part| head.ends_with(part)))
            })
            .max();
        if let Some(len) = partial {
            text.replace_range(end - len..end, "[redacted]");
        }
    }
    text
}

/// A server's payload as an error quotes it: scrubbed whole, then cut.
pub(crate) fn quoted(base_url: &str, payload: &str) -> String {
    truncate_error_text(&scrub_text(base_url, payload.to_string()))
}

/// [`scrub_text`] for an error. A [`ChatError`] keeps its type, and what the
/// retry and compaction decisions read off its text is settled first, since a
/// secret can be part of those words. Any other error that holds a secret is
/// flattened to one message, its chain of causes lost.
pub(crate) fn scrub_error(base_url: &str, mut error: anyhow::Error) -> anyhow::Error {
    if error.downcast_ref::<ChatError>().is_none() {
        let text = format!("{error:#}");
        let clean = scrub_text(base_url, text.clone());
        return if clean == text {
            error
        } else {
            anyhow::Error::msg(clean)
        };
    }
    let overflow = is_context_overflow(&error);
    let param = unsupported_param(&error);
    let wait = retry_after_hint(&error);
    let Some(chat) = error.downcast_mut::<ChatError>() else {
        return error;
    };
    let clean = scrub_text(base_url, chat.message.clone());
    if clean == chat.message {
        return error;
    }
    chat.message = clean;
    if overflow {
        chat.kind = ChatErrorKind::Overflow;
    }
    chat.retry_after = chat.retry_after.or(wait);
    // The one decision with no field of its own: say it again where the
    // redaction took it out.
    if let Some(param) = param
        && unsupported_param(&error) != Some(param)
        && let Some(chat) = error.downcast_mut::<ChatError>()
    {
        chat.message
            .push_str(&format!(" (unsupported parameter: {})", param.as_str()));
    }
    error
}

/// [`scrub_error`] for an error whose text is then cut: scrubbed whole, so that
/// a cut never leaves the first part of a secret behind.
pub(crate) fn scrub_then_cut(
    base_url: &str,
    error: ChatError,
    cut: impl FnOnce(&str) -> String,
) -> anyhow::Error {
    let mut error = scrub_error(base_url, anyhow::Error::new(error));
    if let Some(chat) = error.downcast_mut::<ChatError>() {
        chat.message = cut(&chat.message);
    }
    error
}

#[cfg(test)]
mod tests;
