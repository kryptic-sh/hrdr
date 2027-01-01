//! The hub's durable per-node session store (`--state-dir` /
//! `HRDR_HUB_STATE_DIR`).
//!
//! A hub running with a state directory keeps what it holds — one session
//! record and one transcript per node session — in the shared session format
//! under that node's partition ([`SessionStore::for_node`]): the same `.json`
//! snapshot and append-only `.jsonl` transcript a local hrdr session is written
//! in, so the readers that open a local session file open the hub's tree too.
//!
//! Every write goes through one writer thread. A slow disk never blocks a node
//! connection, writes land in the order the hub accepted them, and a storage
//! failure is logged and dropped rather than stopping the live stream.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::thread::{
    self,
    JoinHandle,
};

use hrdr_transcript::Record;
use tokio::sync::mpsc;

use crate::EventStamp;
use crate::hub::protocol::{
    HubEvent,
    HubSessionRegistration,
};
use crate::transcript_log::TranscriptLog;
use crate::{
    ModelRef,
    Session,
    SessionState,
    SessionStore,
};

/// Name of the writer thread a store owns.
const HUB_STORE_WRITER_THREAD: &str = "hrdr-hub-store";

/// Writes that may wait for the writer thread before the store refuses new
/// ones. A disk that has fallen this far behind drops writes with a warning
/// instead of growing the queue without bound; the live stream goes on either
/// way.
const HUB_DURABLE_QUEUE_CAPACITY: usize = 4096;

/// The hub's stream time is unix seconds; a transcript line stamps unix
/// milliseconds.
fn stamp_at_ms(ts_secs: u64) -> i64 {
    i64::try_from(ts_secs.saturating_mul(1000)).unwrap_or(i64::MAX)
}

/// One queued write for the store's writer thread.
enum DurableWrite {
    /// A node session's snapshot, written when the hub accepts its
    /// registration.
    Session {
        node_fingerprint: String,
        hub_session_id: String,
        registration: HubSessionRegistration,
    },
    /// One transcript record the hub accepted, with the hub's own stream
    /// sequence and time (unix milliseconds).
    Record {
        hub_session_id: String,
        record: Record,
        seq: u64,
        at_ms: i64,
    },
    /// A turn boundary: the session's buffered delta line lands now.
    Flush { hub_session_id: String },
}

impl DurableWrite {
    /// What this write is, for a log line that names what was dropped.
    fn kind(&self) -> &'static str {
        match self {
            Self::Session { .. } => "a session record",
            Self::Record { .. } => "a transcript record",
            Self::Flush { .. } => "a turn boundary",
        }
    }
}

/// A handle to the hub's durable session store.
///
/// Writes are queued for the store's writer thread; nothing here touches the
/// disk, so a caller on the node or HTTP path never waits on a write.
pub(super) struct HubDurableStore {
    /// Writes queued for the writer thread. Taken by [`Drop`] so the thread
    /// drains what is queued and exits.
    tx: Option<mpsc::Sender<DurableWrite>>,
    writer: Option<JoinHandle<()>>,
}

impl HubDurableStore {
    /// Prepare `state_dir` and start the writer thread that keeps the node
    /// partitions under it.
    ///
    /// # Errors
    ///
    /// Returns an error when `state_dir` is not an absolute path, is not a real
    /// directory (a file or a symlink, dangling or not), is group- or
    /// world-writable on Unix, cannot be created, or cannot be written to.
    pub(super) fn open(state_dir: &Path) -> io::Result<Self> {
        prepare_state_dir(state_dir)?;
        let (tx, mut rx) = mpsc::channel::<DurableWrite>(HUB_DURABLE_QUEUE_CAPACITY);
        let root = state_dir.to_path_buf();
        let writer = thread::Builder::new()
            .name(HUB_STORE_WRITER_THREAD.to_string())
            .spawn(move || {
                let mut sessions = HashMap::new();
                while let Some(write) = rx.blocking_recv() {
                    apply_write(&root, &mut sessions, write);
                }
                // The queue is closed: every queued write has landed, and each
                // open transcript flushes what it still buffers as it is
                // dropped here rather than in a process that never comes back.
                drop(sessions);
            })?;
        Ok(Self {
            tx: Some(tx),
            writer: Some(writer),
        })
    }

    /// Queue a node session's snapshot under that node's partition. Returns
    /// whether the write was queued; a `false` is a write the store dropped.
    pub(super) fn record_session(
        &self,
        node_fingerprint: &str,
        hub_session_id: &str,
        registration: &HubSessionRegistration,
    ) -> bool {
        self.send(DurableWrite::Session {
            node_fingerprint: node_fingerprint.to_string(),
            hub_session_id: hub_session_id.to_string(),
            registration: registration.clone(),
        })
    }

    /// Queue one accepted transcript record with the hub's own stream sequence
    /// and time; the writer stamps the line with the sequence this session's
    /// transcript continues from (see `OpenSession::seq_offset`). Returns
    /// whether the write was queued.
    pub(super) fn record_transcript(
        &self,
        hub_session_id: &str,
        seq: u64,
        ts_secs: u64,
        record: Record,
    ) -> bool {
        self.send(DurableWrite::Record {
            hub_session_id: hub_session_id.to_string(),
            record,
            seq,
            at_ms: stamp_at_ms(ts_secs),
        })
    }

    /// Queue a turn boundary: the session's buffered delta line lands now.
    /// Returns whether the write was queued.
    pub(super) fn flush_session(&self, hub_session_id: &str) -> bool {
        self.send(DurableWrite::Flush {
            hub_session_id: hub_session_id.to_string(),
        })
    }

    /// A store whose writer is already gone, so every write is dropped — the
    /// shape a hub whose storage side failed runs in. Test-only.
    #[cfg(test)]
    pub(super) fn closed_for_test() -> Self {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        Self {
            tx: Some(tx),
            writer: None,
        }
    }

    fn send(&self, write: DurableWrite) -> bool {
        let Some(tx) = self.tx.as_ref() else {
            return false;
        };
        match tx.try_send(write) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(write)) => {
                tracing::warn!(
                    "hub durable store is {HUB_DURABLE_QUEUE_CAPACITY} writes behind; dropping {}",
                    write.kind()
                );
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::warn!("hub durable store writer is gone; the write is dropped");
                false
            }
        }
    }
}

impl Drop for HubDurableStore {
    fn drop(&mut self) {
        // Closing the queue lets the writer drain what is queued and flush
        // every open transcript before the join returns.
        self.tx.take();
        if let Some(writer) = self.writer.take()
            && writer.join().is_err()
        {
            tracing::warn!("hub durable store writer did not exit cleanly");
        }
    }
}

/// Check that `state_dir` is usable, creating it owner-only when it is not
/// there yet.
///
/// The path must be absolute: a relative one would scatter session files under
/// whatever directory the hub happened to be started in. A directory that
/// exists can still be unwritable (a read-only mount, another user's
/// directory), so the check that counts is a write.
fn prepare_state_dir(state_dir: &Path) -> io::Result<()> {
    if !state_dir.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "hub state_dir {} must be an absolute path",
                state_dir.display()
            ),
        ));
    }
    // Branch on the path's own metadata, not `exists()`: that is false for a
    // dangling symlink, which would then be created over and fail with a raw
    // `EEXIST` instead of the "not a real directory" diagnostic. Only a path
    // that is not there at all is created.
    match std::fs::symlink_metadata(state_dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            crate::auth::create_dir_owner_only(state_dir)?;
        }
        _ => check_existing_state_dir(state_dir)?,
    }
    let probe = state_dir.join(format!(".hub-state-probe-{}", std::process::id()));
    crate::write_atomic(&probe, b"")
        .and_then(|()| std::fs::remove_file(&probe))
        .map_err(|err| {
            io::Error::new(
                err.kind(),
                format!(
                    "hub state_dir {} is not writable: {err}",
                    state_dir.display()
                ),
            )
        })
}

/// Refuse an existing state directory another local user could write to, or a
/// link standing in for one: every session record and transcript the hub keeps
/// under it is owner-only, and a writable ancestor would let anyone rename
/// them away or plant ones of their own.
fn check_existing_state_dir(state_dir: &Path) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(state_dir)?;
    if !metadata.is_dir() {
        // `symlink_metadata` reports a symlink as the link itself, so this
        // catches both a file and a link to a directory.
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "hub state_dir {} must be a real directory, not a file or a symlink",
                state_dir.display()
            ),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "hub state_dir {} is group- or world-writable (mode {mode:04o}); restrict it to its owner (chmod 700)",
                    state_dir.display()
                ),
            ));
        }
    }
    Ok(())
}

/// One node session the writer has open: where its files live, the transcript
/// log it appends to, and the sequence that log already holds.
struct OpenSession {
    store: SessionStore,
    cwd: String,
    log: Option<TranscriptLog>,
    /// The highest canonical sequence the log held when it was opened. A
    /// restarted hub's own stream counts from 1 again while the same `.jsonl`
    /// is appended to, so every line's stamp is this plus the hub's sequence —
    /// a transcript's ids never repeat within one file.
    seq_offset: u64,
}

/// The writer thread's loop body: one queued write.
fn apply_write(state_dir: &Path, sessions: &mut HashMap<String, OpenSession>, write: DurableWrite) {
    match write {
        DurableWrite::Session {
            node_fingerprint,
            hub_session_id,
            registration,
        } => {
            let store = match SessionStore::for_node(state_dir, &node_fingerprint) {
                Ok(store) => store,
                Err(err) => {
                    tracing::warn!(
                        node_fingerprint = %node_fingerprint,
                        error = %err,
                        "hub durable store refused a node partition"
                    );
                    return;
                }
            };
            if let Err(err) = write_session_record(&store, &hub_session_id, &registration) {
                tracing::warn!(
                    hub_session_id = %hub_session_id,
                    error = %err,
                    "hub durable store could not write a session record"
                );
            }
            match sessions.get_mut(&hub_session_id) {
                Some(open) if open.cwd == registration.cwd => {}
                Some(open) => {
                    // A session that moved working directory writes where it
                    // moved to. The snapshot under the old cwd goes, so a
                    // listing over the partition does not name the session
                    // twice; the transcript already written stays beside the
                    // cwd it was written in.
                    let stale = open.store.session_json(&open.cwd, &hub_session_id);
                    if let Err(err) = std::fs::remove_file(&stale)
                        && err.kind() != io::ErrorKind::NotFound
                    {
                        tracing::warn!(
                            hub_session_id = %hub_session_id,
                            error = %err,
                            "hub durable store could not remove the session record of the cwd the session left"
                        );
                    }
                    *open = OpenSession {
                        store,
                        cwd: registration.cwd,
                        log: None,
                        seq_offset: 0,
                    };
                }
                None => {
                    sessions.insert(
                        hub_session_id,
                        OpenSession {
                            store,
                            cwd: registration.cwd,
                            log: None,
                            seq_offset: 0,
                        },
                    );
                }
            }
        }
        DurableWrite::Record {
            hub_session_id,
            record,
            seq,
            at_ms,
        } => {
            let Some(open) = sessions.get_mut(&hub_session_id) else {
                tracing::warn!(
                    hub_session_id = %hub_session_id,
                    "hub durable store has no session record for an event"
                );
                return;
            };
            let path = open.store.session_jsonl(&open.cwd, &hub_session_id);
            if open.log.is_none() {
                match TranscriptLog::append(&path) {
                    Ok(log) => {
                        open.seq_offset = log.highest_seq().unwrap_or(0);
                        open.log = Some(log);
                    }
                    Err(err) => {
                        tracing::warn!(
                            hub_session_id = %hub_session_id,
                            error = %err,
                            "hub durable store could not open a transcript"
                        );
                        return;
                    }
                }
            }
            if let Some(log) = open.log.as_mut() {
                log.write_stamped(
                    &record,
                    EventStamp {
                        seq: open.seq_offset.saturating_add(seq),
                        at_ms,
                    },
                );
            }
        }
        DurableWrite::Flush { hub_session_id } => {
            if let Some(log) = sessions
                .get_mut(&hub_session_id)
                .and_then(|open| open.log.as_mut())
            {
                log.flush();
            }
        }
    }
}

/// Write one node session's snapshot at its hub session id.
///
/// The file stem is `sanitize_name`'s of the hub session id — the same name a
/// local session id gets, which caps it at 48 characters — so the full id rides
/// in `SessionState.hub_id`, the field a TUI file carries for "the id the hub
/// knows this conversation by", and a reader of the tree recovers it from the
/// snapshot rather than from the file name.
fn write_session_record(
    store: &SessionStore,
    hub_session_id: &str,
    registration: &HubSessionRegistration,
) -> io::Result<()> {
    Session::new(session_state(registration, hub_session_id))
        .save_in(store, hub_session_id, false)
        .map(|_| ())
        .map_err(|err| io::Error::other(format!("{err:#}")))
}

/// The session snapshot a registration describes: the name, working directory
/// and model the hub knows the session by, and nothing a node alone knows.
fn session_state(registration: &HubSessionRegistration, hub_session_id: &str) -> SessionState {
    let mut state = SessionState::default();
    state.name.clone_from(&registration.session_name);
    state.cwd.clone_from(&registration.cwd);
    state.hub_id = Some(hub_session_id.to_string());
    // A registration always names a provider and a model; a pair that is not a
    // `ModelRef` (an empty provider or model) leaves the snapshot's model at
    // `SessionState`'s default rather than writing a pair the session never
    // named.
    if let Ok(model) =
        format!("{}://{}", registration.provider, registration.model).parse::<ModelRef>()
    {
        state.model = model;
    }
    state
}

/// The durable transcript record a hub event stands for, or `None` when the
/// event is hub UI state rather than a transcript record.
///
/// The split and the shapes match the PWA's one translation from the wire to
/// the core (`HUB_RECORDS` in `web/hub/src/lib/transcript-core-view.js`): the
/// event kinds there are the records here, and everything else — a run state,
/// an ask prompt, a turn marker, a usage line — is session UI state. Moving the
/// wire to the canonical records themselves is transcript-core Slice 6's second
/// part.
pub(super) fn hub_event_record(event: &HubEvent) -> Option<Record> {
    match event {
        HubEvent::UserMessage { text } => Some(Record::Steered {
            text: text.clone(),
            attachments: Vec::new(),
        }),
        HubEvent::TextDelta { text } => Some(Record::Text {
            chunk: text.clone(),
        }),
        HubEvent::ReasoningDelta { text } => Some(Record::Reasoning { text: text.clone() }),
        HubEvent::ToolStart { id, name, args } => Some(Record::ToolStart {
            id: id.clone(),
            name: name.clone(),
            args: args.clone(),
        }),
        HubEvent::ToolOutput { id, chunk } => Some(Record::ToolOutput {
            id: id.clone(),
            chunk: chunk.clone(),
        }),
        HubEvent::ToolEnd {
            id,
            name,
            result,
            ok,
        } => Some(Record::ToolEnd {
            id: id.clone(),
            name: name.clone(),
            result: result.clone(),
            ok: *ok,
        }),
        HubEvent::Notice { message } => Some(Record::Notice {
            msg: message.clone(),
        }),
        HubEvent::StatusUpdate { .. }
        | HubEvent::AskPrompt { .. }
        | HubEvent::AskQueue { .. }
        | HubEvent::TurnStart
        | HubEvent::TurnEnd { .. }
        | HubEvent::Usage { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The record mapping leaves out every event that is session UI state.
    #[test]
    fn only_transcript_events_become_records() {
        assert_eq!(
            hub_event_record(&HubEvent::Notice {
                message: "hi".to_string()
            }),
            Some(Record::Notice {
                msg: "hi".to_string()
            })
        );
        for event in [
            HubEvent::StatusUpdate {
                run_state: crate::hub::protocol::HubRunState::Running,
                detail: None,
                queued: Vec::new(),
            },
            HubEvent::AskPrompt {
                request_id: "r1".to_string(),
                question: "?".to_string(),
                options: vec!["yes".to_string()],
            },
            HubEvent::AskQueue { asks: Vec::new() },
            HubEvent::TurnStart,
            HubEvent::TurnEnd { error: None },
            HubEvent::Usage {
                prompt_tokens: 1,
                completion_tokens: 2,
                cost_usd: None,
                session_cost_usd: None,
            },
        ] {
            assert_eq!(hub_event_record(&event), None, "{event:?}");
        }
    }

    #[test]
    fn stamp_at_ms_converts_seconds_and_saturates() {
        assert_eq!(stamp_at_ms(1_700_000_000), 1_700_000_000_000);
        assert_eq!(stamp_at_ms(0), 0);
        assert_eq!(stamp_at_ms(u64::MAX), i64::MAX);
    }
}
