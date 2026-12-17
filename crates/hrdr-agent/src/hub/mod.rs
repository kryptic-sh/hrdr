//! Remote-control hub wire protocol, outbound Noise IK client, and central hub server.

pub mod client;
pub mod protocol;
pub mod server;

pub use client::{
    HUB_HEARTBEAT_INTERVAL, HUB_IO_DEADLINE, HUB_RECONNECT_INITIAL_DELAY, HUB_RECONNECT_MAX_DELAY,
    HUB_REPLAY_CAPACITY, HubClient, HubClientConfig, HubClientHandle, HubConnectionStatus,
    VerifiedHubCommand,
};
pub use protocol::{
    HUB_FRAME_MAX_BYTES, HUB_PROTOCOL_VERSION, HubCapabilities, HubCommand, HubCommandError,
    HubEvent, HubEventEnvelope, HubFrame, HubNoiseReader, HubNoiseStream, HubNoiseWriter,
    HubRunState, HubSessionRegistration, SignedHubCommand, noise_accept_node, noise_connect_to_hub,
    read_hub_frame, write_hub_frame,
};
pub use server::{
    DEFAULT_HUB_HTTP_LISTEN_ADDR, DEFAULT_HUB_LISTEN_ADDR, HUB_BROADCAST_CAPACITY,
    HUB_COMMAND_ACK_TIMEOUT, HUB_MAX_OFFLINE_SESSIONS, HUB_SERVER_REPLAY_CAPACITY,
    HUB_SSE_KEEPALIVE_INTERVAL, HubCommandAckResponse, HubHttpAuth, HubServer, HubServerConfig,
    HubServerHandle, HubSessionSummary, generate_hub_bearer_token, parse_node_allow_entry,
};
