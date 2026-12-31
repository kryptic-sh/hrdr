use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{
    Duration,
    Instant,
};

use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::{
    broadcast,
    watch,
};
use tokio::time::{
    interval,
    timeout,
};

use super::config::HUB_BUILD_VERSION_HEADER;
use super::http_util::{
    HttpAccessLog,
    send_json_error,
};
use super::lifecycle::wait_for_shutdown;
use super::state::{
    HubServerMetricCounters,
    HubServerState,
};
use super::store::StoredHubEvent;
use crate::hub::protocol::{
    HubStreamControl,
    HubStreamCursor,
};

/// Interval between SSE keepalive comments (`: keepalive\n\n`).
pub const HUB_SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// Maximum time a single SSE write/flush may block before the stream is closed.
const HUB_SSE_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct StreamCatchUp {
    stream_epoch: String,
    pub(super) control: Option<HubStreamControl>,
    pub(super) events: Vec<Arc<StoredHubEvent>>,
    pub(super) last_seq: Option<u64>,
}

/// Plan what an SSE subscriber missing everything after `cursor` should
/// receive from `replay` under `stream_epoch`.
pub(super) fn plan_stream_catch_up(
    stream_epoch: &str,
    replay: &VecDeque<Arc<StoredHubEvent>>,
    cursor: Option<&HubStreamCursor>,
) -> StreamCatchUp {
    let oldest_seq = replay.front().map(|stored| stored.first_seq());
    let latest_seq = replay.back().map(|stored| stored.envelope.seq);
    let Some(cursor) = cursor else {
        return StreamCatchUp {
            stream_epoch: stream_epoch.to_string(),
            control: None,
            events: replay.iter().cloned().collect(),
            last_seq: latest_seq,
        };
    };
    if cursor.stream_epoch != stream_epoch || cursor.seq > latest_seq.unwrap_or(0) {
        return StreamCatchUp {
            stream_epoch: stream_epoch.to_string(),
            control: Some(HubStreamControl::Reset {
                stream_epoch: stream_epoch.to_string(),
                oldest_seq,
                latest_seq,
            }),
            events: replay.iter().cloned().collect(),
            last_seq: latest_seq,
        };
    }
    let control = match oldest_seq {
        Some(oldest) if cursor.seq + 1 < oldest => Some(HubStreamControl::Gap {
            stream_epoch: stream_epoch.to_string(),
            from_seq: cursor.seq + 1,
            to_seq: oldest - 1,
            oldest_seq,
            latest_seq,
        }),
        _ => None,
    };
    let events: Vec<Arc<StoredHubEvent>> = replay
        .iter()
        .filter_map(|stored| stored.after(cursor.seq))
        .collect();
    let last_seq = events
        .last()
        .map(|stored| stored.envelope.seq)
        .or(Some(cursor.seq));
    StreamCatchUp {
        stream_epoch: stream_epoch.to_string(),
        control,
        events,
        last_seq,
    }
}

/// Shared catch-up path for a live subscriber whose cursor is `last_sent_seq`
/// under `stream_epoch`: reads the replay ring and reports retained missing
/// events, an evicted-prefix `Gap`, or a `Reset` when the epoch changed.
pub(super) fn catch_up_from_state(
    state: &HubServerState,
    hub_session_id: &str,
    stream_epoch: &str,
    last_sent_seq: Option<u64>,
) -> Option<StreamCatchUp> {
    let sessions = state.sessions.lock().unwrap();
    let record = sessions.get(hub_session_id)?;
    let cursor = HubStreamCursor {
        stream_epoch: stream_epoch.to_string(),
        seq: last_sent_seq.unwrap_or(0),
    };
    Some(plan_stream_catch_up(
        &record.stream_epoch,
        &record.replay,
        Some(&cursor),
    ))
}

pub(super) async fn serve_sse_stream(
    stream: &mut TcpStream,
    access: &mut HttpAccessLog,
    state: &HubServerState,
    hub_session_id: &str,
    last_event_id: Option<&str>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    let cursor = last_event_id.and_then(HubStreamCursor::parse);
    // Subscribe BEFORE snapshotting the replay ring buffer so no live event is
    // missed in the gap between replay and broadcast streaming.
    let snapshot = {
        let sessions = state.sessions.lock().unwrap();
        sessions.get(hub_session_id).map(|record| {
            let rx = record.events_tx.subscribe();
            let catch_up =
                plan_stream_catch_up(&record.stream_epoch, &record.replay, cursor.as_ref());
            (catch_up, rx)
        })
    };
    let Some((catch_up, mut events_rx)) = snapshot else {
        send_json_error(
            stream,
            access,
            &state.build_version,
            404,
            "Not Found",
            "session not found",
        )
        .await?;
        return Ok(());
    };

    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\nX-Accel-Buffering: no\r\n{HUB_BUILD_VERSION_HEADER}: {build_version}\r\n\r\n",
        build_version = state.build_version,
    );
    access.set_status(200);
    sse_write_all(stream, head.as_bytes()).await?;

    let started = Instant::now();
    tracing::info!(hub_session_id = %hub_session_id, "hub sse stream opened");
    let result: io::Result<()> = async {
        let mut last_epoch = String::new();
        let mut last_sent_seq = None;
        apply_stream_catch_up(
            stream,
            &mut last_epoch,
            &mut last_sent_seq,
            catch_up,
            &state.metrics,
        )
        .await?;

        let mut keepalive = interval(HUB_SSE_KEEPALIVE_INTERVAL);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Skip immediate first tick.
        keepalive.tick().await;

        loop {
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown_rx) => break,
                _ = keepalive.tick() => {
                    sse_write_all(stream, b": keepalive\n\n").await?;
                }
                received = events_rx.recv() => match received {
                    Ok(stored) => {
                        let env = &stored.envelope;
                        let next_seq = last_sent_seq.map_or(1, |seq| seq.saturating_add(1));
                        if env.stream_epoch == last_epoch && env.seq < next_seq {
                            continue;
                        }
                        if env.stream_epoch != last_epoch || env.seq > next_seq {
                            match catch_up_from_state(state, hub_session_id, &last_epoch, last_sent_seq) {
                                Some(plan) => {
                                    apply_stream_catch_up(
                                        stream,
                                        &mut last_epoch,
                                        &mut last_sent_seq,
                                        plan,
                                        &state.metrics,
                                    )
                                    .await?;
                                }
                                None => break,
                            }
                            continue;
                        }
                        write_sse_event(stream, &stored).await?;
                        last_sent_seq = Some(env.seq);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        match catch_up_from_state(state, hub_session_id, &last_epoch, last_sent_seq) {
                            Some(plan) => {
                                apply_stream_catch_up(
                                    stream,
                                    &mut last_epoch,
                                    &mut last_sent_seq,
                                    plan,
                                    &state.metrics,
                                )
                                .await?;
                            }
                            None => break,
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
        Ok(())
    }
    .await;
    tracing::info!(
        hub_session_id = %hub_session_id,
        duration_ms = started.elapsed().as_millis() as u64,
        "hub sse stream closed"
    );
    result
}

async fn apply_stream_catch_up(
    stream: &mut TcpStream,
    last_epoch: &mut String,
    last_sent_seq: &mut Option<u64>,
    plan: StreamCatchUp,
    metrics: &HubServerMetricCounters,
) -> io::Result<()> {
    *last_epoch = plan.stream_epoch;
    *last_sent_seq = plan.last_seq;
    if let Some(control) = &plan.control {
        write_sse_control(stream, control).await?;
        match control {
            HubStreamControl::Gap { .. } => {
                metrics.sse_gap_notices.fetch_add(1, Ordering::Relaxed);
            }
            HubStreamControl::Reset { .. } => {
                metrics.sse_reset_notices.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    for stored in &plan.events {
        write_sse_event(stream, stored).await?;
    }
    Ok(())
}

async fn sse_write_all(stream: &mut TcpStream, bytes: &[u8]) -> io::Result<()> {
    timeout(HUB_SSE_WRITE_TIMEOUT, async {
        stream.write_all(bytes).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out writing SSE stream"))?
}

async fn write_sse_event(stream: &mut TcpStream, stored: &StoredHubEvent) -> io::Result<()> {
    let env = &stored.envelope;
    let cursor = HubStreamCursor {
        stream_epoch: env.stream_epoch.clone(),
        seq: env.seq,
    }
    .encode();
    let frame = format!("id: {cursor}\nevent: message\ndata: {}\n\n", stored.json);
    sse_write_all(stream, frame.as_bytes()).await
}

async fn write_sse_control(stream: &mut TcpStream, control: &HubStreamControl) -> io::Result<()> {
    let data = serde_json::to_string(control)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let frame = format!("event: hrdr-control\ndata: {data}\n\n");
    sse_write_all(stream, frame.as_bytes()).await
}
