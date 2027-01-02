//! `session_wait`: a bounded, cancellable long-poll over a session's host event
//! log, with optional MCP progress notifications while it waits.

use std::sync::Arc;
use std::time::Duration;

use hrdr_agent::session_host::TurnOutcome;
use hrdr_agent::{
    EventCursor,
    SessionEvent,
    SessionEventBody,
    SessionSnapshot,
    WaitOutcome,
};
use hrdr_tools::mcp::protocol::{
    METHOD_PROGRESS,
    ProgressParams,
};
use serde_json::{
    Value,
    json,
};

use super::ServerState;
use super::json as json_out;
use super::sessions::session_error_text;
use super::tools::WaitArgs;

/// Default `session_wait` timeout in milliseconds.
const WAIT_DEFAULT_MS: u64 = 20_000;
/// Hard cap on `session_wait`'s timeout in milliseconds.
const WAIT_MAX_MS: u64 = 30_000;
/// Target maximum serialized size of one `session_wait` page, in bytes.
const WAIT_PAGE_MAX_BYTES: usize = 16 * 1024;
/// How often a `session_wait` with a progress token emits a progress heartbeat.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(10);

enum WaitTurn {
    Progress,
    Cancelled,
    Waited(Box<Result<WaitOutcome, hrdr_agent::SessionError>>),
}

pub(crate) async fn session_wait(
    state: &Arc<ServerState>,
    args: WaitArgs,
    progress_token: Option<Value>,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<String, String> {
    let target = super::sessions::session_for(state, &args.session_id)?;
    let from = match args.after_cursor {
        Some(cursor) => EventCursor::new(cursor),
        None => {
            target
                .snapshot()
                .await
                .map_err(session_error_text)?
                .event_head
        }
    };
    let timeout_ms = args.timeout_ms.unwrap_or(WAIT_DEFAULT_MS).min(WAIT_MAX_MS);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut cursor = from;
    // Events the host log dropped before this call read them, over every page
    // it went through.
    let mut missed = 0_u64;
    let mut cancel = cancel;
    let mut progress_value = 0.0_f64;
    let mut next_progress = progress_token.as_ref().map(|_| tokio::time::Instant::now());

    loop {
        if let (Some(token), Some(next)) = (&progress_token, next_progress)
            && tokio::time::Instant::now() >= next
        {
            progress_value += 1.0;
            send_progress(state, token, progress_value).await;
            next_progress = Some(tokio::time::Instant::now() + PROGRESS_INTERVAL);
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let cancelled = async {
            match &mut cancel {
                Some(rx) => {
                    if *rx.borrow() {
                        true
                    } else {
                        let _ = rx.changed().await;
                        true
                    }
                }
                None => std::future::pending::<bool>().await,
            }
        };
        let progress_tick = async {
            match (progress_token.is_some(), next_progress) {
                (true, Some(at)) => {
                    tokio::time::sleep_until(at).await;
                    true
                }
                _ => std::future::pending::<bool>().await,
            }
        };
        tokio::pin!(cancelled);
        tokio::pin!(progress_tick);

        let turn = tokio::select! {
            biased;
            _ = &mut cancelled => WaitTurn::Cancelled,
            _ = &mut progress_tick => WaitTurn::Progress,
            result = target.wait(cursor, remaining) => WaitTurn::Waited(Box::new(result)),
        };
        match turn {
            WaitTurn::Progress => continue,
            WaitTurn::Cancelled => {
                if let Ok(page) = target.wait(cursor, Duration::ZERO).await {
                    missed += page.missed_events;
                    let records = collect_records(page.events);
                    if !records.is_empty() || page.turn_ended.is_some() {
                        let text = with_missed(
                            build_page(
                                &records,
                                page.next.get(),
                                page.has_more,
                                false,
                                page.turn_ended.as_ref(),
                                &page.snapshot,
                            ),
                            missed,
                        )
                        .to_string();
                        return Ok(text);
                    }
                    return Ok(with_missed(
                        page_json(
                            &[],
                            page.next.get(),
                            page.has_more,
                            false,
                            None,
                            &page.snapshot,
                        ),
                        missed,
                    )
                    .to_string());
                }
                let snapshot = target.snapshot().await.map_err(session_error_text)?;
                return Ok(with_missed(
                    page_json(&[], cursor.get(), false, false, None, &snapshot),
                    missed,
                )
                .to_string());
            }
            WaitTurn::Waited(result) => {
                let page = match *result {
                    Ok(page) => page,
                    Err(hrdr_agent::SessionError::Closed) => {
                        let snapshot = match target.snapshot().await {
                            Ok(snapshot) => snapshot,
                            Err(error) => return Err(session_error_text(error)),
                        };
                        return Ok(with_missed(
                            page_json(&[], cursor.get(), false, false, None, &snapshot),
                            missed,
                        )
                        .to_string());
                    }
                    Err(error) => return Err(session_error_text(error)),
                };
                missed += page.missed_events;
                if page.timed_out {
                    return Ok(with_missed(
                        page_json(
                            &[],
                            page.next.get(),
                            page.has_more,
                            true,
                            page.turn_ended.as_ref(),
                            &page.snapshot,
                        ),
                        missed,
                    )
                    .to_string());
                }
                let WaitOutcome {
                    events,
                    next,
                    snapshot,
                    turn_ended,
                    timed_out,
                    has_more,
                    missed_events: _,
                } = page;
                let records = collect_records(events);
                if records.is_empty() && turn_ended.is_none() {
                    // Only live (non-record) events landed; advance and keep
                    // waiting inside the same bounded timeout.
                    cursor = next;
                    if tokio::time::Instant::now() >= deadline {
                        return Ok(with_missed(
                            page_json(&[], cursor.get(), has_more, true, None, &snapshot),
                            missed,
                        )
                        .to_string());
                    }
                    continue;
                }
                return Ok(with_missed(
                    build_page(
                        &records,
                        next.get(),
                        has_more,
                        timed_out,
                        turn_ended.as_ref(),
                        &snapshot,
                    ),
                    missed,
                )
                .to_string());
            }
        }
    }
}

/// Add `missed_events` to a wait page, when the host log dropped any.
fn with_missed(mut page: Value, missed: u64) -> Value {
    if missed > 0 {
        page["missed_events"] = missed.into();
    }
    page
}

fn collect_records(events: Vec<SessionEvent>) -> Vec<(u64, Value)> {
    events
        .into_iter()
        .filter_map(|event| match event.body {
            SessionEventBody::Record { agent, record } => {
                let cursor = event.cursor.get();
                let agent = serde_json::to_value(&agent).unwrap_or(Value::Null);
                let record = serde_json::to_value(&record).unwrap_or(Value::Null);
                Some((
                    cursor,
                    json!({ "cursor": cursor, "agent": agent, "record": record }),
                ))
            }
            _ => None,
        })
        .collect()
}

fn build_page(
    records: &[(u64, Value)],
    page_next: u64,
    page_has_more: bool,
    timed_out: bool,
    turn_ended: Option<&TurnOutcome>,
    snapshot: &SessionSnapshot,
) -> Value {
    if records.is_empty() {
        return page_json(
            &[],
            page_next,
            page_has_more,
            timed_out,
            turn_ended,
            snapshot,
        );
    }
    let total = records.len();
    let mut kept: Vec<Value> = Vec::new();
    for (index, (cursor, value)) in records.iter().enumerate() {
        kept.push(value.clone());
        let last_cursor = *cursor;
        let too_big = serde_json::to_string(&page_json(
            &kept,
            last_cursor,
            true,
            timed_out,
            turn_ended,
            snapshot,
        ))
        .map(|text| text.len())
        .unwrap_or(usize::MAX)
            > WAIT_PAGE_MAX_BYTES;
        if !too_big {
            continue;
        }
        if kept.len() > 1 {
            kept.pop();
            break;
        }
        if index + 1 < total {
            break;
        }
    }
    let last_kept = records[kept.len().saturating_sub(1)].0;
    let complete = kept.len() == total;
    let (next_cursor, has_more) = if !complete {
        (last_kept, true)
    } else {
        (page_next, page_has_more)
    };
    // A page that stopped before the host page's end has not reached its
    // `TurnEnded` yet; report it on the page that actually carries it.
    let reported_turn_end = if complete { turn_ended } else { None };
    page_json(
        &kept,
        next_cursor,
        has_more,
        timed_out,
        reported_turn_end,
        snapshot,
    )
}

fn page_json(
    events: &[Value],
    next_cursor: u64,
    has_more: bool,
    timed_out: bool,
    turn_ended: Option<&TurnOutcome>,
    snapshot: &SessionSnapshot,
) -> Value {
    json!({
        "events": events,
        "next_cursor": next_cursor,
        "has_more": has_more,
        "timed_out": timed_out,
        "turn_ended": turn_ended.map(json_out::outcome_json),
        "snapshot": json_out::snapshot_json(snapshot),
    })
}

async fn send_progress(state: &Arc<ServerState>, token: &Value, progress: f64) {
    let params = serde_json::to_value(ProgressParams {
        progress_token: token.clone(),
        progress,
        total: None,
        message: Some("waiting for session events".to_string()),
    })
    .unwrap_or(Value::Null);
    let notification = json!({
        "jsonrpc": "2.0",
        "method": METHOD_PROGRESS,
        "params": params,
    });
    let _ = state.send(&notification).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_page_names_missed_events_only_when_there_are_some() {
        assert_eq!(with_missed(json!({}), 3), json!({ "missed_events": 3 }));
        assert_eq!(with_missed(json!({}), 0), json!({}));
    }
}
