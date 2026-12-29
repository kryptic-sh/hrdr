//! Peer sender identity carried by the transcript record.

use serde::{
    Deserialize,
    Serialize,
};

use crate::Harness;

/// Sender metadata supplied by the peer delivery boundary, not by the message body.
/// This is provenance, not authentication; a transport must establish the sender.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerIdentity {
    pub session_id: String,
    pub session_name: String,
    pub cwd: String,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<Harness>,
}
