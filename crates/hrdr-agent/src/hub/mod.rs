//! Remote-control hub wire protocol, outbound Noise IK client, and central hub server.

pub mod client;
pub mod protocol;
pub mod server;

pub use client::{
    HUB_CLIENT_ACK_QUEUE_CAPACITY, HUB_CLIENT_COMMAND_QUEUE_CAPACITY, HUB_HEARTBEAT_INTERVAL,
    HUB_IO_DEADLINE, HUB_RECONNECT_INITIAL_DELAY, HUB_RECONNECT_MAX_DELAY, HUB_REPLAY_CAPACITY,
    HUB_REPLAY_MAX_BYTES, HubClient, HubClientConfig, HubClientHandle, HubClientMetrics,
    HubConnectionStatus, VerifiedHubCommand, parse_hub_host_port, validate_hub_node_addr,
};
pub use protocol::{
    HUB_CHILD_ID_MAX_BYTES, HUB_CHILD_LABEL_MAX_BYTES, HUB_EVENT_MAX_BYTES,
    HUB_EVENT_OPTION_MAX_BYTES, HUB_EVENT_OPTIONS_MAX, HUB_EVENT_SHORT_FIELD_MAX_BYTES,
    HUB_EVENT_TEXT_MAX_BYTES, HUB_FAILED_TURN_NOTE_PREFIX, HUB_FRAME_MAX_BYTES,
    HUB_MAX_CHILDREN_PER_SESSION, HUB_PRODUCER_EPOCH_MAX_BYTES, HUB_PRODUCER_SEQ_MAX,
    HUB_PROTOCOL_VERSION, HUB_REGISTRATION_CWD_MAX_BYTES, HUB_REGISTRATION_MACHINE_MAX_BYTES,
    HUB_REGISTRATION_MODEL_MAX_BYTES, HUB_REGISTRATION_PROVIDER_MAX_BYTES,
    HUB_REGISTRATION_SESSION_ID_MAX_BYTES, HUB_REGISTRATION_SESSION_NAME_MAX_BYTES,
    HubCapabilities, HubChildRegistration, HubCommand, HubCommandError, HubEvent, HubEventEnvelope,
    HubEventUpload, HubFrame, HubNoiseReader, HubNoiseStream, HubNoiseWriter, HubRunState,
    HubSessionRegistration, HubStreamControl, HubStreamCursor, SignedHubCommand, bound_hub_event,
    generate_hub_epoch, is_valid_child_id, is_valid_producer_epoch, noise_accept_node,
    noise_connect_to_hub, read_hub_frame, validate_hub_child_registration,
    validate_hub_event_upload, validate_hub_registration, write_hub_frame,
};
pub use server::{
    DEFAULT_HUB_HTTP_LISTEN_ADDR, DEFAULT_HUB_LISTEN_ADDR, DEFAULT_HUB_MAX_CONNECTED_SESSIONS,
    DEFAULT_HUB_NODE_IDLE_TIMEOUT, DEFAULT_HUB_REPLAY_CAPACITY, DEFAULT_HUB_REPLAY_MAX_BYTES,
    DEFAULT_HUB_SHUTDOWN_GRACE, HUB_BROADCAST_CAPACITY, HUB_CHILD_REPLAY_CAPACITY,
    HUB_CHILD_REPLAY_MAX_BYTES, HUB_COMMAND_ACK_TIMEOUT, HUB_MAX_OFFLINE_SESSIONS,
    HUB_MAX_PENDING_ACKS, HUB_NODE_COMMAND_QUEUE_CAPACITY, HUB_SSE_KEEPALIVE_INTERVAL,
    HubCommandAckResponse, HubHttpAuth, HubServer, HubServerConfig, HubServerHandle,
    HubServerMetrics, HubSessionSummary, derive_child_hub_session_id, generate_hub_bearer_token,
    parse_node_allow_entry,
};
