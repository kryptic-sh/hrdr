//! `session/list`: the sessions this hrdr can see — live and saved — filtered
//! by absolute working directory and paged with an opaque cursor.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::Value;

use super::session::{
    acp_session_id,
    resolve_session_cwd,
};
use super::{
    RpcError,
    ServerState,
};
use crate::SessionSummary;
use crate::acp::{
    SessionInfo,
    SessionListParams,
    SessionListResult,
};

/// How many sessions one `session/list` page carries.
const SESSION_LIST_PAGE_SIZE: usize = 50;

/// Serve one `session/list` request.
pub(super) fn list_sessions(
    state: &ServerState,
    params: SessionListParams,
) -> Result<Value, RpcError> {
    let cwd = match params.cwd.as_deref() {
        Some(raw) => Some(resolve_session_cwd("session/list", raw)?),
        None => None,
    };
    let summaries = state
        .service
        .list(cwd.as_deref())
        .map_err(|error| RpcError::internal(format!("session/list failed: {error}")))?;
    let sessions = summaries
        .iter()
        .map(|summary| session_info(summary, state.unix_style_paths))
        .collect();
    let result = page(sessions, params.cursor.as_deref(), SESSION_LIST_PAGE_SIZE)?;
    serde_json::to_value(result)
        .map_err(|error| RpcError::internal(format!("failed to encode session/list: {error}")))
}

/// One listed session in ACP's `session/list` shape.
fn session_info(summary: &SessionSummary, unix_style_paths: bool) -> SessionInfo {
    SessionInfo {
        session_id: acp_session_id(&summary.cwd, summary.id.as_str()),
        cwd: hrdr_tools::display_path(&summary.cwd, unix_style_paths),
        title: summary.name.clone(),
        updated_at: jiff::Timestamp::from_millisecond(summary.updated_at_ms)
            .ok()
            .map(|stamp| stamp.to_string()),
    }
}

/// The page of `sessions` that `cursor` names, with the cursor for the next one.
fn page(
    sessions: Vec<SessionInfo>,
    cursor: Option<&str>,
    page_size: usize,
) -> Result<SessionListResult, RpcError> {
    let start = match cursor {
        None => 0,
        Some(cursor) => decode_cursor(cursor).ok_or_else(|| {
            RpcError::invalid_params(format!("invalid session/list cursor {cursor:?}"))
        })?,
    };
    let mut rest = sessions.into_iter().skip(start);
    let sessions: Vec<SessionInfo> = rest.by_ref().take(page_size).collect();
    let next = start.saturating_add(sessions.len());
    let more = rest.next().is_some();
    Ok(SessionListResult {
        sessions,
        next_cursor: more.then(|| encode_cursor(next)),
    })
}

/// A `session/list` cursor: the page offset, base64url-encoded so a client
/// treats it as the opaque token ACP asks for rather than an index it builds.
fn encode_cursor(offset: usize) -> String {
    URL_SAFE_NO_PAD.encode(format!("page:{offset}"))
}

fn decode_cursor(cursor: &str) -> Option<usize> {
    let raw = URL_SAFE_NO_PAD.decode(cursor).ok()?;
    let text = String::from_utf8(raw).ok()?;
    text.strip_prefix("page:")?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SessionId;
    use std::path::PathBuf;

    fn info(id: &str, cwd: &str) -> SessionInfo {
        SessionInfo {
            session_id: acp_session_id(&PathBuf::from(cwd), id),
            cwd: cwd.to_string(),
            title: Some(id.to_string()),
            updated_at: None,
        }
    }

    fn ids(result: &SessionListResult) -> Vec<String> {
        result
            .sessions
            .iter()
            .map(|session| session.title.clone().expect("title"))
            .collect()
    }

    #[test]
    fn a_page_carries_the_page_size_and_its_next_cursor() {
        let all = vec![info("a", "/repo"), info("b", "/repo"), info("c", "/repo")];
        let first = page(all.clone(), None, 2).expect("first page");
        assert_eq!(ids(&first), vec!["a", "b"]);
        let cursor = first.next_cursor.clone().expect("a second page exists");

        let second = page(all, Some(&cursor), 2).expect("second page");
        assert_eq!(ids(&second), vec!["c"]);
        assert_eq!(second.next_cursor, None);

        // A page that lands exactly on the end sends no cursor.
        let exact = page(vec![info("a", "/repo"), info("b", "/repo")], None, 2).expect("one page");
        assert_eq!(ids(&exact), vec!["a", "b"]);
        assert_eq!(exact.next_cursor, None);
    }

    #[test]
    fn a_cursor_is_opaque_and_a_malformed_one_is_refused() {
        // The wire token is base64url, never a bare index a client could build.
        let cursor = encode_cursor(2);
        assert_eq!(decode_cursor(&cursor), Some(2));
        assert_ne!(cursor, "2");

        for bad in ["2", "not base64!", "", "cGFnZQ=="] {
            let error = page(vec![info("a", "/repo")], Some(bad), 10)
                .expect_err("a malformed cursor is refused");
            assert_eq!(
                error.code,
                hrdr_tools::mcp::protocol::JSONRPC_INVALID_PARAMS,
                "{bad:?}"
            );
            assert!(error.message.contains("cursor"), "{}", error.message);
        }
    }

    #[test]
    fn a_cursor_past_the_end_lists_nothing_and_stops() {
        let all = vec![info("a", "/repo")];
        let past = encode_cursor(usize::MAX);
        let result = page(all, Some(&past), 10).expect("a past-the-end cursor is not an error");
        assert!(result.sessions.is_empty());
        assert_eq!(result.next_cursor, None);
    }

    #[test]
    fn a_listed_session_carries_its_bound_id_cwd_title_and_time() {
        let summary = SessionSummary {
            id: SessionId::new("sess-1"),
            cwd: PathBuf::from("/repo"),
            name: Some("life".to_string()),
            live: true,
            status: None,
            updated_at_ms: 1_700_000_000_000,
            model: None,
        };
        let listed = session_info(&summary, true);
        assert_eq!(listed.session_id, acp_session_id(&summary.cwd, "sess-1"));
        assert_eq!(
            super::super::session::parse_acp_session_id(&listed.session_id),
            Some((PathBuf::from("/repo"), "sess-1".to_string()))
        );
        assert_eq!(listed.cwd, "/repo");
        assert_eq!(listed.title.as_deref(), Some("life"));
        let updated_at = listed.updated_at.expect("ISO 8601 timestamp");
        assert!(updated_at.starts_with("2023-11-14T"), "{updated_at}");
        assert!(updated_at.ends_with('Z'), "{updated_at}");

        let unnamed = SessionSummary {
            name: None,
            updated_at_ms: 0,
            ..summary
        };
        let listed = session_info(&unnamed, true);
        assert_eq!(listed.title, None);
        assert!(listed.updated_at.is_some(), "epoch is still a timestamp");
    }
}
