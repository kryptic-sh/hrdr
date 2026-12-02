//! The sidecar that records the sub-agents a handoff interrupted.
//!
//! A sub-agent's run cannot survive a process handoff — its request, open tool
//! call and task handle die with the process. What can survive is everything
//! needed to ask for the work again: the brief, the model and the directory. The
//! recovered session reports each one as interrupted and re-briefable rather
//! than pretending the run continued.

use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::handoff_queue::{HandoffQueueReadError, read_sidecar_bytes};
use crate::{sanitize_name, session_file_path};

const VERSION: u8 = 1;
/// The most interrupted sub-agents one handoff may record.
pub const MAX_HANDOFF_SUBAGENTS: usize = 16;
/// The largest encoded sidecar a handoff may write or read, in bytes.
pub const MAX_HANDOFF_SUBAGENTS_BYTES: usize = 64 * 1024;

/// One interrupted sub-agent, in its durable form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffSubagent {
    /// The background-registry id the run had.
    pub id: u64,
    pub label: String,
    pub prompt: String,
    pub model: String,
    pub cwd: String,
}

/// The strict on-disk schema of `<id>.handoff-subagents`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HandoffSubagents {
    version: u8,
    session_id: String,
    operation_id: String,
    subagents: Vec<HandoffSubagent>,
}

/// The sidecar path beside the session snapshot, next to `<id>.handoff`.
pub fn handoff_subagents_path(cwd: &str, id: &str) -> PathBuf {
    session_file_path(cwd, id).with_file_name(format!("{}.handoff-subagents", sanitize_name(id)))
}

/// Encode the interrupted sub-agents for the sidecar.
pub fn encode_handoff_subagents(
    session_id: &str,
    operation_id: &str,
    subagents: &[HandoffSubagent],
) -> Result<Vec<u8>> {
    ensure!(
        subagents.len() <= MAX_HANDOFF_SUBAGENTS,
        "handoff carries {} sub-agents (max {MAX_HANDOFF_SUBAGENTS})",
        subagents.len()
    );
    for subagent in subagents {
        ensure!(
            !subagent.prompt.trim().is_empty(),
            "sub-agent #{} has no brief to re-issue",
            subagent.id
        );
    }
    let encoded = serde_json::to_vec(&HandoffSubagents {
        version: VERSION,
        session_id: session_id.to_string(),
        operation_id: operation_id.to_string(),
        subagents: subagents.to_vec(),
    })?;
    ensure!(
        encoded.len() <= MAX_HANDOFF_SUBAGENTS_BYTES,
        "handoff sub-agent sidecar is {} bytes (max {MAX_HANDOFF_SUBAGENTS_BYTES})",
        encoded.len()
    );
    Ok(encoded)
}

/// Decode and validate a sub-agent sidecar against the session and update
/// claiming it.
pub fn decode_handoff_subagents(
    bytes: &[u8],
    session_id: &str,
    operation_id: &str,
) -> Result<Vec<HandoffSubagent>> {
    ensure!(
        bytes.len() <= MAX_HANDOFF_SUBAGENTS_BYTES,
        "handoff sub-agent sidecar is {} bytes (max {MAX_HANDOFF_SUBAGENTS_BYTES})",
        bytes.len()
    );
    let sidecar: HandoffSubagents = serde_json::from_slice(bytes)?;
    ensure!(
        sidecar.version == VERSION,
        "unsupported handoff sub-agent sidecar version"
    );
    ensure!(
        sidecar.session_id == session_id,
        "handoff sub-agent sidecar belongs to another session"
    );
    ensure!(
        sidecar.operation_id == operation_id,
        "handoff sub-agent sidecar belongs to another update"
    );
    ensure!(
        sidecar.subagents.len() <= MAX_HANDOFF_SUBAGENTS,
        "handoff carries {} sub-agents (max {MAX_HANDOFF_SUBAGENTS})",
        sidecar.subagents.len()
    );
    Ok(sidecar.subagents)
}

/// Read the sub-agent sidecar for `session_id`/`operation_id`, if it exists.
pub fn read_handoff_subagents(
    path: &Path,
    session_id: &str,
    operation_id: &str,
) -> Result<Option<Vec<HandoffSubagent>>, HandoffQueueReadError> {
    let Some(bytes) = read_sidecar_bytes(path, MAX_HANDOFF_SUBAGENTS_BYTES)? else {
        return Ok(None);
    };
    decode_handoff_subagents(&bytes, session_id, operation_id)
        .map(Some)
        .map_err(HandoffQueueReadError::Invalid)
}

/// Remove the sidecar; an already-absent file is not an error.
pub fn remove_handoff_subagents(path: &Path) -> std::io::Result<()> {
    crate::remove_handoff_queue(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subagent(id: u64) -> HandoffSubagent {
        HandoffSubagent {
            id,
            label: "explore".to_string(),
            prompt: "trace the retry path".to_string(),
            model: "zen://deepseek-v4.1-flash-free".to_string(),
            cwd: "/repo".to_string(),
        }
    }

    #[test]
    fn subagents_round_trip() {
        let encoded = encode_handoff_subagents("s", "o", &[subagent(3)]).unwrap();
        assert_eq!(
            decode_handoff_subagents(&encoded, "s", "o").unwrap(),
            vec![subagent(3)]
        );
    }

    #[test]
    fn subagents_refuse_a_foreign_or_malformed_sidecar() {
        let encoded = encode_handoff_subagents("s", "o", &[subagent(3)]).unwrap();
        assert!(decode_handoff_subagents(&encoded, "other", "o").is_err());
        assert!(decode_handoff_subagents(&encoded, "s", "other").is_err());

        let blank = HandoffSubagent {
            prompt: "   ".to_string(),
            ..subagent(3)
        };
        assert!(encode_handoff_subagents("s", "o", &[blank]).is_err());

        let too_many: Vec<_> = (0..MAX_HANDOFF_SUBAGENTS + 1)
            .map(|id| subagent(id as u64))
            .collect();
        assert!(encode_handoff_subagents("s", "o", &too_many).is_err());
    }
}
