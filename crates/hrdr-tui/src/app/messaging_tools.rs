//! Session-messaging helpers shared with the TUI. The model-facing tools live
//! in `hrdr-agent`'s role-aware `session_tools` module (one pair for main agents
//! and sub-agents); this module only re-exports what the app and `session_rename`
//! call directly.

pub(crate) use hrdr_agent::{
    MessagingView,
    RemotePeerContext as RemoteMessaging,
    format_send_status,
    resolve_target_optional,
    running,
    send_remote_text,
};
