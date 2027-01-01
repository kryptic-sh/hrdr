//! Tests of the hub client, by what they cover; the shared fixtures live here.

use tokio::net::TcpListener;

use super::*;
use crate::hub::protocol::{
    HUB_EVENT_TEXT_MAX_BYTES,
    HubCapabilities,
    HubRunState,
    SignedHubCommand,
    noise_accept_node,
};

mod address;
mod children;
mod connection;
mod outbox;
mod registration;

/// Bound on every wait here that should only expire on a real hang. The
/// effective bounds are tighter and owned by the client: a stalled
/// handshake fails after `HUB_IO_DEADLINE`, so a state the server holds
/// for the test lasts that long past its backoff, and a server read that
/// expects frames in strict order sees a heartbeat after
/// `HUB_HEARTBEAT_INTERVAL`.
const HANG_TIMEOUT: Duration = Duration::from_secs(30);

async fn wait_until_connected(handle: &HubClientHandle) {
    timeout(HANG_TIMEOUT, async {
        loop {
            if handle.status() == HubConnectionStatus::Connected {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("hub client should connect");
}

fn sample_registration(session_id: &str) -> HubSessionRegistration {
    HubSessionRegistration {
        session_id: session_id.to_string(),
        session_name: "demo".to_string(),
        machine: "workstation".to_string(),
        cwd: "/tmp/demo".to_string(),
        provider: "openai".to_string(),
        model: "gpt-5".to_string(),
        run_state: HubRunState::Idle,
        capabilities: HubCapabilities::default(),
    }
}

async fn accept_registration(stream: &mut crate::hub::protocol::HubNoiseStream) {
    stream
        .write_frame(&HubFrame::RegisterAccepted, HANG_TIMEOUT)
        .await
        .unwrap();
}

async fn expect_child_sync_complete(stream: &mut crate::hub::protocol::HubNoiseStream) {
    let frame = stream.read_frame(HANG_TIMEOUT).await.unwrap();
    assert_eq!(frame, HubFrame::ChildSyncComplete);
}

/// Decode the frame the outbox stores for one queued event.
fn queued_upload(pending: &PendingHubEvent) -> HubEventUpload {
    match serde_json::from_slice::<HubFrame>(&pending.frame).expect("decode stored frame") {
        HubFrame::Event(upload) => upload,
        other => panic!("expected Event frame, got {other:?}"),
    }
}
