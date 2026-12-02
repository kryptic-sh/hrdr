//! The sidecar that carries a session's running `watch` pollers across a
//! self-update handoff.
//!
//! A watch is a poller the model armed and then ended its turn on; the wake it
//! is waiting for arrives into the conversation. A handoff that dropped it would
//! leave a `TodoItem::waits_on` pointing at an id nothing will ever finish, so
//! the pollers are written beside the snapshot (like the steering queue) and
//! re-armed under the same ids on recovery.
//!
//! The budget carried is the **remaining** one, not the original ceiling: a long
//! install must not silently extend a watch.

use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::handoff_queue::{HandoffQueueReadError, read_sidecar_bytes};
use crate::{sanitize_name, session_file_path};

const VERSION: u8 = 1;
/// The most watches one handoff may carry.
pub const MAX_HANDOFF_WATCHES: usize = 32;
/// The largest encoded sidecar a handoff may write or read, in bytes.
pub const MAX_HANDOFF_WATCHES_BYTES: usize = 64 * 1024;

/// One running watch in its durable form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffWatch {
    /// The registry id the watch was armed under — the id a `waits_on` names.
    pub id: u64,
    /// The shell command that exits 0 when the condition is met.
    pub check: String,
    pub interval_secs: u64,
    /// What is left of the watch's whole-run ceiling.
    pub remaining_secs: u64,
    /// The background panel's label, kept so the restored row reads the same.
    pub label: String,
}

/// The strict on-disk schema of `<id>.handoff-watches`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HandoffWatches {
    version: u8,
    session_id: String,
    operation_id: String,
    watches: Vec<HandoffWatch>,
}

/// The sidecar path beside the session snapshot, next to `<id>.handoff`.
pub fn handoff_watches_path(cwd: &str, id: &str) -> PathBuf {
    session_file_path(cwd, id).with_file_name(format!("{}.handoff-watches", sanitize_name(id)))
}

/// Encode the running watches for the sidecar, refusing one that could not be
/// re-armed (an empty check, no budget left) and anything over the bounds.
pub fn encode_handoff_watches(
    session_id: &str,
    operation_id: &str,
    watches: &[HandoffWatch],
) -> Result<Vec<u8>> {
    ensure!(
        watches.len() <= MAX_HANDOFF_WATCHES,
        "handoff carries {} watches (max {MAX_HANDOFF_WATCHES})",
        watches.len()
    );
    for watch in watches {
        ensure!(
            !watch.check.trim().is_empty(),
            "a handoff watch must carry a check command"
        );
        ensure!(
            watch.remaining_secs > 0,
            "watch #{} has no time left to carry",
            watch.id
        );
    }
    let encoded = serde_json::to_vec(&HandoffWatches {
        version: VERSION,
        session_id: session_id.to_string(),
        operation_id: operation_id.to_string(),
        watches: watches.to_vec(),
    })?;
    ensure!(
        encoded.len() <= MAX_HANDOFF_WATCHES_BYTES,
        "handoff watch sidecar is {} bytes (max {MAX_HANDOFF_WATCHES_BYTES})",
        encoded.len()
    );
    Ok(encoded)
}

/// Decode and validate a watch sidecar against the session and update claiming
/// it.
pub fn decode_handoff_watches(
    bytes: &[u8],
    session_id: &str,
    operation_id: &str,
) -> Result<Vec<HandoffWatch>> {
    ensure!(
        bytes.len() <= MAX_HANDOFF_WATCHES_BYTES,
        "handoff watch sidecar is {} bytes (max {MAX_HANDOFF_WATCHES_BYTES})",
        bytes.len()
    );
    let sidecar: HandoffWatches = serde_json::from_slice(bytes)?;
    ensure!(
        sidecar.version == VERSION,
        "unsupported handoff watch sidecar version"
    );
    ensure!(
        sidecar.session_id == session_id,
        "handoff watch sidecar belongs to another session"
    );
    ensure!(
        sidecar.operation_id == operation_id,
        "handoff watch sidecar belongs to another update"
    );
    ensure!(
        sidecar.watches.len() <= MAX_HANDOFF_WATCHES,
        "handoff carries {} watches (max {MAX_HANDOFF_WATCHES})",
        sidecar.watches.len()
    );
    for watch in &sidecar.watches {
        ensure!(
            !watch.check.trim().is_empty(),
            "a handoff watch must carry a check command"
        );
        ensure!(
            watch.remaining_secs > 0,
            "watch #{} has no time left",
            watch.id
        );
    }
    Ok(sidecar.watches)
}

/// Read the watch sidecar for `session_id`/`operation_id`, if it exists.
pub fn read_handoff_watches(
    path: &Path,
    session_id: &str,
    operation_id: &str,
) -> Result<Option<Vec<HandoffWatch>>, HandoffQueueReadError> {
    let Some(bytes) = read_sidecar_bytes(path, MAX_HANDOFF_WATCHES_BYTES)? else {
        return Ok(None);
    };
    decode_handoff_watches(&bytes, session_id, operation_id)
        .map(Some)
        .map_err(HandoffQueueReadError::Invalid)
}

/// Remove the sidecar; an already-absent file is not an error.
pub fn remove_handoff_watches(path: &Path) -> std::io::Result<()> {
    crate::remove_handoff_queue(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch(id: u64) -> HandoffWatch {
        HandoffWatch {
            id,
            check: "gh run view 1 --json status -q .status | grep -qx completed".to_string(),
            interval_secs: 60,
            remaining_secs: 900,
            label: "watch: ci".to_string(),
        }
    }

    #[test]
    fn watches_round_trip() {
        let encoded = encode_handoff_watches("session-1", "op-1", &[watch(7)]).unwrap();
        let decoded = decode_handoff_watches(&encoded, "session-1", "op-1").unwrap();
        assert_eq!(decoded, vec![watch(7)]);
    }

    #[test]
    fn watches_refuse_a_foreign_or_malformed_sidecar() {
        let encoded = encode_handoff_watches("session-1", "op-1", &[watch(7)]).unwrap();
        assert!(decode_handoff_watches(&encoded, "session-2", "op-1").is_err());
        assert!(decode_handoff_watches(&encoded, "session-1", "op-2").is_err());

        let no_budget = HandoffWatch {
            remaining_secs: 0,
            ..watch(7)
        };
        assert!(encode_handoff_watches("session-1", "op-1", &[no_budget]).is_err());

        let blank = HandoffWatch {
            check: "  ".to_string(),
            ..watch(7)
        };
        assert!(encode_handoff_watches("session-1", "op-1", &[blank]).is_err());

        assert!(
            decode_handoff_watches(
                br#"{"version":1,"session_id":"session-1","operation_id":"op-1","watches":[],"extra":1}"#,
                "session-1",
                "op-1"
            )
            .is_err(),
            "unknown fields are refused"
        );
    }

    #[test]
    fn missing_watch_sidecar_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            read_handoff_watches(&dir.path().join("s.handoff-watches"), "s", "o")
                .unwrap()
                .is_none()
        );
    }
}
