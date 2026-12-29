use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::net::{
    TcpListener,
    TcpStream,
};
use tokio::sync::{
    mpsc,
    oneshot,
    watch,
};
use tokio::time::timeout;

use super::config::{
    HUB_NODE_COMMAND_QUEUE_CAPACITY,
    HUB_NODE_HANDSHAKE_TIMEOUT,
};
use super::lifecycle::{
    AbortTaskOnDrop,
    wait_for_shutdown,
};
use super::state::{
    HubServerState,
    RegisterSessionError,
};
use crate::hub::client::HUB_IO_DEADLINE;
use crate::hub::protocol::{
    HubFrame,
    HubNoiseReader,
    SignedHubCommand,
    noise_accept_node,
    read_hub_frame,
    write_hub_frame,
};
use crate::messaging::identity::fingerprint_from_bytes;

// ---------------------------------------------------------------------------
// Noise IK node listener
// ---------------------------------------------------------------------------

pub(super) async fn node_accept_loop(
    listener: TcpListener,
    state: Arc<HubServerState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => break,
            accepted = listener.accept() => {
                let (stream, _peer) = match accepted {
                    Ok(conn) => conn,
                    Err(err) => {
                        tracing::warn!(listener = "node", error = %err, "hub listener accept failed");
                        continue;
                    }
                };
                let _ = stream.set_nodelay(true);
                let conn_state = Arc::clone(&state);
                let conn_shutdown = shutdown_rx.clone();
                let guard = state.begin_connection();
                tokio::spawn(async move {
                    let _guard = guard;
                    handle_node_connection(stream, conn_state, conn_shutdown).await;
                });
            }
        }
    }
}

pub(super) enum NodeWriterControl {
    Send(HubFrame),
    RejectAndClose {
        reason: String,
        done: oneshot::Sender<()>,
    },
}

/// Duration of silence while draining a rejected node link before closing it.
const HUB_NODE_REJECT_DRAIN_IDLE_TIMEOUT: Duration = Duration::from_millis(100);

/// Maximum time spent draining incoming frames from a rejected node link so
/// the rejection frame is not lost to a TCP reset from unread peer data.
const HUB_NODE_REJECT_DRAIN_MAX_DURATION: Duration = Duration::from_secs(1);

pub(super) async fn handle_node_connection(
    stream: TcpStream,
    state: Arc<HubServerState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let peer = stream.peer_addr().ok();
    let allowed = &state.allowed_node_fingerprints;
    let handshake_result = {
        let handshake = noise_accept_node(
            stream,
            &state.hub_noise_keypair,
            |remote_pk| allowed.contains(&fingerprint_from_bytes(remote_pk)),
            HUB_NODE_HANDSHAKE_TIMEOUT,
        );
        tokio::pin!(handshake);
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => return,
            result = &mut handshake => result,
        }
    };
    let Ok((noise_stream, remote_static)) = handshake_result else {
        tracing::warn!(peer = ?peer, "hub node noise handshake failed");
        return;
    };

    let node_fingerprint = fingerprint_from_bytes(&remote_static);
    let connection_id = state.next_connection_id.fetch_add(1, Ordering::Relaxed);
    tracing::info!(
        connection_id,
        node_fingerprint = %node_fingerprint,
        peer = ?peer,
        "hub node connected"
    );
    let idle_timeout = state.node_idle_timeout;
    let (mut reader, mut writer) = noise_stream.into_split();
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<SignedHubCommand>(HUB_NODE_COMMAND_QUEUE_CAPACITY);
    let (control_tx, mut control_rx) = mpsc::channel::<NodeWriterControl>(4);

    // Dedicated writer task so outbound commands, registration acceptance, and
    // rejections never cancel in-flight reads. A write failure signals the read
    // loop so a dead link breaks promptly instead of waiting for the idle
    // timeout.
    let (writer_failed_tx, mut writer_failed_rx) = oneshot::channel::<()>();
    let mut writer_shutdown = shutdown_rx.clone();
    let writer_guard = AbortTaskOnDrop(Some(tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut writer_shutdown) => break,
                maybe_control = control_rx.recv() => match maybe_control {
                    Some(NodeWriterControl::Send(frame)) => {
                        if write_hub_frame(&mut writer, &frame, HUB_IO_DEADLINE)
                            .await
                            .is_err()
                        {
                            let _ = writer_failed_tx.send(());
                            break;
                        }
                    }
                    Some(NodeWriterControl::RejectAndClose { reason, done }) => {
                        let _ = write_hub_frame(
                            &mut writer,
                            &HubFrame::RegisterRejected { reason },
                            HUB_IO_DEADLINE,
                        )
                        .await;
                        let _ = done.send(());
                        break;
                    }
                    None => break,
                },
                maybe_cmd = cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        break;
                    };
                    if write_hub_frame(&mut writer, &HubFrame::Command(cmd), HUB_IO_DEADLINE)
                        .await
                        .is_err()
                    {
                        let _ = writer_failed_tx.send(());
                        break;
                    }
                }
            }
        }
    })));

    let mut active_session: Option<(String, String)> = None; // (hub_session_id, local_session_id)
    let mut registration_accepted = false;

    loop {
        let frame = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => break,
            _ = &mut writer_failed_rx => break,
            res = read_hub_frame(&mut reader, idle_timeout) => match res {
                Ok(frame) => frame,
                Err(err) => {
                    if err.kind() == io::ErrorKind::TimedOut {
                        state
                            .metrics
                            .node_idle_timeouts
                            .fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(
                            connection_id,
                            hub_session_id = %active_session_trace_id(&active_session),
                            "hub node connection idle timeout"
                        );
                    }
                    break;
                }
            },
        };

        match frame {
            HubFrame::Register(reg) => {
                let local_session_id = reg.session_id.clone();
                let accept_tx = (!registration_accepted).then_some(&control_tx);
                match state.register_session_with_acceptance(
                    reg,
                    &node_fingerprint,
                    connection_id,
                    cmd_tx.clone(),
                    accept_tx,
                ) {
                    Ok(registered_hub_id) => {
                        registration_accepted = true;
                        tracing::info!(
                            connection_id,
                            hub_session_id = %registered_hub_id,
                            local_session_id = %local_session_id,
                            "hub node registration accepted"
                        );
                        if let Some((prev_hub_id, _)) = active_session.as_ref()
                            && prev_hub_id != &registered_hub_id
                        {
                            state.mark_connection_offline(prev_hub_id, connection_id);
                        }
                        active_session = Some((registered_hub_id, local_session_id));
                    }
                    Err(RegisterSessionError::Superseded) => {
                        // An older connection must not reclaim a record owned by
                        // a newer connection; ignore without disturbing the link.
                    }
                    Err(RegisterSessionError::Rejected(reason)) => {
                        tracing::warn!(
                            connection_id,
                            reason = %reason,
                            "hub node registration rejected"
                        );
                        reject_node_registration(&control_tx, reason).await;
                        drain_node_after_rejection(&mut reader).await;
                        break;
                    }
                    Err(RegisterSessionError::WriterClosed) => break,
                }
            }
            HubFrame::Heartbeat {
                session_id,
                run_state,
                ts: _,
            } => {
                if let Some((hub_session_id, local_session_id)) = active_session.as_ref()
                    && local_session_id == &session_id
                {
                    state.record_heartbeat(hub_session_id, run_state, connection_id);
                }
            }
            HubFrame::Event(upload) => {
                if let Some((hub_session_id, local_session_id)) = active_session.as_ref()
                    && local_session_id == &upload.session_id
                {
                    state.record_event(upload, hub_session_id, connection_id);
                }
            }
            HubFrame::ChildRegister(reg) => {
                if let Some((hub_session_id, _)) = active_session.as_ref() {
                    state.register_child(hub_session_id, connection_id, reg);
                }
            }
            HubFrame::ChildRetire { child_id } => {
                if let Some((hub_session_id, _)) = active_session.as_ref() {
                    state.retire_child(hub_session_id, connection_id, &child_id);
                }
            }
            HubFrame::ChildSyncComplete => {
                if let Some((hub_session_id, _)) = active_session.as_ref() {
                    state.complete_child_sync(hub_session_id, connection_id);
                }
            }
            HubFrame::CommandAck {
                request_id,
                ok,
                error,
            } => {
                state.resolve_ack(request_id, ok, error, connection_id);
            }
            HubFrame::Command(_)
            | HubFrame::RegisterAccepted
            | HubFrame::RegisterRejected { .. } => {
                // Nodes do not issue hub control frames; ignore defensively.
            }
        }
    }

    drop(writer_guard);
    if let Some((hub_session_id, _)) = active_session.as_ref() {
        state.mark_connection_offline(hub_session_id, connection_id);
    }
    tracing::info!(
        connection_id,
        node_fingerprint = %node_fingerprint,
        hub_session_id = %active_session_trace_id(&active_session),
        "hub node connection closed"
    );
}

fn active_session_trace_id(active_session: &Option<(String, String)>) -> &str {
    active_session
        .as_ref()
        .map_or("-", |(hub_session_id, _)| hub_session_id.as_str())
}

/// Send a registration rejection frame through the connection writer task and
/// wait for it to be written before the read loop closes the link.
async fn reject_node_registration(control_tx: &mpsc::Sender<NodeWriterControl>, reason: String) {
    let (done_tx, done_rx) = oneshot::channel();
    if control_tx
        .send(NodeWriterControl::RejectAndClose {
            reason,
            done: done_tx,
        })
        .await
        .is_ok()
    {
        let _ = timeout(HUB_IO_DEADLINE, done_rx).await;
    }
}

/// Drain incoming frames from a rejected node before closing its read half so
/// unread peer data cannot turn the close into a TCP reset that discards the
/// already-written `RegisterRejected` frame.
async fn drain_node_after_rejection(reader: &mut HubNoiseReader) {
    let deadline = tokio::time::Instant::now() + HUB_NODE_REJECT_DRAIN_MAX_DURATION;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let wait = (deadline - now).min(HUB_NODE_REJECT_DRAIN_IDLE_TIMEOUT);
        match timeout(wait, read_hub_frame(reader, HUB_IO_DEADLINE)).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
    }
}
