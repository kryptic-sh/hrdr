//! Frontend-facing transcript helpers layered on the shared model.
//!
//! The transcript data model — [`Entry`], [`EntryKind`], the constructors, the
//! search/count/export queries, and tool-display classification — now lives in
//! [`hrdr_agent`] so both the main and sub-agent recording paths share it. This
//! module re-exports those items (so existing `crate::` paths keep resolving)
//! and keeps the `/find` state machine and the short form of a provider error
//! (`error_display_text`).

pub use hrdr_agent::{
    AgentRef,
    DisplayEntry,
    Entry,
    EntryKey,
    EntryKind,
    Event,
    EventBody,
    SubagentId,
    ToolBody,
    ToolDisplay,
    apply_event,
    extract_shell_command,
    find_hits,
    settle_restored_entries,
    settle_restored_entries_with_reason,
    time_from_system,
    time_from_unix,
    time_from_unix_ms,
    tool_display,
    transcript_to_text,
};

use std::borrow::Cow;

use hrdr_agent::CHAT_ENDPOINT_PHRASE;

/// The text to *draw* for a stored error entry whose body ends in a provider
/// JSON response: everything before the JSON — minus the "chat endpoint
/// returned" phrasing ([`CHAT_ENDPOINT_PHRASE`]) — then the JSON's own
/// message, then whatever trailed the JSON (a `(retry-after: …)` suffix). The
/// stored entry keeps its full text; `/verbose` draws that instead.
///
/// The message is read from `error.message` or a top-level `message`. Text
/// without a parseable JSON object carrying one comes back unchanged, so a
/// non-JSON failure body is drawn exactly as stored — as does text that merely
/// quotes a JSON object in the middle: only a JSON that runs to the end, or
/// ends with the retry suffix, is shortened.
pub fn error_display_text(text: &str) -> Cow<'_, str> {
    let Some(open) = text.find('{') else {
        return Cow::Borrowed(text);
    };
    // The stream parses the first value and reports how many bytes it took —
    // `Deserializer` itself exposes no such position.
    let mut stream =
        serde_json::Deserializer::from_str(&text[open..]).into_iter::<serde_json::Value>();
    let Some(Ok(value)) = stream.next() else {
        return Cow::Borrowed(text);
    };
    let Some(message) = value
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.get("message").and_then(serde_json::Value::as_str))
    else {
        return Cow::Borrowed(text);
    };
    // An empty message adds nothing, and rebuilding would drop the status
    // phrase for it — leave the stored text alone.
    if message.is_empty() {
        return Cow::Borrowed(text);
    }
    // Trimmed, so the check and the rebuilt text agree whether or not the
    // parser stopped before the space that follows the JSON.
    let tail = text[open + stream.byte_offset()..].trim_start();
    if !tail.is_empty() && !is_retry_suffix(tail) {
        return Cow::Borrowed(text);
    }
    let mut head = text[..open].to_string();
    if let Some(at) = head.find(CHAT_ENDPOINT_PHRASE) {
        head.replace_range(at..at + CHAT_ENDPOINT_PHRASE.len(), "");
    }
    let suffix = if tail.is_empty() {
        String::new()
    } else {
        format!(" {tail}")
    };
    Cow::Owned(format!("{head}{message}{suffix}"))
}

/// Whether `tail` is the client's own `(retry-after: Ns)` suffix — the only
/// trailing text a provider body's JSON is followed by
/// (`retry_after_suffix_from` in `hrdr-llm` formats it).
fn is_retry_suffix(tail: &str) -> bool {
    let Some(inner) = tail
        .strip_prefix("(retry-after: ")
        .and_then(|t| t.strip_suffix(')'))
        .and_then(|t| t.strip_suffix('s'))
    else {
        return false;
    };
    !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit())
}

/// What a `/find`, `/next`, or `/prev` resolved to: a status line to show, or
/// a jump to message #`msg` (and its status line). The frontends only differ
/// in how they scroll.
#[derive(Debug, PartialEq, Eq)]
pub enum FindAction {
    /// Show this status line; nothing to scroll to.
    Info(String),
    /// Scroll message #`msg` into view and show `line`.
    Jump { msg: usize, line: String },
}

/// The `/find` / `/next` / `/prev` state machine: active query + last-visited
/// message number. A frontend holds one and routes the returned [`FindAction`]
/// to its scroll primitive.
#[derive(Debug, Default, Clone)]
pub struct FindState {
    /// The active query, if a search is live (also drives match highlighting).
    pub query: Option<String>,
    /// Message number of the last-visited match (0 = none yet).
    pub pos: usize,
}

impl FindState {
    /// `/find <text>` — start/restart a search and jump to the first match;
    /// no arg re-cycles the active query; `clear`/`off`/`discard` drops it.
    /// `hits(query)` returns the matching message numbers, ascending.
    pub fn find(&mut self, arg: &str, hits: impl FnOnce(&str) -> Vec<usize>) -> FindAction {
        if matches!(
            arg.trim().to_ascii_lowercase().as_str(),
            "clear" | "off" | "discard"
        ) {
            return if self.query.take().is_some() {
                self.pos = 0;
                FindAction::Info("search cleared".to_string())
            } else {
                FindAction::Info("no active search".to_string())
            };
        }
        let arg = arg.trim();
        if arg.is_empty() {
            if self.query.is_none() {
                return FindAction::Info("usage: /find <text>".to_string());
            }
        } else {
            // A new query restarts cycling from the top.
            if self.query.as_deref() != Some(arg) {
                self.pos = 0;
            }
            self.query = Some(arg.to_string());
        }
        self.cycle(true, hits)
    }

    /// `/next` / `/prev` — advance to the next (`forward`) or previous match
    /// of the active query, wrapping around.
    pub fn cycle(&mut self, forward: bool, hits: impl FnOnce(&str) -> Vec<usize>) -> FindAction {
        let Some(query) = self.query.clone() else {
            return FindAction::Info("no active search — /find <text>".to_string());
        };
        let hits = hits(&query);
        if hits.is_empty() {
            return FindAction::Info(format!("no match for {query:?}"));
        }
        let target = if forward {
            hits.iter()
                .copied()
                .find(|&n| n > self.pos)
                .unwrap_or(hits[0])
        } else {
            hits.iter()
                .rev()
                .copied()
                .find(|&n| n < self.pos)
                .unwrap_or(*hits.last().unwrap())
        };
        let idx = hits.iter().position(|&n| n == target).unwrap_or(0) + 1;
        self.pos = target;
        FindAction::Jump {
            msg: target,
            line: format!(
                "match {idx}/{} for {query:?} → message #{target}",
                hits.len()
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The provider's own failure shapes, as `TurnOutcome.error` stores them:
    /// status phrase, raw JSON body, sometimes a retry suffix.
    #[test]
    fn a_400_body_draws_its_message_instead_of_the_json() {
        let stored = "chat endpoint returned 400 Bad Request: \
            {\"error\":{\"message\":\"This model's maximum context length is 8192 tokens\",\
            \"type\":\"invalid_request_error\"}}";
        assert_eq!(
            error_display_text(stored),
            "400 Bad Request: This model's maximum context length is 8192 tokens"
        );
    }

    #[test]
    fn a_401_body_draws_the_status_and_the_key_message() {
        let stored = "chat endpoint returned 401 Unauthorized: \
            {\"error\":{\"message\":\"Incorrect API key provided\",\
            \"type\":\"invalid_request_error\",\"code\":\"invalid_api_key\"}}";
        assert_eq!(
            error_display_text(stored),
            "401 Unauthorized: Incorrect API key provided"
        );
    }

    #[test]
    fn a_429_body_keeps_its_retry_suffix_after_the_json() {
        let stored = "chat endpoint returned 429 Too Many Requests: \
            {\"error\":{\"message\":\"Rate limit exceeded\"}} (retry-after: 30s)";
        assert_eq!(
            error_display_text(stored),
            "429 Too Many Requests: Rate limit exceeded (retry-after: 30s)"
        );
    }

    #[test]
    fn a_body_that_is_not_json_is_drawn_as_stored() {
        let stored = "chat endpoint returned 502 Bad Gateway: \
            <html><body>upstream down</body></html>";
        assert_eq!(error_display_text(stored), stored);
    }

    #[test]
    fn json_without_a_message_is_drawn_as_stored() {
        let stored = "chat endpoint returned 500 Internal Server Error: {\"error\":{\"type\":\"server_error\"}}";
        assert_eq!(error_display_text(stored), stored);
    }

    #[test]
    fn a_message_with_line_breaks_keeps_them() {
        let stored = "chat endpoint returned 400 Bad Request: \
            {\"error\":{\"message\":\"first line\\nsecond line\"}}";
        assert_eq!(
            error_display_text(stored),
            "400 Bad Request: first line\nsecond line"
        );
    }

    #[test]
    fn a_top_level_message_is_read_too() {
        let stored = "chat endpoint returned 529 : {\"message\":\"overloaded, retry later\"}";
        assert_eq!(error_display_text(stored), "529 : overloaded, retry later");
    }

    #[test]
    fn json_quoted_in_the_middle_is_drawn_whole() {
        // The JSON parses and carries a message, but it is not the tail of
        // the text — only a JSON that runs to the end may be shortened.
        let stored = "payload {\"message\":\"inner\"} was rejected before the request left";
        assert_eq!(error_display_text(stored), stored);
    }

    /// An empty message says nothing the stored text does not already say,
    /// and rebuilding around it would drop the status phrase.
    #[test]
    fn an_empty_message_leaves_the_text_as_is() {
        let stored = "chat endpoint returned 500 Internal Server Error: {\"message\":\"\"}";
        assert_eq!(error_display_text(stored), stored);
    }

    /// A tail shaped like the client's retry suffix but not carrying seconds
    /// is not one: the text is left exactly as stored, not shortened around it.
    #[test]
    fn a_non_numeric_retry_after_tail_leaves_the_text_as_it_is() {
        let stored = "chat endpoint returned 429 Too Many Requests: \
            {\"error\":{\"message\":\"Rate limit exceeded\"}} (retry-after: soon)";
        assert_eq!(error_display_text(stored), stored);
    }

    #[test]
    fn find_state_cycles_and_wraps() {
        let hits = |q: &str| if q == "x" { vec![2, 4, 7] } else { vec![] };
        let mut st = FindState::default();
        // No active query yet.
        assert!(matches!(st.cycle(true, hits), FindAction::Info(_)));
        // New query jumps to the first match.
        assert!(matches!(
            st.find("x", hits),
            FindAction::Jump { msg: 2, .. }
        ));
        assert!(matches!(
            st.cycle(true, hits),
            FindAction::Jump { msg: 4, .. }
        ));
        assert!(matches!(
            st.cycle(true, hits),
            FindAction::Jump { msg: 7, .. }
        ));
        // Wraps forward…
        assert!(matches!(
            st.cycle(true, hits),
            FindAction::Jump { msg: 2, .. }
        ));
        // …and backward.
        assert!(matches!(
            st.cycle(false, hits),
            FindAction::Jump { msg: 7, .. }
        ));
        // Bare /find re-cycles the active query.
        assert!(matches!(st.find("", hits), FindAction::Jump { msg: 2, .. }));
        // Repeating the same query keeps cycling from the current position…
        st.pos = 7;
        assert!(matches!(
            st.find("x", hits),
            FindAction::Jump { msg: 2, .. }
        ));
        // …while a changed query restarts from the top (and here finds nothing).
        assert!(matches!(st.find("y", hits), FindAction::Info(l) if l.contains("no match")));
        assert_eq!(st.pos, 0);
        // Clear drops the query; clearing again reports no search.
        st.query = Some("x".to_string());
        assert!(matches!(st.find("clear", hits), FindAction::Info(l) if l == "search cleared"));
        assert!(st.query.is_none() && st.pos == 0);
        assert!(matches!(st.find("off", hits), FindAction::Info(l) if l == "no active search"));
    }
}
