//! Peer sender identity carried by the transcript record.

use serde::{
    Deserialize,
    Serialize,
};

use crate::Harness;
use crate::label::sanitize_display_label;

/// Sender metadata supplied by the peer delivery boundary, not by the message body.
/// This is provenance, not authentication; a transport must establish the sender.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

impl PeerIdentity {
    /// The label a person sees for this peer: its sanitized session name,
    /// falling back to the sanitized session id and then `unknown`, with
    /// `@machine` appended when the sender names one.
    pub fn display_label(&self) -> String {
        let base = sanitize_display_label(&self.session_name);
        let base = if base.is_empty() {
            sanitize_display_label(&self.session_id)
        } else {
            base
        };
        let base = if base.is_empty() {
            "unknown".to_string()
        } else {
            base
        };
        match self.machine.as_deref().map(sanitize_display_label) {
            Some(machine) if !machine.is_empty() => format!("{base}@{machine}"),
            _ => base,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The peer label is the sanitized session name, falling back to the
    /// session id and then `unknown`, with `@machine` when the sender names
    /// one and control characters removed.
    #[test]
    fn peer_display_labels_fall_back_from_name_to_id_and_add_the_machine() {
        let sender = |name: &str, id: &str, machine: Option<&str>| PeerIdentity {
            session_id: id.into(),
            session_name: name.into(),
            cwd: "/repo".into(),
            agent: "main".into(),
            machine: machine.map(str::to_string),
            fingerprint: None,
            harness: None,
        };
        assert_eq!(sender("reviewer", "s1", None).display_label(), "reviewer");
        assert_eq!(
            sender("reviewer", "s1", Some("box")).display_label(),
            "reviewer@box"
        );
        assert_eq!(sender("  ", "session-7", None).display_label(), "session-7");
        assert_eq!(sender("", "", Some("box")).display_label(), "unknown@box");
        assert_eq!(
            sender("bad\u{1b}name", "s1", None).display_label(),
            "badname",
            "control characters are stripped from the label"
        );
        assert_eq!(
            sender("bad\u{1b}box", "s1", Some("mach\nine")).display_label(),
            "badbox@mach",
            "machine sanitizes and takes its first line"
        );
    }
}
