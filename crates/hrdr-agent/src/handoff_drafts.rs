//! The sidecar that carries a session's unsent draft and stash across a
//! self-update handoff.
//!
//! Both are the user's words that were never sent, so dropping them loses work
//! they can see on screen. Only text is carried: an attachment has no durable
//! representation here, so a draft or stash entry holding one blocks the handoff
//! instead of being silently emptied.

use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::handoff_queue::{HandoffQueueReadError, read_sidecar_bytes};
use crate::{sanitize_name, session_file_path};

const VERSION: u8 = 1;
/// The most stashed drafts one handoff may carry.
pub const MAX_HANDOFF_DRAFTS: usize = 32;
/// The largest encoded sidecar a handoff may write or read, in bytes.
pub const MAX_HANDOFF_DRAFTS_BYTES: usize = 64 * 1024;

/// One stashed draft in its durable form — text only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffStashDraft {
    pub text: String,
}

/// The unsent composer text and the stash, as the sidecar holds them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffDrafts {
    pub composer: Option<String>,
    pub stash: Vec<HandoffStashDraft>,
}

impl HandoffDrafts {
    pub fn is_empty(&self) -> bool {
        self.composer.is_none() && self.stash.is_empty()
    }
}

/// The strict on-disk schema of `<id>.handoff-drafts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HandoffDraftSidecar {
    version: u8,
    session_id: String,
    operation_id: String,
    drafts: HandoffDrafts,
}

/// The sidecar path beside the session snapshot, next to `<id>.handoff`.
pub fn handoff_drafts_path(cwd: &str, id: &str) -> PathBuf {
    session_file_path(cwd, id).with_file_name(format!("{}.handoff-drafts", sanitize_name(id)))
}

/// Encode the drafts for the sidecar, refusing an empty one and anything over
/// the bounds.
pub fn encode_handoff_drafts(
    session_id: &str,
    operation_id: &str,
    drafts: &HandoffDrafts,
) -> Result<Vec<u8>> {
    ensure!(!drafts.is_empty(), "there is no draft to carry");
    ensure!(
        drafts.stash.len() <= MAX_HANDOFF_DRAFTS,
        "handoff carries {} stashed drafts (max {MAX_HANDOFF_DRAFTS})",
        drafts.stash.len()
    );
    let encoded = serde_json::to_vec(&HandoffDraftSidecar {
        version: VERSION,
        session_id: session_id.to_string(),
        operation_id: operation_id.to_string(),
        drafts: drafts.clone(),
    })?;
    ensure!(
        encoded.len() <= MAX_HANDOFF_DRAFTS_BYTES,
        "handoff draft sidecar is {} bytes (max {MAX_HANDOFF_DRAFTS_BYTES})",
        encoded.len()
    );
    Ok(encoded)
}

/// Decode and validate a draft sidecar against the session and update claiming
/// it.
pub fn decode_handoff_drafts(
    bytes: &[u8],
    session_id: &str,
    operation_id: &str,
) -> Result<HandoffDrafts> {
    ensure!(
        bytes.len() <= MAX_HANDOFF_DRAFTS_BYTES,
        "handoff draft sidecar is {} bytes (max {MAX_HANDOFF_DRAFTS_BYTES})",
        bytes.len()
    );
    let sidecar: HandoffDraftSidecar = serde_json::from_slice(bytes)?;
    ensure!(
        sidecar.version == VERSION,
        "unsupported handoff draft sidecar version"
    );
    ensure!(
        sidecar.session_id == session_id,
        "handoff draft sidecar belongs to another session"
    );
    ensure!(
        sidecar.operation_id == operation_id,
        "handoff draft sidecar belongs to another update"
    );
    ensure!(
        sidecar.drafts.stash.len() <= MAX_HANDOFF_DRAFTS,
        "handoff carries {} stashed drafts (max {MAX_HANDOFF_DRAFTS})",
        sidecar.drafts.stash.len()
    );
    Ok(sidecar.drafts)
}

/// Read the draft sidecar for `session_id`/`operation_id`, if it exists.
pub fn read_handoff_drafts(
    path: &Path,
    session_id: &str,
    operation_id: &str,
) -> Result<Option<HandoffDrafts>, HandoffQueueReadError> {
    let Some(bytes) = read_sidecar_bytes(path, MAX_HANDOFF_DRAFTS_BYTES)? else {
        return Ok(None);
    };
    decode_handoff_drafts(&bytes, session_id, operation_id)
        .map(Some)
        .map_err(HandoffQueueReadError::Invalid)
}

/// Remove the sidecar; an already-absent file is not an error.
pub fn remove_handoff_drafts(path: &Path) -> std::io::Result<()> {
    crate::remove_handoff_queue(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drafts() -> HandoffDrafts {
        HandoffDrafts {
            composer: Some("half a thought".to_string()),
            stash: vec![HandoffStashDraft {
                text: "earlier thought".to_string(),
            }],
        }
    }

    #[test]
    fn drafts_round_trip() {
        let encoded = encode_handoff_drafts("session-1", "op-1", &drafts()).unwrap();
        assert_eq!(
            decode_handoff_drafts(&encoded, "session-1", "op-1").unwrap(),
            drafts()
        );
    }

    #[test]
    fn drafts_refuse_empty_foreign_and_malformed_sidecars() {
        assert!(encode_handoff_drafts("s", "o", &HandoffDrafts::default()).is_err());

        let encoded = encode_handoff_drafts("session-1", "op-1", &drafts()).unwrap();
        assert!(decode_handoff_drafts(&encoded, "session-2", "op-1").is_err());
        assert!(decode_handoff_drafts(&encoded, "session-1", "op-2").is_err());

        let too_many = HandoffDrafts {
            composer: None,
            stash: vec![HandoffStashDraft { text: "x".into() }; MAX_HANDOFF_DRAFTS + 1],
        };
        assert!(encode_handoff_drafts("s", "o", &too_many).is_err());

        let huge = HandoffDrafts {
            composer: Some("x".repeat(MAX_HANDOFF_DRAFTS_BYTES)),
            stash: Vec::new(),
        };
        assert!(encode_handoff_drafts("s", "o", &huge).is_err());
    }

    #[test]
    fn missing_draft_sidecar_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            read_handoff_drafts(&dir.path().join("s.handoff-drafts"), "s", "o")
                .unwrap()
                .is_none()
        );
    }
}
