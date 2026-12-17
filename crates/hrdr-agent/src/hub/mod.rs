//! Remote-control hub wire protocol and outbound Noise IK client.

pub mod client;
pub mod protocol;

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
