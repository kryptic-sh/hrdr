//! Central remote-control hub server (`hrdr hub`): Noise IK node listener,
//! multi-machine session registry with bounded replay ring buffers, and
//! HTTP/1.1 + SSE client API.

mod auth;
mod config;
mod durable;
mod http;
mod http_util;
mod lifecycle;
mod node;
mod pwa;
mod sse;
mod state;
mod store;
#[cfg(test)]
mod tests;

pub use config::{
    DEFAULT_HUB_BUILD_VERSION,
    DEFAULT_HUB_HTTP_LISTEN_ADDR,
    DEFAULT_HUB_LISTEN_ADDR,
    DEFAULT_HUB_MAX_CONNECTED_SESSIONS,
    DEFAULT_HUB_NODE_IDLE_TIMEOUT,
    DEFAULT_HUB_REPLAY_CAPACITY,
    DEFAULT_HUB_REPLAY_MAX_BYTES,
    DEFAULT_HUB_SHUTDOWN_GRACE,
    HUB_BROADCAST_CAPACITY,
    HUB_BUILD_VERSION_HEADER,
    HUB_CHILD_REPLAY_CAPACITY,
    HUB_CHILD_REPLAY_MAX_BYTES,
    HUB_COMMAND_ACK_TIMEOUT,
    HUB_MAX_OFFLINE_SESSIONS,
    HUB_MAX_PENDING_ACKS,
    HUB_NODE_COMMAND_QUEUE_CAPACITY,
    HubBuildVersion,
    HubHttpAuth,
    HubServerConfig,
    default_hub_state_dir,
    derive_child_hub_session_id,
    derive_hub_session_id,
    generate_hub_bearer_token,
    parse_node_allow_entry,
};
pub use lifecycle::{
    HubServer,
    HubServerHandle,
};
pub use sse::HUB_SSE_KEEPALIVE_INTERVAL;
pub use state::{
    HubCommandAckResponse,
    HubServerMetrics,
    HubSessionSummary,
};
