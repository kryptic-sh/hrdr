//! The sidecar that carries the main agent's queued steering messages across a
//! self-update handoff.
//!
//! `HandoffPayload` is frozen at version 1 because a failed install recovers on
//! the retained binary, which parses that payload with `deny_unknown_fields`.
//! The carried queue therefore lives in a sibling `<id>.handoff-queue` file the
//! old binary simply ignores. Only text-only messages are carried; attachments
//! have no durable representation here.
//!
//! The sidecar is process-death durable but a power loss may lose it: its
//! `write_atomic` fsyncs the file but not the directory entry on Windows, while
//! the journal's `Commit` does `sync_all`. That is best effort, matching the
//! journal's contract.
//!
//! A recovered continuation keeps the file until a save makes the replayed
//! messages durable: its first successful save normally, the final save on
//! quit. A crash, or a failed save before either, leaves an orphan. Only the
//! same session's next update handoff cleans it up — its start-of-commit
//! cleanup targets that session's own `<id>.handoff-queue` — so after a
//! `/clear` or a resume of a different session the orphan lingers, because no
//! later commit names it.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{PeerIdentity, Steer, sanitize_name, session_file_path};

const VERSION: u8 = 1;
/// The most steering messages one handoff may carry.
pub const MAX_HANDOFF_QUEUE_MESSAGES: usize = 32;
/// The largest encoded sidecar a handoff may write or read, in bytes.
pub const MAX_HANDOFF_QUEUE_BYTES: usize = 64 * 1024;

/// One queued steering message in its durable form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffQueueMessage {
    pub sent: String,
    pub display: String,
    pub peer: Option<PeerIdentity>,
}

impl HandoffQueueMessage {
    /// Restore the live message shape, without attachments.
    pub fn into_steer(self) -> Steer {
        Steer {
            sent: self.sent,
            display: self.display,
            attachments: Vec::new(),
            peer: self.peer,
        }
    }
}

/// The strict on-disk schema of `<id>.handoff-queue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HandoffQueue {
    version: u8,
    session_id: String,
    operation_id: String,
    messages: Vec<HandoffQueueMessage>,
}

/// The sidecar path beside the session snapshot, next to `<id>.handoff`.
pub fn handoff_queue_path(cwd: &str, id: &str) -> PathBuf {
    session_file_path(cwd, id).with_file_name(format!("{}.handoff-queue", sanitize_name(id)))
}

/// Encode a queue for the sidecar, refusing attachments and anything over the
/// message or byte bound. This is also the gate's check: a queue it rejects
/// cannot be committed.
pub fn encode_handoff_queue(
    session_id: &str,
    operation_id: &str,
    messages: &[Steer],
) -> Result<Vec<u8>> {
    ensure!(
        messages.len() <= MAX_HANDOFF_QUEUE_MESSAGES,
        "handoff steering queue has {} messages (max {MAX_HANDOFF_QUEUE_MESSAGES})",
        messages.len()
    );
    let mut queued = Vec::with_capacity(messages.len());
    for message in messages {
        ensure!(
            message.attachments.is_empty(),
            "the handoff cannot carry steering attachments"
        );
        queued.push(HandoffQueueMessage {
            sent: message.sent.clone(),
            display: message.display.clone(),
            peer: message.peer.clone(),
        });
    }
    let encoded = serde_json::to_vec(&HandoffQueue {
        version: VERSION,
        session_id: session_id.to_string(),
        operation_id: operation_id.to_string(),
        messages: queued,
    })?;
    ensure!(
        encoded.len() <= MAX_HANDOFF_QUEUE_BYTES,
        "handoff steering queue is {} bytes (max {MAX_HANDOFF_QUEUE_BYTES})",
        encoded.len()
    );
    Ok(encoded)
}

/// Decode and validate a sidecar against the session and update that claim it.
pub fn decode_handoff_queue(
    bytes: &[u8],
    session_id: &str,
    operation_id: &str,
) -> Result<Vec<HandoffQueueMessage>> {
    ensure!(
        bytes.len() <= MAX_HANDOFF_QUEUE_BYTES,
        "handoff steering queue is {} bytes (max {MAX_HANDOFF_QUEUE_BYTES})",
        bytes.len()
    );
    let queue: HandoffQueue = serde_json::from_slice(bytes)?;
    ensure!(
        queue.version == VERSION,
        "unsupported handoff steering queue version"
    );
    ensure!(
        queue.session_id == session_id,
        "handoff steering queue belongs to another session"
    );
    ensure!(
        queue.operation_id == operation_id,
        "handoff steering queue belongs to another update"
    );
    ensure!(
        queue.messages.len() <= MAX_HANDOFF_QUEUE_MESSAGES,
        "handoff steering queue has {} messages (max {MAX_HANDOFF_QUEUE_MESSAGES})",
        queue.messages.len()
    );
    Ok(queue.messages)
}

/// Why a sidecar could not be read.
///
/// The distinction matters to recovery: an [`Io`](Self::Io) failure says nothing
/// about whose sidecar the file is, so the file must be kept — it may be the
/// only durable copy of a replayed opener. Only an
/// [`Invalid`](Self::Invalid) one is safe to discard.
#[derive(Debug)]
pub enum HandoffQueueReadError {
    /// The path could not be read (permissions, a transient lock, I/O).
    Io(anyhow::Error),
    /// The bytes were read, but they are not this claim's sidecar.
    Invalid(anyhow::Error),
}

impl std::fmt::Display for HandoffQueueReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::Invalid(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for HandoffQueueReadError {}

/// Read the sidecar for `session_id`/`operation_id`, if it exists.
///
/// A missing sidecar is the ordinary case (`Ok(None)`); a malformed, oversized,
/// or mismatched one is [`HandoffQueueReadError::Invalid`], and a failure to read
/// the path at all is [`HandoffQueueReadError::Io`].
pub fn read_handoff_queue(
    path: &Path,
    session_id: &str,
    operation_id: &str,
) -> Result<Option<Vec<HandoffQueueMessage>>, HandoffQueueReadError> {
    // No final-component symlink: a link planted beside the snapshot must not
    // redirect the read. On Windows the reparse-point open lands on the link
    // itself, so the handle is required to be a regular file.
    let Some(bytes) = read_sidecar_bytes(path, MAX_HANDOFF_QUEUE_BYTES)? else {
        return Ok(None);
    };
    decode_handoff_queue(&bytes, session_id, operation_id)
        .map(Some)
        .map_err(HandoffQueueReadError::Invalid)
}

/// Read a handoff sidecar's bytes without following a final-component symlink,
/// bounded to `max` bytes even if the file grows during the read.
///
/// Shared by every sidecar: they sit in the same directory as the snapshot, so
/// each inherits the same no-follow rule and the same invalid-versus-unreadable
/// split (see [`HandoffQueueReadError`]).
pub(crate) fn read_sidecar_bytes(
    path: &Path,
    max: usize,
) -> Result<Option<Vec<u8>>, HandoffQueueReadError> {
    let mut file = match hrdr_llm::fs::owner_only_options_no_follow()
        .read(true)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        // The path is a link: that is a shape problem, and removing it removes
        // the link, never its target.
        Err(error)
            if std::fs::symlink_metadata(path)
                .is_ok_and(|metadata| metadata.file_type().is_symlink()) =>
        {
            return Err(HandoffQueueReadError::Invalid(
                anyhow::Error::new(error).context(format!(
                    "handoff sidecar {} is a symbolic link",
                    path.display()
                )),
            ));
        }
        Err(error) => {
            return Err(HandoffQueueReadError::Io(
                anyhow::Error::new(error).context(format!("reading {}", path.display())),
            ));
        }
    };
    let metadata = file.metadata().map_err(|error| {
        HandoffQueueReadError::Io(
            anyhow::Error::new(error).context(format!("reading {}", path.display())),
        )
    })?;
    if !metadata.is_file() {
        return Err(HandoffQueueReadError::Invalid(anyhow::anyhow!(
            "handoff sidecar is not a file: {}",
            path.display()
        )));
    }
    if metadata.len() > max as u64 {
        return Err(HandoffQueueReadError::Invalid(anyhow::anyhow!(
            "handoff sidecar is {} bytes (max {max})",
            metadata.len()
        )));
    }
    let mut bytes = Vec::new();
    std::io::Read::take(&mut file, max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            HandoffQueueReadError::Io(
                anyhow::Error::new(error).context(format!("reading {}", path.display())),
            )
        })?;
    if bytes.len() > max {
        return Err(HandoffQueueReadError::Invalid(anyhow::anyhow!(
            "handoff sidecar grew past {max} bytes while reading"
        )));
    }
    Ok(Some(bytes))
}

/// Remove the sidecar; an already-absent file is not an error.
pub fn remove_handoff_queue(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer() -> PeerIdentity {
        PeerIdentity {
            session_id: "peer-1".to_string(),
            session_name: "sender".to_string(),
            cwd: "/repo".to_string(),
            agent: "main".to_string(),
        }
    }

    #[test]
    fn queue_round_trips_text_and_peer_messages() {
        let messages = vec![
            Steer::new("expanded @file body", "what the user typed"),
            Steer::peer(crate::PeerMessage {
                sender: peer(),
                body: "peer body".to_string(),
            }),
        ];
        let encoded = encode_handoff_queue("session-1", "op-1", &messages).unwrap();
        let decoded = decode_handoff_queue(&encoded, "session-1", "op-1").unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].sent, "expanded @file body");
        assert_eq!(decoded[0].display, "what the user typed");
        assert_eq!(decoded[0].peer, None);
        assert_eq!(decoded[1].sent, "peer body");
        assert_eq!(decoded[1].peer, Some(peer()));
        assert_eq!(
            decoded[0].clone().into_steer(),
            Steer::new("expanded @file body", "what the user typed")
        );
        assert_eq!(
            decoded[1].clone().into_steer(),
            Steer::peer(crate::PeerMessage {
                sender: peer(),
                body: "peer body".to_string(),
            }),
            "the restored peer message keeps its provenance"
        );
    }

    #[test]
    fn queue_refuses_attachment_bearing_steers() {
        let image = hrdr_llm::media::Attachment::new(
            vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
            hrdr_llm::media::MediaType::Png,
            "shot.png",
        )
        .unwrap();
        let steer = Steer::plain("look").with_attachments(vec![image]);
        let error = encode_handoff_queue("session-1", "op-1", &[steer]).unwrap_err();
        assert!(error.to_string().contains("attachments"), "{error:#}");
    }

    #[test]
    fn queue_refuses_oversized_and_mismatched_payloads() {
        let many = vec![Steer::plain("x"); MAX_HANDOFF_QUEUE_MESSAGES + 1];
        assert!(encode_handoff_queue("session-1", "op-1", &many).is_err());

        let huge = Steer::plain("x".repeat(MAX_HANDOFF_QUEUE_BYTES));
        assert!(encode_handoff_queue("session-1", "op-1", &[huge]).is_err());

        let encoded = encode_handoff_queue("session-1", "op-1", &[Steer::plain("hello")]).unwrap();
        assert!(decode_handoff_queue(&encoded, "session-2", "op-1").is_err());
        assert!(decode_handoff_queue(&encoded, "session-1", "op-2").is_err());
        assert!(
            decode_handoff_queue(
                br#"{"version":1,"session_id":"session-1","operation_id":"op-1","messages":[],"extra":true}"#,
                "session-1",
                "op-1"
            )
            .is_err(),
            "unknown fields are refused"
        );
        assert!(
            decode_handoff_queue(
                br#"{"version":2,"session_id":"session-1","operation_id":"op-1","messages":[]}"#,
                "session-1",
                "op-1"
            )
            .is_err(),
            "unknown versions are refused"
        );
    }

    #[test]
    fn missing_queue_file_is_not_an_error_and_written_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.handoff-queue");
        assert!(
            read_handoff_queue(&path, "session-1", "op-1")
                .unwrap()
                .is_none()
        );

        write_handoff_queue(&path, "session-1", "op-1", &[Steer::plain("carry me")]);
        let queued = read_handoff_queue(&path, "session-1", "op-1")
            .unwrap()
            .unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].sent, "carry me");

        remove_handoff_queue(&path).unwrap();
        assert!(!path.exists());
        remove_handoff_queue(&path).unwrap();
    }

    /// A link at the sidecar path must not be read through, even when its target
    /// holds a perfectly valid queue: the link is the shape problem, and removing
    /// it removes the link rather than the target.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_sidecar_is_refused_and_never_read_through() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere");
        let path = dir.path().join("session.handoff-queue");
        let bytes = encode_handoff_queue("session-1", "op-1", &[Steer::plain("carry me")]).unwrap();
        std::fs::write(&target, &bytes).unwrap();
        symlink(&target, &path).unwrap();

        let error = read_handoff_queue(&path, "session-1", "op-1")
            .expect_err("a symlinked sidecar is refused");
        assert!(
            matches!(error, HandoffQueueReadError::Invalid(_)),
            "a link is a shape error, so recovery removes the link: {error:?}"
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            bytes,
            "nothing was read from or written to the link's target"
        );
    }

    /// A failure to open the path is an I/O error, not "this is not our
    /// sidecar" — the distinction decides whether recovery keeps or deletes the
    /// file, and the file may be the only copy of a replayed opener.
    ///
    /// Unix only: the fixture is a path whose parent is a regular file, which is
    /// `ENOTDIR` here. Windows reports the same path as not-found, so the
    /// classification of a genuine I/O failure cannot be pinned with it there.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_path_is_an_io_error_not_an_invalid_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        // A path whose parent is a regular file fails to stat with ENOTDIR:
        // an I/O failure, which must not be read as "this is not our sidecar".
        let file = dir.path().join("not-a-directory");
        std::fs::write(&file, b"x").unwrap();
        let error = read_handoff_queue(&file.join("sidecar"), "session-1", "op-1").unwrap_err();
        assert!(
            matches!(error, HandoffQueueReadError::Io(_)),
            "expected an I/O error, got {error:?}"
        );
    }

    fn write_handoff_queue(path: &Path, session_id: &str, operation_id: &str, messages: &[Steer]) {
        let bytes = encode_handoff_queue(session_id, operation_id, messages).unwrap();
        crate::write_atomic(path, &bytes).unwrap();
    }
}
