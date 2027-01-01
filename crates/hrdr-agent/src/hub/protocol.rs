//! Wire protocol and Noise IK framed transport for `hrdr` ↔ `hrdr hub`.
//!
//! Every `hrdr` session connects outbound to the configured hub over TCP +
//! Noise IK (`Noise_IK_25519_ChaChaPoly_BLAKE2s`), mutually authenticating with
//! deterministic X25519 static keys derived from each side's [`InstallKey`].
//! Application commands flowing from the hub back to the session carry an
//! Ed25519 [`SignedHubCommand`] verified against the hub's pinned
//! [`InstallKey`] fingerprint before entering the session as `Origin::User`.

use std::fmt;
use std::fmt::Write as _;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{
    PUBLIC_KEY_LENGTH,
    SIGNATURE_LENGTH,
    Signature,
    VerifyingKey,
};
use rand::RngExt as _;
use serde::{
    Deserialize,
    Serialize,
};
use tokio::net::TcpStream;
use tokio::net::tcp::{
    OwnedReadHalf,
    OwnedWriteHalf,
};
use tokio::time::timeout;

use crate::messaging::identity::{
    InstallKey,
    NOISE_KEY_LENGTH,
    NoiseKeypair,
    fingerprint_from_bytes,
    unix_now_secs,
};
use crate::messaging::network::{
    LENGTH_PREFIX_BYTES,
    NOISE_CHUNK_MAX_BYTES,
    NOISE_MESSAGE_MAX_BYTES,
    NoiseBuffer,
    noise_err,
    noise_params,
    read_raw_frame,
    read_raw_frame_inner,
    write_raw_frame,
    write_raw_frame_inner,
};
use crate::messaging::outbox::is_valid_request_id;

/// Current hub wire protocol version.
pub const HUB_PROTOCOL_VERSION: u32 = 7;

/// Maximum logical JSON frame size (in bytes) carried over a hub Noise link.
pub const HUB_FRAME_MAX_BYTES: usize = 2 * 1024 * 1024;

/// Maximum UTF-8 byte length of a hub event's primary text field.
pub const HUB_EVENT_TEXT_MAX_BYTES: usize = 16 * 1024;

/// Maximum UTF-8 byte length of one `AskPrompt` option.
pub const HUB_EVENT_OPTION_MAX_BYTES: usize = 1024;

/// Maximum number of `AskPrompt` options retained.
pub const HUB_EVENT_OPTIONS_MAX: usize = 8;

/// Maximum number of queued prompts a session reports in one `StatusUpdate`.
///
/// A queue longer than this is cut to its head: the page draws what the node
/// reports, and the prompts past the cap still run on the node.
pub const HUB_EVENT_QUEUED_PROMPTS_MAX: usize = 8;

/// Maximum UTF-8 byte length of one queued prompt's text.
///
/// Bounded apart from [`HUB_EVENT_TEXT_MAX_BYTES`] so a full queue of them,
/// control-character escaping included, still fits
/// [`HUB_EVENT_MAX_BYTES`] beside the status's `detail`.
pub const HUB_EVENT_QUEUED_PROMPT_MAX_BYTES: usize = 2 * 1024;

/// Maximum number of open asks a session reports in one `AskQueue`.
///
/// A queue longer than this is cut to its head: the page draws what the node
/// reports, and the questions past the cap stay open on the node.
pub const HUB_EVENT_OPEN_ASKS_MAX: usize = 8;

/// Maximum UTF-8 byte length of one open ask's question in an `AskQueue`.
///
/// Bounded apart from [`HUB_EVENT_TEXT_MAX_BYTES`] so a full queue of them,
/// control-character escaping included, still fits [`HUB_EVENT_MAX_BYTES`]. The
/// `AskPrompt` of the ask the page can answer carries the same question in full.
pub const HUB_EVENT_OPEN_ASK_QUESTION_MAX_BYTES: usize = 2 * 1024;

/// Maximum UTF-8 byte length of one open ask's option in an `AskQueue`.
///
/// Bounded apart from [`HUB_EVENT_OPTION_MAX_BYTES`] for the same reason as
/// [`HUB_EVENT_OPEN_ASK_QUESTION_MAX_BYTES`].
pub const HUB_EVENT_OPEN_ASK_OPTION_MAX_BYTES: usize = 256;

/// Maximum UTF-8 byte length of short hub event identifiers and names
/// (tool id/name, ask request id).
pub const HUB_EVENT_SHORT_FIELD_MAX_BYTES: usize = 128;

/// Maximum serialized size (in bytes) of a bounded hub event.
///
/// Bounded upload/envelope metadata plus the per-field caps below keep the
/// worst-case JSON-escaped serialization (six bytes per control character)
/// under this cap; `max_length_metadata` tests pin the guarantee.
pub const HUB_EVENT_MAX_BYTES: usize = 256 * 1024;

/// Maximum UTF-8 byte length of a registration/upload `session_id`.
pub const HUB_REGISTRATION_SESSION_ID_MAX_BYTES: usize = 256;

/// Maximum UTF-8 byte length of a registration `session_name`.
pub const HUB_REGISTRATION_SESSION_NAME_MAX_BYTES: usize = 1024;

/// Maximum UTF-8 byte length of a registration `machine`.
pub const HUB_REGISTRATION_MACHINE_MAX_BYTES: usize = 1024;

/// Maximum UTF-8 byte length of a registration `cwd`.
pub const HUB_REGISTRATION_CWD_MAX_BYTES: usize = 4096;

/// Maximum UTF-8 byte length of a registration `provider`.
pub const HUB_REGISTRATION_PROVIDER_MAX_BYTES: usize = 256;

/// Maximum UTF-8 byte length of a registration `model`.
pub const HUB_REGISTRATION_MODEL_MAX_BYTES: usize = 256;

/// Maximum byte length accepted for a client `producer_epoch` identifier.
pub const HUB_PRODUCER_EPOCH_MAX_BYTES: usize = 128;

/// Maximum byte length accepted for a child session identifier.
pub const HUB_CHILD_ID_MAX_BYTES: usize = 128;

/// Maximum UTF-8 byte length accepted for a child session display label.
pub const HUB_CHILD_LABEL_MAX_BYTES: usize = 1024;

/// Maximum number of child sessions retained per parent session.
pub const HUB_MAX_CHILDREN_PER_SESSION: usize = 32;

/// Maximum accepted producer upload sequence number (rejects poisoned cursors).
pub const HUB_PRODUCER_SEQ_MAX: u64 = 1_000_000_000;

/// How the `detail` of a [`HubEvent::StatusUpdate`] begins when a failed turn
/// waits for its next try. The page tells such a status by it and offers to stop
/// the retries (`FAILED_TURN_NOTE_PREFIX` in `web/hub/src/lib/stream-core.js`).
/// Plain text, so that no peer refuses it: a stopgap until a protocol version
/// has a field for it.
pub const HUB_FAILED_TURN_NOTE_PREFIX: &str = "failed turn:";

/// Visible marker appended when a hub event string field is truncated, counted
/// inside the field's byte cap.
const HUB_EVENT_TRUNCATION_MARKER: &str = "…[truncated]";

/// Handshake prologue binding the Noise IK transcript to the hub wire protocol
/// (domain-separated from peer messaging's `hrdr-net-v1`).
const HUB_NOISE_PROLOGUE: &[u8] = b"hrdr-hub-v7";

/// Domain separation prefix for [`SignedHubCommand`] Ed25519 signatures.
const HUB_COMMAND_DOMAIN: &[u8] = b"hrdr-hub-command-v7\0";

/// Execution state of a hub session or child session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubRunState {
    #[default]
    Idle,
    Running,
    WaitingAsk,
    Offline,
    /// A child session whose run has finished.
    Finished,
}

impl HubRunState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::WaitingAsk => "waiting_ask",
            Self::Offline => "offline",
            Self::Finished => "finished",
        }
    }
}

/// Capabilities advertised by a connected `hrdr` session to the hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubCapabilities {
    pub live_stream: bool,
    pub interrupt: bool,
    pub ask: bool,
}

impl Default for HubCapabilities {
    fn default() -> Self {
        Self {
            live_stream: true,
            interrupt: true,
            ask: true,
        }
    }
}

/// Metadata published by a `hrdr` session upon connecting and whenever its
/// active session state changes.
///
/// `session_id` is the node-local session slug; the hub derives the public
/// routing identifier (`hub_session_id`) from it and the node's authenticated
/// Noise fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubSessionRegistration {
    pub session_id: String,
    pub session_name: String,
    pub machine: String,
    pub cwd: String,
    pub provider: String,
    pub model: String,
    pub run_state: HubRunState,
    pub capabilities: HubCapabilities,
}

/// Metadata published by a parent session for one child (sub-agent) session.
///
/// Child sessions are view-only transcript streams owned by the parent session
/// connection: their uploads share the parent producer epoch/sequence stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubChildRegistration {
    pub child_id: String,
    pub label: String,
    pub provider: String,
    pub model: String,
    pub run_state: HubRunState,
}

/// Provenance of a queued prompt, as the hub wire names it.
///
/// The origin, not a label: each renderer words its own badge from it (the TUI's
/// `Queued` block and the page's marker), and the page needs it to keep a peer or
/// tool report from wearing the user's own prompt styling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubQueuedOrigin {
    /// The user's own prompt.
    User,
    /// A main agent's instruction to its sub-agent.
    Orchestrator,
    /// A verified peer message.
    Peer,
    /// A background task's report.
    Tool,
    /// A harness note (`/goal <text>`'s and the like).
    System,
}

/// One prompt waiting behind the session's running turn.
///
/// Shown before its turn starts and gone once the turn drains it: the queue is
/// session state, not transcript history, so it rides the session's status and
/// never becomes a transcript record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubQueuedPrompt {
    /// Display text of the queued prompt (peer provenance included).
    pub text: String,
    /// Where the prompt came from.
    pub origin: HubQueuedOrigin,
}

/// One question open on the session: the entry the page's queue view draws.
///
/// An ask stays open from the host announcing it until it is answered or
/// withdrawn, which is session state, not transcript history — a question is
/// answerable long after the turn that asked it ended. `request_id` is the one
/// a [`HubCommand::AskReply`] names; `question` and `options` are bounded for
/// the copy in an [`HubEvent::AskQueue`], and the [`HubEvent::AskPrompt`] of the
/// same ask carries them in full.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubOpenAsk {
    pub request_id: String,
    pub question: String,
    pub options: Vec<String>,
}

/// Normalized live event streamed from a `hrdr` session to the hub.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HubEvent {
    UserMessage {
        text: String,
    },
    TextDelta {
        text: String,
    },
    ReasoningDelta {
        text: String,
    },
    ToolStart {
        id: String,
        name: String,
        args: String,
    },
    ToolOutput {
        id: String,
        chunk: String,
    },
    ToolEnd {
        id: String,
        name: String,
        result: String,
        ok: bool,
    },
    Notice {
        message: String,
    },
    StatusUpdate {
        run_state: HubRunState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        /// What is queued behind the running turn, in the order it will run.
        ///
        /// A snapshot, not a delta: every status states the whole queue, so an
        /// empty list (omitted from the JSON) drains what an earlier status put
        /// on the page, and a node that never sends it leaves the page as it
        /// was before the field existed.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        queued: Vec<HubQueuedPrompt>,
    },
    AskPrompt {
        request_id: String,
        question: String,
        options: Vec<String>,
    },
    /// The session's open ask queue, in the order the questions arrived.
    ///
    /// A snapshot, not a delta: every `AskQueue` states the whole queue, so an
    /// empty list (omitted from the JSON) drains what an earlier one put on the
    /// page. The queue is not tied to a turn — a queued question outlives the
    /// turn that asked it — so the page reads which questions are open from
    /// here rather than from the run state.
    AskQueue {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        asks: Vec<HubOpenAsk>,
    },
    TurnStart,
    TurnEnd {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Usage {
        prompt_tokens: u32,
        completion_tokens: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_cost_usd: Option<f64>,
    },
}

/// Event frame uploaded by a session to the hub.
///
/// `producer_epoch` identifies one client handle's upload stream and `seq`
/// counts its events from `1`; the hub assigns its own log sequence when it
/// accepts the event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubEventUpload {
    pub seq: u64,
    pub ts: u64,
    pub session_id: String,
    pub producer_epoch: String,
    pub event: HubEvent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

/// Sequenced envelope wrapping a [`HubEvent`] stored and streamed by the hub.
///
/// `seq` is the hub-assigned log sequence (starting at 1 per session record)
/// and `stream_epoch` identifies the hub record's log epoch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubEventEnvelope {
    pub seq: u64,
    pub stream_epoch: String,
    pub ts: u64,
    pub session_id: String,
    pub event: HubEvent,
    pub truncated: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Generate a random hub log/stream epoch as 32 lowercase hex characters.
pub fn generate_hub_epoch() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill(&mut bytes);
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// SSE resume cursor: a hub stream epoch plus the last received hub sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubStreamCursor {
    pub stream_epoch: String,
    pub seq: u64,
}

impl HubStreamCursor {
    /// Encode the cursor as `<stream_epoch>:<seq>` for `Last-Event-ID` / SSE `id`.
    pub fn encode(&self) -> String {
        format!("{}:{}", self.stream_epoch, self.seq)
    }

    /// Strictly parse `<32 lowercase hex stream_epoch>:<positive decimal seq>`.
    pub fn parse(raw: &str) -> Option<Self> {
        let (epoch, seq_raw) = raw.split_once(':')?;
        if epoch.len() != 32
            || !epoch
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return None;
        }
        if seq_raw.is_empty() || !seq_raw.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if seq_raw.len() > 1 && seq_raw.starts_with('0') {
            return None;
        }
        let seq: u64 = seq_raw.parse().ok()?;
        if seq == 0 {
            return None;
        }
        Some(Self {
            stream_epoch: epoch.to_string(),
            seq,
        })
    }
}

/// Out-of-band SSE control event emitted when a stream has a gap or resets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HubStreamControl {
    /// Events `from_seq..=to_seq` were evicted before this client could receive
    /// them; retained events from `oldest_seq` onward follow.
    Gap {
        stream_epoch: String,
        from_seq: u64,
        to_seq: u64,
        oldest_seq: Option<u64>,
        latest_seq: Option<u64>,
    },
    /// The client's cursor no longer applies (epoch mismatch or cursor ahead of
    /// the log); a full replay follows under `stream_epoch`.
    Reset {
        stream_epoch: String,
        oldest_seq: Option<u64>,
        latest_seq: Option<u64>,
    },
}

/// Validate a [`HubSessionRegistration`]'s metadata bounds.
pub fn validate_hub_registration(reg: &HubSessionRegistration) -> Result<(), String> {
    if reg.session_id.trim().is_empty() {
        return Err("session_id must not be empty".to_string());
    }
    validate_field_len(
        "session_id",
        &reg.session_id,
        HUB_REGISTRATION_SESSION_ID_MAX_BYTES,
    )?;
    validate_field_len(
        "session_name",
        &reg.session_name,
        HUB_REGISTRATION_SESSION_NAME_MAX_BYTES,
    )?;
    validate_field_len("machine", &reg.machine, HUB_REGISTRATION_MACHINE_MAX_BYTES)?;
    validate_field_len("cwd", &reg.cwd, HUB_REGISTRATION_CWD_MAX_BYTES)?;
    validate_field_len(
        "provider",
        &reg.provider,
        HUB_REGISTRATION_PROVIDER_MAX_BYTES,
    )?;
    validate_field_len("model", &reg.model, HUB_REGISTRATION_MODEL_MAX_BYTES)?;
    Ok(())
}

/// Validate a [`HubChildRegistration`]'s metadata bounds.
pub fn validate_hub_child_registration(reg: &HubChildRegistration) -> Result<(), String> {
    if !is_valid_child_id(&reg.child_id) {
        return Err(format!(
            "invalid child_id (must be 1..={HUB_CHILD_ID_MAX_BYTES} ASCII alphanumeric, '-' or '_')"
        ));
    }
    validate_field_len("label", &reg.label, HUB_CHILD_LABEL_MAX_BYTES)?;
    validate_field_len(
        "provider",
        &reg.provider,
        HUB_REGISTRATION_PROVIDER_MAX_BYTES,
    )?;
    validate_field_len("model", &reg.model, HUB_REGISTRATION_MODEL_MAX_BYTES)?;
    Ok(())
}

fn validate_field_len(name: &str, value: &str, max_bytes: usize) -> Result<(), String> {
    if value.len() > max_bytes {
        return Err(format!(
            "{name} exceeds {max_bytes} byte limit ({} bytes)",
            value.len()
        ));
    }
    Ok(())
}

fn is_valid_bounded_token(value: &str, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether `epoch` is an acceptable client producer epoch identifier: a
/// non-empty bounded ASCII token (generated epochs are 32 lowercase hex).
pub fn is_valid_producer_epoch(epoch: &str) -> bool {
    is_valid_bounded_token(epoch, HUB_PRODUCER_EPOCH_MAX_BYTES)
}

/// Whether `id` is an acceptable child session identifier: a non-empty bounded
/// ASCII token (never a filesystem path).
pub fn is_valid_child_id(id: &str) -> bool {
    is_valid_bounded_token(id, HUB_CHILD_ID_MAX_BYTES)
}

/// Validate a [`HubEventUpload`]'s metadata and sequence number.
pub fn validate_hub_event_upload(upload: &HubEventUpload) -> Result<(), String> {
    if upload.seq == 0 || upload.seq > HUB_PRODUCER_SEQ_MAX {
        return Err(format!(
            "upload seq {} outside 1..={HUB_PRODUCER_SEQ_MAX}",
            upload.seq
        ));
    }
    if !is_valid_producer_epoch(&upload.producer_epoch) {
        return Err(format!(
            "invalid producer_epoch (must be 1..={HUB_PRODUCER_EPOCH_MAX_BYTES} ASCII \
             alphanumeric, '-' or '_')"
        ));
    }
    if upload.session_id.trim().is_empty() {
        return Err("session_id must not be empty".to_string());
    }
    validate_field_len(
        "session_id",
        &upload.session_id,
        HUB_REGISTRATION_SESSION_ID_MAX_BYTES,
    )?;
    if let Some(child_id) = &upload.child_id
        && !is_valid_child_id(child_id)
    {
        return Err(format!(
            "invalid child_id (must be 1..={HUB_CHILD_ID_MAX_BYTES} ASCII alphanumeric, '-' or '_')"
        ));
    }
    Ok(())
}

/// Bound every variable-length field of `event` to the protocol limits.
///
/// Truncated strings end with the visible marker counted inside their byte cap
/// and remain valid UTF-8. Returns `(bounded_event, any_truncated)`; applying it
/// again to a bounded event is a no-op reporting `false`.
pub fn bound_hub_event(event: HubEvent) -> (HubEvent, bool) {
    let mut truncated = false;
    let bounded = match event {
        HubEvent::UserMessage { text } => HubEvent::UserMessage {
            text: bound_text(text, HUB_EVENT_TEXT_MAX_BYTES, &mut truncated),
        },
        HubEvent::TextDelta { text } => HubEvent::TextDelta {
            text: bound_text(text, HUB_EVENT_TEXT_MAX_BYTES, &mut truncated),
        },
        HubEvent::ReasoningDelta { text } => HubEvent::ReasoningDelta {
            text: bound_text(text, HUB_EVENT_TEXT_MAX_BYTES, &mut truncated),
        },
        HubEvent::ToolStart { id, name, args } => HubEvent::ToolStart {
            id: bound_text(id, HUB_EVENT_SHORT_FIELD_MAX_BYTES, &mut truncated),
            name: bound_text(name, HUB_EVENT_SHORT_FIELD_MAX_BYTES, &mut truncated),
            args: bound_text(args, HUB_EVENT_TEXT_MAX_BYTES, &mut truncated),
        },
        HubEvent::ToolOutput { id, chunk } => HubEvent::ToolOutput {
            id: bound_text(id, HUB_EVENT_SHORT_FIELD_MAX_BYTES, &mut truncated),
            chunk: bound_text(chunk, HUB_EVENT_TEXT_MAX_BYTES, &mut truncated),
        },
        HubEvent::ToolEnd {
            id,
            name,
            result,
            ok,
        } => HubEvent::ToolEnd {
            id: bound_text(id, HUB_EVENT_SHORT_FIELD_MAX_BYTES, &mut truncated),
            name: bound_text(name, HUB_EVENT_SHORT_FIELD_MAX_BYTES, &mut truncated),
            result: bound_text(result, HUB_EVENT_TEXT_MAX_BYTES, &mut truncated),
            ok,
        },
        HubEvent::Notice { message } => HubEvent::Notice {
            message: bound_text(message, HUB_EVENT_TEXT_MAX_BYTES, &mut truncated),
        },
        HubEvent::StatusUpdate {
            run_state,
            detail,
            mut queued,
        } => {
            if queued.len() > HUB_EVENT_QUEUED_PROMPTS_MAX {
                queued.truncate(HUB_EVENT_QUEUED_PROMPTS_MAX);
                truncated = true;
            }
            let queued = queued
                .into_iter()
                .map(|prompt| HubQueuedPrompt {
                    text: bound_text(
                        prompt.text,
                        HUB_EVENT_QUEUED_PROMPT_MAX_BYTES,
                        &mut truncated,
                    ),
                    origin: prompt.origin,
                })
                .collect();
            HubEvent::StatusUpdate {
                run_state,
                detail: detail
                    .map(|detail| bound_text(detail, HUB_EVENT_TEXT_MAX_BYTES, &mut truncated)),
                queued,
            }
        }
        HubEvent::AskPrompt {
            request_id,
            question,
            options,
        } => {
            let ask = bound_ask(
                request_id,
                question,
                options,
                HUB_EVENT_TEXT_MAX_BYTES,
                HUB_EVENT_OPTION_MAX_BYTES,
                &mut truncated,
            );
            HubEvent::AskPrompt {
                request_id: ask.request_id,
                question: ask.question,
                options: ask.options,
            }
        }
        HubEvent::AskQueue { mut asks } => {
            if asks.len() > HUB_EVENT_OPEN_ASKS_MAX {
                asks.truncate(HUB_EVENT_OPEN_ASKS_MAX);
                truncated = true;
            }
            let asks = asks
                .into_iter()
                .map(|ask| {
                    bound_ask(
                        ask.request_id,
                        ask.question,
                        ask.options,
                        HUB_EVENT_OPEN_ASK_QUESTION_MAX_BYTES,
                        HUB_EVENT_OPEN_ASK_OPTION_MAX_BYTES,
                        &mut truncated,
                    )
                })
                .collect();
            HubEvent::AskQueue { asks }
        }
        HubEvent::TurnStart => HubEvent::TurnStart,
        HubEvent::TurnEnd { error } => HubEvent::TurnEnd {
            error: error.map(|error| bound_text(error, HUB_EVENT_TEXT_MAX_BYTES, &mut truncated)),
        },
        HubEvent::Usage {
            prompt_tokens,
            completion_tokens,
            cost_usd,
            session_cost_usd,
        } => HubEvent::Usage {
            prompt_tokens,
            completion_tokens,
            cost_usd,
            session_cost_usd,
        },
    };
    (bounded, truncated)
}

fn bound_text(value: String, max_bytes: usize, truncated: &mut bool) -> String {
    let (bounded, was_truncated) = truncate_utf8_with_marker(value, max_bytes);
    *truncated |= was_truncated;
    bounded
}

/// Bound one ask's fields: the request id to
/// [`HUB_EVENT_SHORT_FIELD_MAX_BYTES`], the question to `question_cap`, and its
/// options to [`HUB_EVENT_OPTIONS_MAX`] of at most `option_cap` bytes each.
fn bound_ask(
    request_id: String,
    question: String,
    mut options: Vec<String>,
    question_cap: usize,
    option_cap: usize,
    truncated: &mut bool,
) -> HubOpenAsk {
    if options.len() > HUB_EVENT_OPTIONS_MAX {
        options.truncate(HUB_EVENT_OPTIONS_MAX);
        *truncated = true;
    }
    HubOpenAsk {
        request_id: bound_text(request_id, HUB_EVENT_SHORT_FIELD_MAX_BYTES, truncated),
        question: bound_text(question, question_cap, truncated),
        options: options
            .into_iter()
            .map(|option| bound_text(option, option_cap, truncated))
            .collect(),
    }
}

/// Truncate `value` to at most `max_bytes` bytes, UTF-8-safely, appending the
/// visible truncation marker inside the cap when possible.
///
/// Caps at or below the marker's byte length cannot fit the whole marker: they
/// return a valid UTF-8 prefix of the marker (possibly empty) still bounded by
/// `max_bytes`. Protocol field caps are always larger than the marker.
fn truncate_utf8_with_marker(value: String, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value, false);
    }
    let marker = HUB_EVENT_TRUNCATION_MARKER;
    if max_bytes <= marker.len() {
        let mut end = max_bytes;
        while end > 0 && !marker.is_char_boundary(end) {
            end -= 1;
        }
        return (marker[..end].to_string(), true);
    }
    let budget = max_bytes - marker.len();
    let mut end = budget;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    let mut bounded = String::with_capacity(end + marker.len());
    bounded.push_str(&value[..end]);
    bounded.push_str(marker);
    (bounded, true)
}

/// Authenticated user control command sent from the hub to a `hrdr` session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HubCommand {
    Prompt {
        text: String,
    },
    Cancel,
    AskReply {
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option: Option<usize>,
        #[serde(default)]
        chat_about_it: bool,
    },
}

/// Reason a [`SignedHubCommand`] failed cryptographic or freshness verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubCommandError {
    UnsupportedVersion(u32),
    InvalidRequestId,
    EmptySessionId,
    ClockSkew { ts: u64, now: u64, max_skew: u64 },
    InvalidPublicKey(String),
    FingerprintMismatch { expected: String, actual: String },
    InvalidSignature(String),
    SignatureVerificationFailed,
}

impl fmt::Display for HubCommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedVersion(v) => {
                write!(
                    f,
                    "unsupported hub command version {v} (expected {HUB_PROTOCOL_VERSION})"
                )
            }
            Self::InvalidRequestId => write!(f, "invalid or empty request_id"),
            Self::EmptySessionId => write!(f, "empty session_id"),
            Self::ClockSkew { ts, now, max_skew } => {
                write!(
                    f,
                    "hub command timestamp {ts} outside allowed clock skew ({max_skew}s from {now})"
                )
            }
            Self::InvalidPublicKey(msg) => write!(f, "invalid hub_public_key: {msg}"),
            Self::FingerprintMismatch { expected, actual } => {
                write!(
                    f,
                    "hub fingerprint mismatch: expected {expected}, got {actual}"
                )
            }
            Self::InvalidSignature(msg) => write!(f, "invalid signature encoding: {msg}"),
            Self::SignatureVerificationFailed => {
                write!(f, "hub command Ed25519 signature verification failed")
            }
        }
    }
}

impl std::error::Error for HubCommandError {}

/// Ed25519-signed control command sent from the hub to a `hrdr` session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedHubCommand {
    pub version: u32,
    pub request_id: String,
    pub ts: u64,
    pub session_id: String,
    pub command: HubCommand,
    pub hub_public_key: String,
    pub signature: String,
}

impl SignedHubCommand {
    /// Construct and sign a [`SignedHubCommand`] with `hub_key`.
    pub fn new_signed(
        hub_key: &InstallKey,
        request_id: impl Into<String>,
        ts: u64,
        session_id: impl Into<String>,
        command: HubCommand,
    ) -> Self {
        let mut cmd = Self {
            version: HUB_PROTOCOL_VERSION,
            request_id: request_id.into(),
            ts,
            session_id: session_id.into(),
            command,
            hub_public_key: String::new(),
            signature: String::new(),
        };
        cmd.sign(hub_key);
        cmd
    }

    /// Populate `version`, `hub_public_key`, and `signature` using `hub_key`.
    pub fn sign(&mut self, hub_key: &InstallKey) {
        self.version = HUB_PROTOCOL_VERSION;
        self.hub_public_key = hub_key.public_key_b64();
        let bytes = hub_command_signing_bytes(self);
        let sig = hub_key.sign_bytes(&bytes);
        self.signature = STANDARD.encode(sig);
    }

    /// Verify version, timestamp freshness, pinned hub fingerprint, and Ed25519
    /// signature against `expected_hub_fingerprint` using current wall-clock time.
    pub fn verify(
        &self,
        expected_hub_fingerprint: &str,
        max_skew_secs: u64,
    ) -> Result<(), HubCommandError> {
        self.verify_at(expected_hub_fingerprint, unix_now_secs(), max_skew_secs)
    }

    /// Deterministic variant of [`Self::verify`] accepting an explicit `now_secs`.
    pub fn verify_at(
        &self,
        expected_hub_fingerprint: &str,
        now_secs: u64,
        max_skew_secs: u64,
    ) -> Result<(), HubCommandError> {
        if self.version != HUB_PROTOCOL_VERSION {
            return Err(HubCommandError::UnsupportedVersion(self.version));
        }
        if !is_valid_request_id(&self.request_id) {
            return Err(HubCommandError::InvalidRequestId);
        }
        if self.session_id.trim().is_empty() {
            return Err(HubCommandError::EmptySessionId);
        }
        if self.ts.abs_diff(now_secs) > max_skew_secs {
            return Err(HubCommandError::ClockSkew {
                ts: self.ts,
                now: now_secs,
                max_skew: max_skew_secs,
            });
        }
        let pk_raw = STANDARD
            .decode(&self.hub_public_key)
            .map_err(|e| HubCommandError::InvalidPublicKey(e.to_string()))?;
        let pk_bytes: [u8; PUBLIC_KEY_LENGTH] = pk_raw.try_into().map_err(|_| {
            HubCommandError::InvalidPublicKey("must decode to 32 bytes".to_string())
        })?;
        let verifying_key = VerifyingKey::from_bytes(&pk_bytes)
            .map_err(|e| HubCommandError::InvalidPublicKey(e.to_string()))?;

        let actual_fp = fingerprint_from_bytes(&pk_bytes);
        if actual_fp != expected_hub_fingerprint {
            return Err(HubCommandError::FingerprintMismatch {
                expected: expected_hub_fingerprint.to_string(),
                actual: actual_fp,
            });
        }

        let sig_raw = STANDARD
            .decode(&self.signature)
            .map_err(|e| HubCommandError::InvalidSignature(e.to_string()))?;
        let sig_bytes: [u8; SIGNATURE_LENGTH] = sig_raw.try_into().map_err(|_| {
            HubCommandError::InvalidSignature("must decode to 64 bytes".to_string())
        })?;
        let signature = Signature::from_bytes(&sig_bytes);

        let signing_bytes = hub_command_signing_bytes(self);
        verifying_key
            .verify_strict(&signing_bytes, &signature)
            .map_err(|_| HubCommandError::SignatureVerificationFailed)
    }
}

fn push_len_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
    let len = u32::try_from(bytes.len()).expect("signing field fits in u32");
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
}

fn hub_command_signing_bytes(cmd: &SignedHubCommand) -> Vec<u8> {
    hub_command_signing_bytes_for_domain(cmd, HUB_COMMAND_DOMAIN)
}

fn hub_command_signing_bytes_for_domain(cmd: &SignedHubCommand, domain: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(domain);
    out.extend_from_slice(&cmd.version.to_be_bytes());
    push_len_prefixed(&mut out, cmd.request_id.as_bytes());
    out.extend_from_slice(&cmd.ts.to_be_bytes());
    push_len_prefixed(&mut out, cmd.session_id.as_bytes());
    push_len_prefixed(&mut out, cmd.hub_public_key.as_bytes());
    match &cmd.command {
        HubCommand::Prompt { text } => {
            out.push(1);
            push_len_prefixed(&mut out, text.as_bytes());
        }
        // Tag 2 signed the removed `steer` command; it stays unused so no
        // later command signs the same bytes under a different meaning.
        HubCommand::Cancel => {
            out.push(3);
        }
        HubCommand::AskReply {
            request_id,
            option,
            chat_about_it,
        } => {
            out.push(4);
            push_len_prefixed(&mut out, request_id.as_bytes());
            match option {
                Some(idx) => {
                    out.push(1);
                    out.extend_from_slice(&(*idx as u64).to_be_bytes());
                }
                None => out.push(0),
            }
            out.push(u8::from(*chat_about_it));
        }
    }
    out
}

/// Top-level JSON frame exchanged over an encrypted hub Noise IK connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HubFrame {
    Register(HubSessionRegistration),
    Heartbeat {
        session_id: String,
        run_state: HubRunState,
        ts: u64,
    },
    Event(HubEventUpload),
    ChildRegister(HubChildRegistration),
    ChildRetire {
        child_id: String,
    },
    /// The client finished sending its current child retire/register batch on
    /// this connection; detached children not re-registered may be reclaimed.
    ChildSyncComplete,
    Command(SignedHubCommand),
    CommandAck {
        request_id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The hub accepted the connection's initial node registration; the client
    /// reports `Connected` and resets reconnect backoff only after receiving it.
    RegisterAccepted,
    /// The hub refused a node registration (invalid metadata or connected
    /// session cap reached); the hub closes the link after sending this frame.
    RegisterRejected {
        reason: String,
    },
}

/// Encrypted read half of a Noise IK hub connection.
pub struct HubNoiseReader {
    reader: OwnedReadHalf,
    transport: Arc<snow::StatelessTransportState>,
    nonce: u64,
    plain_buf: NoiseBuffer,
}

/// Encrypted write half of a Noise IK hub connection.
pub struct HubNoiseWriter {
    writer: OwnedWriteHalf,
    transport: Arc<snow::StatelessTransportState>,
    nonce: u64,
    cipher_buf: NoiseBuffer,
}

/// Full-duplex Noise IK stream for `hrdr` ↔ `hrdr hub` connections.
///
/// Backed by [`snow::StatelessTransportState`] + split TCP halves so callers
/// can either read/write sequentially on [`HubNoiseStream`] or call
/// [`Self::into_split`] to run independent reader and writer tasks without
/// risking mid-frame cancellation corruption.
pub struct HubNoiseStream {
    reader: HubNoiseReader,
    writer: HubNoiseWriter,
}

impl HubNoiseStream {
    fn from_handshake(stream: TcpStream, handshake: snow::HandshakeState) -> io::Result<Self> {
        let transport = Arc::new(
            handshake
                .into_stateless_transport_mode()
                .map_err(noise_err)?,
        );
        let (read_half, write_half) = stream.into_split();
        Ok(Self {
            reader: HubNoiseReader {
                reader: read_half,
                transport: Arc::clone(&transport),
                nonce: 0,
                plain_buf: NoiseBuffer::new(),
            },
            writer: HubNoiseWriter {
                writer: write_half,
                transport,
                nonce: 0,
                cipher_buf: NoiseBuffer::new(),
            },
        })
    }

    /// Split into independent read and write halves for concurrent full-duplex I/O.
    pub fn into_split(self) -> (HubNoiseReader, HubNoiseWriter) {
        (self.reader, self.writer)
    }

    /// Encrypt and write one [`HubFrame`] within `deadline`.
    pub async fn write_frame(&mut self, frame: &HubFrame, deadline: Duration) -> io::Result<()> {
        write_hub_frame(&mut self.writer, frame, deadline).await
    }

    /// Read and decrypt one [`HubFrame`] within `deadline`.
    pub async fn read_frame(&mut self, deadline: Duration) -> io::Result<HubFrame> {
        read_hub_frame(&mut self.reader, deadline).await
    }
}

impl HubNoiseWriter {
    /// Encrypt and send one logical byte frame, chunked across Noise transport
    /// messages, enforcing [`HUB_FRAME_MAX_BYTES`] before touching the socket.
    pub async fn write_bytes(&mut self, payload: &[u8], deadline: Duration) -> io::Result<()> {
        if payload.len() > HUB_FRAME_MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hub frame exceeds byte limit",
            ));
        }
        let total_len = u32::try_from(payload.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "hub frame length overflow")
        })?;

        timeout(deadline, async {
            let cipher_buf = self.cipher_buf.as_mut();
            let first_payload_len = payload
                .len()
                .min(NOISE_CHUNK_MAX_BYTES - LENGTH_PREFIX_BYTES);
            let mut first_plain = Vec::with_capacity(LENGTH_PREFIX_BYTES + first_payload_len);
            first_plain.extend_from_slice(&total_len.to_be_bytes());
            first_plain.extend_from_slice(&payload[..first_payload_len]);

            let next_nonce = self
                .nonce
                .checked_add(1)
                .ok_or_else(|| io::Error::other("hub noise send nonce exhausted"))?;
            let n = self
                .transport
                .write_message(self.nonce, &first_plain, cipher_buf)
                .map_err(noise_err)?;
            self.nonce = next_nonce;
            write_raw_frame_inner(&mut self.writer, &cipher_buf[..n], NOISE_MESSAGE_MAX_BYTES)
                .await?;

            let mut offset = first_payload_len;
            while offset < payload.len() {
                let end = (offset + NOISE_CHUNK_MAX_BYTES).min(payload.len());
                let next_nonce = self
                    .nonce
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("hub noise send nonce exhausted"))?;
                let n = self
                    .transport
                    .write_message(self.nonce, &payload[offset..end], cipher_buf)
                    .map_err(noise_err)?;
                self.nonce = next_nonce;
                write_raw_frame_inner(&mut self.writer, &cipher_buf[..n], NOISE_MESSAGE_MAX_BYTES)
                    .await?;
                offset = end;
            }
            Ok(())
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out writing hub frame"))?
    }
}

impl HubNoiseReader {
    /// Receive and decrypt one logical byte frame, enforcing [`HUB_FRAME_MAX_BYTES`]
    /// before allocating the reassembly buffer.
    pub async fn read_bytes(&mut self, deadline: Option<Duration>) -> io::Result<Vec<u8>> {
        let fut = async {
            let plain_buf = self.plain_buf.as_mut();
            let first_raw = read_raw_frame_inner(&mut self.reader, NOISE_MESSAGE_MAX_BYTES).await?;
            let next_nonce = self
                .nonce
                .checked_add(1)
                .ok_or_else(|| io::Error::other("hub noise recv nonce exhausted"))?;
            let first_len = self
                .transport
                .read_message(self.nonce, &first_raw, plain_buf)
                .map_err(noise_err)?;
            self.nonce = next_nonce;
            if first_len < LENGTH_PREFIX_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated hub frame header",
                ));
            }
            let total_len = u32::from_be_bytes(
                plain_buf[..LENGTH_PREFIX_BYTES]
                    .try_into()
                    .expect("slice length matches 4-byte prefix"),
            ) as usize;
            if total_len > HUB_FRAME_MAX_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "hub frame exceeds byte limit",
                ));
            }
            let first_data = &plain_buf[LENGTH_PREFIX_BYTES..first_len];
            if first_data.len() > total_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "hub frame chunk exceeds declared length",
                ));
            }

            let mut out = Vec::with_capacity(total_len);
            out.extend_from_slice(first_data);
            while out.len() < total_len {
                let raw = read_raw_frame_inner(&mut self.reader, NOISE_MESSAGE_MAX_BYTES).await?;
                let next_nonce = self
                    .nonce
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("hub noise recv nonce exhausted"))?;
                let n = self
                    .transport
                    .read_message(self.nonce, &raw, plain_buf)
                    .map_err(noise_err)?;
                self.nonce = next_nonce;
                if n == 0 || out.len() + n > total_len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "malformed hub frame continuation chunk",
                    ));
                }
                out.extend_from_slice(&plain_buf[..n]);
            }
            Ok(out)
        };

        match deadline {
            Some(d) => timeout(d, fut).await.map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "timed out reading hub frame")
            })?,
            None => fut.await,
        }
    }
}

/// Perform the initiator (session) side of a Noise IK handshake to the hub,
/// pinning the hub's 32-byte X25519 static public key.
pub async fn noise_connect_to_hub(
    mut stream: TcpStream,
    local_keypair: &NoiseKeypair,
    hub_noise_public_key: &[u8; NOISE_KEY_LENGTH],
    deadline: Duration,
) -> io::Result<HubNoiseStream> {
    let mut handshake = snow::Builder::new(noise_params())
        .local_private_key(&local_keypair.private)
        .map_err(noise_err)?
        .remote_public_key(hub_noise_public_key)
        .map_err(noise_err)?
        .prologue(HUB_NOISE_PROLOGUE)
        .map_err(noise_err)?
        .build_initiator()
        .map_err(noise_err)?;

    let mut buf = vec![0u8; NOISE_MESSAGE_MAX_BYTES];
    let n = handshake.write_message(&[], &mut buf).map_err(noise_err)?;
    write_raw_frame(&mut stream, &buf[..n], NOISE_MESSAGE_MAX_BYTES, deadline).await?;

    let response = read_raw_frame(&mut stream, NOISE_MESSAGE_MAX_BYTES, deadline).await?;
    handshake
        .read_message(&response, &mut buf)
        .map_err(noise_err)?;

    HubNoiseStream::from_handshake(stream, handshake)
}

/// Perform the responder (hub) side of a Noise IK handshake with a connecting
/// `hrdr` node, refusing any node for which `is_allowed` returns `false`.
pub async fn noise_accept_node(
    mut stream: TcpStream,
    hub_keypair: &NoiseKeypair,
    is_allowed: impl FnOnce(&[u8; NOISE_KEY_LENGTH]) -> bool,
    deadline: Duration,
) -> io::Result<(HubNoiseStream, [u8; NOISE_KEY_LENGTH])> {
    let mut handshake = snow::Builder::new(noise_params())
        .local_private_key(&hub_keypair.private)
        .map_err(noise_err)?
        .prologue(HUB_NOISE_PROLOGUE)
        .map_err(noise_err)?
        .build_responder()
        .map_err(noise_err)?;

    let mut buf = vec![0u8; NOISE_MESSAGE_MAX_BYTES];
    let msg1 = read_raw_frame(&mut stream, NOISE_MESSAGE_MAX_BYTES, deadline).await?;
    handshake.read_message(&msg1, &mut buf).map_err(noise_err)?;

    let remote_static: [u8; NOISE_KEY_LENGTH] = handshake
        .get_remote_static()
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "missing remote Noise static key",
            )
        })?;
    if !is_allowed(&remote_static) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unpinned remote node Noise static key",
        ));
    }

    let n = handshake.write_message(&[], &mut buf).map_err(noise_err)?;
    write_raw_frame(&mut stream, &buf[..n], NOISE_MESSAGE_MAX_BYTES, deadline).await?;

    let noise_stream = HubNoiseStream::from_handshake(stream, handshake)?;
    Ok((noise_stream, remote_static))
}

/// Serialize, encrypt, and send a [`HubFrame`] over `writer`.
pub async fn write_hub_frame(
    writer: &mut HubNoiseWriter,
    frame: &HubFrame,
    deadline: Duration,
) -> io::Result<()> {
    let bytes =
        serde_json::to_vec(frame).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    writer.write_bytes(&bytes, deadline).await
}

/// Receive, decrypt, and deserialize a [`HubFrame`] from `reader`.
pub async fn read_hub_frame(
    reader: &mut HubNoiseReader,
    deadline: Duration,
) -> io::Result<HubFrame> {
    let bytes = reader.read_bytes(Some(deadline)).await?;
    serde_json::from_slice(&bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Receive, decrypt, and deserialize a [`HubFrame`] from `reader` without an
/// idle read timeout (for persistent streaming connections).
pub(crate) async fn read_hub_frame_unbounded(reader: &mut HubNoiseReader) -> io::Result<HubFrame> {
    let bytes = reader.read_bytes(None).await?;
    serde_json::from_slice(&bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::identity::DEFAULT_CLOCK_SKEW_SECS;

    #[test]
    fn the_failed_turn_note_begins_as_the_page_expects() {
        // The page has its own copy, checked against the same words in
        // `web/hub/tests/stream-core.test.js`.
        assert_eq!(HUB_FAILED_TURN_NOTE_PREFIX, "failed turn:");
    }

    #[test]
    fn the_protocol_version_binds_the_prologue_and_command_domain() {
        // Pinned with docs/remote-control.md: a bump renames all three, so a hub
        // and a node of different builds refuse each other at the handshake
        // rather than failing on a field one of them cannot read.
        assert_eq!(HUB_PROTOCOL_VERSION, 7);
        assert_eq!(HUB_NOISE_PROLOGUE, b"hrdr-hub-v7");
        assert_eq!(HUB_COMMAND_DOMAIN, b"hrdr-hub-command-v7\0");
    }

    #[test]
    fn queued_prompt_origins_serialize_as_the_page_expects() {
        // The page words its badge from these names (`queuedBadgeLabel` in
        // `web/hub/src/lib/queued-prompts.js`), checked against the same words
        // in `web/hub/tests/queued-prompts.test.js`.
        for (origin, name) in [
            (HubQueuedOrigin::User, "user"),
            (HubQueuedOrigin::Orchestrator, "orchestrator"),
            (HubQueuedOrigin::Peer, "peer"),
            (HubQueuedOrigin::Tool, "tool"),
            (HubQueuedOrigin::System, "system"),
        ] {
            assert_eq!(
                serde_json::to_string(&origin).expect("serialize origin"),
                format!("\"{name}\"")
            );
            assert_eq!(
                serde_json::from_str::<HubQueuedOrigin>(&format!("\"{name}\"")).expect("parse"),
                origin
            );
        }
    }

    #[test]
    fn a_status_carries_its_whole_queue_and_omits_an_empty_one() {
        let queued = vec![
            HubQueuedPrompt {
                text: "typed mid-turn".to_string(),
                origin: HubQueuedOrigin::User,
            },
            HubQueuedPrompt {
                text: "from a peer".to_string(),
                origin: HubQueuedOrigin::Peer,
            },
        ];
        let status = HubEvent::StatusUpdate {
            run_state: HubRunState::Running,
            detail: None,
            queued: queued.clone(),
        };
        let json = serde_json::to_string(&status).expect("serialize status");
        assert!(
            json.contains("\"queued\":["),
            "a non-empty queue reaches the hub: {json}"
        );
        assert_eq!(
            serde_json::from_str::<HubEvent>(&json).expect("parse status"),
            status
        );

        // An empty queue is omitted from the JSON, so a hub and node that never
        // heard of the field read the same status as before it existed, and a
        // status without the field drains the page's queue.
        let drained = HubEvent::StatusUpdate {
            run_state: HubRunState::Running,
            detail: None,
            queued: Vec::new(),
        };
        let json = serde_json::to_string(&drained).expect("serialize status");
        assert!(
            !json.contains("queued"),
            "an empty queue is omitted: {json}"
        );
        let HubEvent::StatusUpdate { queued, .. } =
            serde_json::from_str::<HubEvent>(r#"{"kind":"status_update","run_state":"idle"}"#)
                .expect("a status without the field parses")
        else {
            panic!("expected a status update");
        };
        assert!(queued.is_empty());
    }

    #[test]
    fn an_ask_queue_states_the_whole_queue_and_an_empty_one_drains_it() {
        // The page reads which questions are open from the last `ask_queue` it
        // saw (`openAsksFrom` in `web/hub/src/lib/ask-queue.js`), so the event
        // names its entries the way the page reads them and an empty queue —
        // omitted from the JSON — is a queue with nothing open.
        let open = HubEvent::AskQueue {
            asks: vec![
                HubOpenAsk {
                    request_id: "ask-1".to_string(),
                    question: "Pick one".to_string(),
                    options: vec!["A".to_string(), "B".to_string()],
                },
                HubOpenAsk {
                    request_id: "ask-2".to_string(),
                    question: "And this?".to_string(),
                    options: Vec::new(),
                },
            ],
        };
        let json = serde_json::to_string(&open).expect("serialize ask queue");
        assert!(
            json.contains("\"kind\":\"ask_queue\""),
            "the event kind the page dispatches on: {json}"
        );
        assert_eq!(
            serde_json::from_str::<HubEvent>(&json).expect("parse ask queue"),
            open
        );

        let drained = HubEvent::AskQueue { asks: Vec::new() };
        let json = serde_json::to_string(&drained).expect("serialize ask queue");
        assert!(!json.contains("asks"), "an empty queue is omitted: {json}");
        let HubEvent::AskQueue { asks } =
            serde_json::from_str::<HubEvent>(r#"{"kind":"ask_queue"}"#)
                .expect("an ask queue without the field parses")
        else {
            panic!("expected an ask queue");
        };
        assert!(asks.is_empty());
    }

    #[test]
    fn bound_hub_event_caps_open_asks() {
        let asks: Vec<HubOpenAsk> = (0..HUB_EVENT_OPEN_ASKS_MAX + 4)
            .map(|i| HubOpenAsk {
                request_id: format!(
                    "ask-{i}-{}",
                    "r".repeat(HUB_EVENT_SHORT_FIELD_MAX_BYTES * 2)
                ),
                question: format!(
                    "question-{i}-{}",
                    "q".repeat(HUB_EVENT_OPEN_ASK_QUESTION_MAX_BYTES * 2)
                ),
                options: vec![
                    "o".repeat(HUB_EVENT_OPEN_ASK_OPTION_MAX_BYTES * 2);
                    HUB_EVENT_OPTIONS_MAX + 2
                ],
            })
            .collect();
        let (bounded, truncated) = bound_hub_event(HubEvent::AskQueue { asks });
        assert!(truncated, "the queue was cut");
        let HubEvent::AskQueue { asks } = bounded else {
            panic!("expected an ask queue");
        };
        assert_eq!(asks.len(), HUB_EVENT_OPEN_ASKS_MAX);
        for ask in &asks {
            assert_eq!(ask.request_id.len(), HUB_EVENT_SHORT_FIELD_MAX_BYTES);
            assert_eq!(
                ask.question.len(),
                HUB_EVENT_OPEN_ASK_QUESTION_MAX_BYTES,
                "the question is bounded to the queue's cap"
            );
            assert_eq!(ask.options.len(), HUB_EVENT_OPTIONS_MAX);
            for option in &ask.options {
                assert_eq!(option.len(), HUB_EVENT_OPEN_ASK_OPTION_MAX_BYTES);
            }
        }
    }

    #[test]
    fn bound_hub_event_caps_queued_prompts() {
        let queued: Vec<HubQueuedPrompt> = (0..HUB_EVENT_QUEUED_PROMPTS_MAX + 4)
            .map(|i| HubQueuedPrompt {
                text: format!(
                    "prompt-{i}-{}",
                    "x".repeat(HUB_EVENT_QUEUED_PROMPT_MAX_BYTES * 2)
                ),
                origin: HubQueuedOrigin::User,
            })
            .collect();
        let (bounded, truncated) = bound_hub_event(HubEvent::StatusUpdate {
            run_state: HubRunState::Running,
            detail: None,
            queued,
        });
        assert!(truncated, "the queue was cut");
        let HubEvent::StatusUpdate { queued, .. } = bounded else {
            panic!("expected a status update");
        };
        assert_eq!(queued.len(), HUB_EVENT_QUEUED_PROMPTS_MAX);
        for prompt in &queued {
            assert_eq!(prompt.text.len(), HUB_EVENT_QUEUED_PROMPT_MAX_BYTES);
            assert!(prompt.text.ends_with("…[truncated]"));
        }
        let (again, truncated_again) = bound_hub_event(HubEvent::StatusUpdate {
            run_state: HubRunState::Running,
            detail: None,
            queued: queued.clone(),
        });
        assert!(!truncated_again, "a bounded queue bounds to itself");
        assert_eq!(
            again,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Running,
                detail: None,
                queued,
            }
        );
    }

    #[test]
    fn signed_hub_command_verifies_valid_signature_and_rejects_wrong_fingerprint_or_tampering() {
        let hub_key = InstallKey::generate();
        let other_key = InstallKey::generate();
        let now = 1_700_000_000u64;

        let cmd = SignedHubCommand::new_signed(
            &hub_key,
            "0123456789abcdef0123456789abcdef",
            now,
            "sess-1",
            HubCommand::Prompt {
                text: "run tests".to_string(),
            },
        );

        // Valid signature + matching fingerprint passes.
        cmd.verify_at(&hub_key.fingerprint(), now, DEFAULT_CLOCK_SKEW_SECS)
            .expect("valid signed hub command should verify");

        // Wrong expected fingerprint is refused.
        let err = cmd
            .verify_at(&other_key.fingerprint(), now, DEFAULT_CLOCK_SKEW_SECS)
            .unwrap_err();
        assert!(
            matches!(err, HubCommandError::FingerprintMismatch { .. }),
            "expected FingerprintMismatch, got {err:?}"
        );

        // Tampered command payload is refused.
        let mut tampered_payload = cmd.clone();
        tampered_payload.command = HubCommand::Prompt {
            text: "rm -rf /".to_string(),
        };
        assert_eq!(
            tampered_payload
                .verify_at(&hub_key.fingerprint(), now, DEFAULT_CLOCK_SKEW_SECS)
                .unwrap_err(),
            HubCommandError::SignatureVerificationFailed
        );

        // Tampered session_id is refused.
        let mut tampered_session = cmd.clone();
        tampered_session.session_id = "sess-2".to_string();
        assert_eq!(
            tampered_session
                .verify_at(&hub_key.fingerprint(), now, DEFAULT_CLOCK_SKEW_SECS)
                .unwrap_err(),
            HubCommandError::SignatureVerificationFailed
        );

        // Stale timestamp outside clock skew is refused.
        assert!(matches!(
            cmd.verify_at(
                &hub_key.fingerprint(),
                now + DEFAULT_CLOCK_SKEW_SECS + 1,
                DEFAULT_CLOCK_SKEW_SECS
            ),
            Err(HubCommandError::ClockSkew { .. })
        ));
    }

    #[test]
    fn protocol_v7_rejects_older_versions_and_signing_domains() {
        let hub_key = InstallKey::generate();
        let now = 1_700_000_000u64;
        let cmd = SignedHubCommand::new_signed(
            &hub_key,
            "0123456789abcdef0123456789abcdef",
            now,
            "sess-v7",
            HubCommand::Cancel,
        );
        assert_eq!(cmd.version, 7);
        cmd.verify_at(&hub_key.fingerprint(), now, DEFAULT_CLOCK_SKEW_SECS)
            .expect("current v7 command verifies");

        for old_version in [2, 3, 4, 5, 6] {
            let mut old = cmd.clone();
            old.version = old_version;
            assert_eq!(
                old.verify_at(&hub_key.fingerprint(), now, DEFAULT_CLOCK_SKEW_SECS)
                    .unwrap_err(),
                HubCommandError::UnsupportedVersion(old_version)
            );
        }

        let mut v6_domain = cmd.clone();
        let v6_bytes = hub_command_signing_bytes_for_domain(&v6_domain, b"hrdr-hub-command-v6\0");
        assert_ne!(
            hub_command_signing_bytes(&v6_domain),
            v6_bytes,
            "v7 signing bytes must differ from the v6 domain"
        );
        v6_domain.signature = STANDARD.encode(hub_key.sign_bytes(&v6_bytes));
        assert_eq!(
            v6_domain
                .verify_at(&hub_key.fingerprint(), now, DEFAULT_CLOCK_SKEW_SECS)
                .unwrap_err(),
            HubCommandError::SignatureVerificationFailed
        );
    }

    #[tokio::test]
    async fn noise_handshake_with_an_old_prologue_is_rejected() {
        use std::time::Duration;

        use tokio::net::TcpListener;

        for old_prologue in [
            b"hrdr-hub-v2".as_slice(),
            b"hrdr-hub-v3".as_slice(),
            b"hrdr-hub-v4".as_slice(),
            b"hrdr-hub-v5".as_slice(),
            b"hrdr-hub-v6".as_slice(),
        ] {
            let hub_key = InstallKey::generate();
            let node_key = InstallKey::generate();
            let hub_noise_pk = hub_key.noise_keypair().public;
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            let server = tokio::spawn(async move {
                let (sock, _) = listener.accept().await.unwrap();
                noise_accept_node(
                    sock,
                    &hub_key.noise_keypair(),
                    |_| true,
                    Duration::from_secs(2),
                )
                .await
            });

            let mut stream = TcpStream::connect(addr).await.unwrap();
            let mut handshake = snow::Builder::new(noise_params())
                .local_private_key(&node_key.noise_keypair().private)
                .unwrap()
                .remote_public_key(&hub_noise_pk)
                .unwrap()
                .prologue(old_prologue)
                .unwrap()
                .build_initiator()
                .unwrap();
            let mut buf = vec![0u8; NOISE_MESSAGE_MAX_BYTES];
            let n = handshake.write_message(&[], &mut buf).unwrap();
            write_raw_frame(
                &mut stream,
                &buf[..n],
                NOISE_MESSAGE_MAX_BYTES,
                Duration::from_secs(2),
            )
            .await
            .unwrap();

            let accepted = server.await.unwrap();
            assert!(
                accepted.is_err(),
                "an old Noise prologue {old_prologue:?} must be rejected by the v7 hub"
            );
        }
    }

    #[tokio::test]
    async fn noise_handshake_with_the_current_prologue_is_accepted() {
        use std::time::Duration;

        use tokio::net::TcpListener;

        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let hub_noise_pk = hub_key.noise_keypair().public;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            noise_accept_node(
                sock,
                &hub_key.noise_keypair(),
                |_| true,
                Duration::from_secs(2),
            )
            .await
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let stream = noise_connect_to_hub(
            stream,
            &node_key.noise_keypair(),
            &hub_noise_pk,
            Duration::from_secs(2),
        )
        .await
        .expect("current prologue handshake succeeds");
        let (_, remote_static) = server
            .await
            .unwrap()
            .expect("hub accepts the current prologue handshake");
        assert_eq!(remote_static, node_key.noise_keypair().public);
        drop(stream);
    }

    #[test]
    fn bound_hub_event_truncates_utf8_safely_with_visible_marker_and_is_idempotent() {
        // Byte lengths straddling multi-byte boundaries: `é` is 2 bytes, `🚀` 4.
        let long = format!("a{}", "é".repeat(HUB_EVENT_TEXT_MAX_BYTES));
        let (bounded, truncated) = bound_hub_event(HubEvent::TextDelta { text: long });
        assert!(truncated);
        let HubEvent::TextDelta { text } = bounded else {
            panic!("expected TextDelta");
        };
        assert!(text.ends_with("…[truncated]"));
        assert!(
            text.len() <= HUB_EVENT_TEXT_MAX_BYTES && text.len() > HUB_EVENT_TEXT_MAX_BYTES - 4
        );
        assert!(text.is_char_boundary(text.len()));
        let again = bound_hub_event(HubEvent::TextDelta { text: text.clone() });
        assert!(!again.1, "already bounded text must not report truncation");
        assert_eq!(again.0, HubEvent::TextDelta { text });

        let emoji = "🚀".repeat(HUB_EVENT_TEXT_MAX_BYTES / 4 + 4);
        let (bounded, truncated) = bound_hub_event(HubEvent::ReasoningDelta { text: emoji });
        assert!(truncated);
        let HubEvent::ReasoningDelta { text } = bounded else {
            panic!("expected ReasoningDelta");
        };
        assert!(text.len() <= HUB_EVENT_TEXT_MAX_BYTES);
        assert!(text.ends_with("…[truncated]"));
        assert!(std::str::from_utf8(text.as_bytes()).is_ok());
    }

    #[test]
    fn bound_hub_event_caps_short_fields_and_ask_options() {
        let options: Vec<String> = (0..12)
            .map(|i| format!("option-{i}-{}", "x".repeat(2000)))
            .collect();
        let event = HubEvent::AskPrompt {
            request_id: "r".repeat(HUB_EVENT_SHORT_FIELD_MAX_BYTES * 2),
            question: "q".repeat(HUB_EVENT_TEXT_MAX_BYTES * 2),
            options,
        };
        let (bounded, truncated) = bound_hub_event(event);
        assert!(truncated);
        let HubEvent::AskPrompt {
            request_id,
            question,
            options,
        } = bounded
        else {
            panic!("expected AskPrompt");
        };
        assert_eq!(request_id.len(), HUB_EVENT_SHORT_FIELD_MAX_BYTES);
        assert!(request_id.ends_with("…[truncated]"));
        assert_eq!(question.len(), HUB_EVENT_TEXT_MAX_BYTES);
        assert_eq!(options.len(), HUB_EVENT_OPTIONS_MAX);
        for option in &options {
            assert_eq!(option.len(), HUB_EVENT_OPTION_MAX_BYTES);
            assert!(option.ends_with("…[truncated]"));
        }
        let (again, truncated_again) = bound_hub_event(HubEvent::AskPrompt {
            request_id: request_id.clone(),
            question: question.clone(),
            options: options.clone(),
        });
        assert!(!truncated_again);
        assert_eq!(
            again,
            HubEvent::AskPrompt {
                request_id,
                question,
                options
            }
        );

        let (bounded, truncated) = bound_hub_event(HubEvent::ToolStart {
            id: "i".repeat(HUB_EVENT_SHORT_FIELD_MAX_BYTES + 1),
            name: "n".repeat(HUB_EVENT_SHORT_FIELD_MAX_BYTES + 1),
            args: "a".repeat(HUB_EVENT_TEXT_MAX_BYTES + 1),
        });
        assert!(truncated);
        let HubEvent::ToolStart { id, name, args } = bounded else {
            panic!("expected ToolStart");
        };
        assert!(id.len() <= HUB_EVENT_SHORT_FIELD_MAX_BYTES);
        assert!(name.len() <= HUB_EVENT_SHORT_FIELD_MAX_BYTES);
        assert!(args.len() <= HUB_EVENT_TEXT_MAX_BYTES);
        assert!(id.ends_with("…[truncated]") && name.ends_with("…[truncated]"));
        assert!(args.ends_with("…[truncated]"));
    }

    #[test]
    fn bounded_hub_events_stay_under_serialized_cap_even_with_control_char_escaping() {
        // Control characters escape to six-byte `\u00XX` sequences, the worst case.
        let worst_text = "\u{0001}".repeat(HUB_EVENT_TEXT_MAX_BYTES * 2);
        let worst_option = "\u{0002}".repeat(HUB_EVENT_OPTION_MAX_BYTES * 2);
        let worst_queued = "\u{000f}".repeat(HUB_EVENT_QUEUED_PROMPT_MAX_BYTES * 2);
        let worst_ask_question = "\u{000b}".repeat(HUB_EVENT_OPEN_ASK_QUESTION_MAX_BYTES * 2);
        let worst_ask_option = "\u{000c}".repeat(HUB_EVENT_OPEN_ASK_OPTION_MAX_BYTES * 2);
        let events = [
            HubEvent::ToolStart {
                id: "\u{0003}".repeat(HUB_EVENT_SHORT_FIELD_MAX_BYTES * 2),
                name: "\u{0004}".repeat(HUB_EVENT_SHORT_FIELD_MAX_BYTES * 2),
                args: worst_text.clone(),
            },
            HubEvent::ToolEnd {
                id: "\u{0005}".repeat(HUB_EVENT_SHORT_FIELD_MAX_BYTES * 2),
                name: "\u{0006}".repeat(HUB_EVENT_SHORT_FIELD_MAX_BYTES * 2),
                result: worst_text.clone(),
                ok: false,
            },
            HubEvent::AskPrompt {
                request_id: "\u{0007}".repeat(HUB_EVENT_SHORT_FIELD_MAX_BYTES * 2),
                question: worst_text.clone(),
                options: vec![worst_option.clone(); HUB_EVENT_OPTIONS_MAX * 2],
            },
            // A full queue of the widest asks the event carries.
            HubEvent::AskQueue {
                asks: vec![
                    HubOpenAsk {
                        request_id: "\u{0008}".repeat(HUB_EVENT_SHORT_FIELD_MAX_BYTES * 2),
                        question: worst_ask_question,
                        options: vec![worst_ask_option.clone(); HUB_EVENT_OPTIONS_MAX * 2],
                    };
                    HUB_EVENT_OPEN_ASKS_MAX * 2
                ],
            },
            HubEvent::Notice {
                message: worst_text,
            },
            // The widest status: a `detail` and a full queue, both escaped.
            HubEvent::StatusUpdate {
                run_state: HubRunState::Running,
                detail: Some("\u{000e}".repeat(HUB_EVENT_TEXT_MAX_BYTES * 2)),
                queued: vec![
                    HubQueuedPrompt {
                        text: worst_queued.clone(),
                        origin: HubQueuedOrigin::User,
                    };
                    HUB_EVENT_QUEUED_PROMPTS_MAX * 2
                ],
            },
        ];
        for event in events {
            let (bounded, truncated) = bound_hub_event(event);
            assert!(truncated);
            let serialized = serde_json::to_vec(&HubEventUpload {
                seq: 1,
                ts: 1,
                session_id: "sess".to_string(),
                producer_epoch: generate_hub_epoch(),
                event: bounded.clone(),
                child_id: None,
                truncated,
            })
            .expect("serialize upload");
            assert!(
                serialized.len() <= HUB_EVENT_MAX_BYTES,
                "serialized upload {} bytes exceeds cap {}",
                serialized.len(),
                HUB_EVENT_MAX_BYTES
            );
            let envelope = serde_json::to_vec(&HubEventEnvelope {
                seq: 1,
                stream_epoch: generate_hub_epoch(),
                ts: 1,
                session_id: "sess".to_string(),
                event: bounded,
                truncated,
            })
            .expect("serialize envelope");
            assert!(
                envelope.len() <= HUB_EVENT_MAX_BYTES,
                "serialized envelope {} bytes exceeds cap {}",
                envelope.len(),
                HUB_EVENT_MAX_BYTES
            );
        }
    }

    #[test]
    fn truncate_utf8_with_marker_bounds_tiny_caps_inside_marker_length() {
        let value = "abcdefghijklmnopqrst".to_string();
        for cap in [0usize, 1, 2, 3, 4, 5, 13, 14] {
            let (bounded, truncated) = truncate_utf8_with_marker(value.clone(), cap);
            assert!(truncated, "cap {cap}");
            assert!(bounded.len() <= cap, "cap {cap}");
            assert!(std::str::from_utf8(bounded.as_bytes()).is_ok());
        }
        assert_eq!(truncate_utf8_with_marker(value.clone(), 0).0, "");
        assert_eq!(truncate_utf8_with_marker(value.clone(), 2).0, "");
        assert_eq!(truncate_utf8_with_marker(value.clone(), 3).0, "…");
        assert_eq!(truncate_utf8_with_marker(value.clone(), 4).0, "…[");
        assert_eq!(
            truncate_utf8_with_marker(value.clone(), 14).0,
            "…[truncated]"
        );
        let (bounded, truncated) = truncate_utf8_with_marker(value, 16);
        assert!(truncated);
        assert!(bounded.len() <= 16);
        assert!(bounded.ends_with("…[truncated]"));
    }

    #[test]
    fn bound_hub_event_truncates_option_count_independently() {
        let eight: Vec<String> = (0..HUB_EVENT_OPTIONS_MAX)
            .map(|i| format!("o{i}"))
            .collect();
        let (bounded, truncated) = bound_hub_event(HubEvent::AskPrompt {
            request_id: "r".to_string(),
            question: "q".to_string(),
            options: eight.clone(),
        });
        assert!(
            !truncated,
            "short options within the count cap are untouched"
        );
        let HubEvent::AskPrompt { options, .. } = bounded else {
            panic!("expected AskPrompt");
        };
        assert_eq!(options, eight);

        let mut nine = eight.clone();
        nine.push("o8".to_string());
        let (bounded, truncated) = bound_hub_event(HubEvent::AskPrompt {
            request_id: "r".to_string(),
            question: "q".to_string(),
            options: nine,
        });
        assert!(
            truncated,
            "dropping the ninth short option flags truncation"
        );
        let HubEvent::AskPrompt { options, .. } = bounded else {
            panic!("expected AskPrompt");
        };
        assert_eq!(options.len(), HUB_EVENT_OPTIONS_MAX);
        assert_eq!(options, eight);
    }

    #[test]
    fn hub_registration_validation_enforces_metadata_bounds() {
        let valid = HubSessionRegistration {
            session_id: "s".repeat(HUB_REGISTRATION_SESSION_ID_MAX_BYTES),
            session_name: "n".repeat(HUB_REGISTRATION_SESSION_NAME_MAX_BYTES),
            machine: "m".repeat(HUB_REGISTRATION_MACHINE_MAX_BYTES),
            cwd: "c".repeat(HUB_REGISTRATION_CWD_MAX_BYTES),
            provider: "p".repeat(HUB_REGISTRATION_PROVIDER_MAX_BYTES),
            model: "d".repeat(HUB_REGISTRATION_MODEL_MAX_BYTES),
            run_state: HubRunState::Idle,
            capabilities: HubCapabilities::default(),
        };
        assert!(validate_hub_registration(&valid).is_ok());

        let mut over = valid.clone();
        over.session_id.push('x');
        assert!(validate_hub_registration(&over).is_err());
        let mut over = valid.clone();
        over.session_name.push('x');
        assert!(validate_hub_registration(&over).is_err());
        let mut over = valid.clone();
        over.machine.push('x');
        assert!(validate_hub_registration(&over).is_err());
        let mut over = valid.clone();
        over.cwd.push('x');
        assert!(validate_hub_registration(&over).is_err());
        let mut over = valid.clone();
        over.provider.push('x');
        assert!(validate_hub_registration(&over).is_err());
        let mut over = valid.clone();
        over.model.push('x');
        assert!(validate_hub_registration(&over).is_err());

        let mut empty = valid.clone();
        empty.session_id = String::new();
        assert!(validate_hub_registration(&empty).is_err());
        let mut blank = valid;
        blank.session_id = "   ".to_string();
        assert!(validate_hub_registration(&blank).is_err());
    }

    #[test]
    fn hub_event_upload_validation_rejects_bad_epoch_seq_and_session_id() {
        let valid = HubEventUpload {
            seq: 1,
            ts: 1,
            session_id: "sess".to_string(),
            producer_epoch: generate_hub_epoch(),
            event: HubEvent::TurnStart,
            child_id: None,
            truncated: false,
        };
        assert!(validate_hub_event_upload(&valid).is_ok());

        let mut label = valid.clone();
        label.producer_epoch = "a".repeat(HUB_PRODUCER_EPOCH_MAX_BYTES);
        assert!(validate_hub_event_upload(&label).is_ok());
        for bad_epoch in [
            String::new(),
            "has space".to_string(),
            "bad/char".to_string(),
            "é".to_string(),
            "a".repeat(HUB_PRODUCER_EPOCH_MAX_BYTES + 1),
        ] {
            let mut upload = valid.clone();
            upload.producer_epoch = bad_epoch;
            assert!(
                validate_hub_event_upload(&upload).is_err(),
                "epoch {upload:?}"
            );
        }

        let mut upload = valid.clone();
        upload.seq = 0;
        assert!(validate_hub_event_upload(&upload).is_err());
        upload.seq = HUB_PRODUCER_SEQ_MAX;
        assert!(validate_hub_event_upload(&upload).is_ok());
        upload.seq = HUB_PRODUCER_SEQ_MAX + 1;
        assert!(validate_hub_event_upload(&upload).is_err());
        upload.seq = u64::MAX;
        assert!(validate_hub_event_upload(&upload).is_err());

        let mut upload = valid.clone();
        upload.session_id = "s".repeat(HUB_REGISTRATION_SESSION_ID_MAX_BYTES + 1);
        assert!(validate_hub_event_upload(&upload).is_err());
        upload.session_id = "  ".to_string();
        assert!(validate_hub_event_upload(&upload).is_err());
    }

    #[test]
    fn max_length_metadata_uploads_and_envelopes_stay_under_event_cap() {
        // Control bytes maximize JSON escaping (`\u00XX`), the worst case.
        let session_id = "\u{0001}".repeat(HUB_REGISTRATION_SESSION_ID_MAX_BYTES);
        let reg = HubSessionRegistration {
            session_id: session_id.clone(),
            session_name: "\u{0002}".repeat(HUB_REGISTRATION_SESSION_NAME_MAX_BYTES),
            machine: "\u{0003}".repeat(HUB_REGISTRATION_MACHINE_MAX_BYTES),
            cwd: "\u{0004}".repeat(HUB_REGISTRATION_CWD_MAX_BYTES),
            provider: "\u{0005}".repeat(HUB_REGISTRATION_PROVIDER_MAX_BYTES),
            model: "\u{0006}".repeat(HUB_REGISTRATION_MODEL_MAX_BYTES),
            run_state: HubRunState::Idle,
            capabilities: HubCapabilities::default(),
        };
        assert!(validate_hub_registration(&reg).is_ok());
        let reg_json = serde_json::to_vec(&HubFrame::Register(reg)).expect("serialize register");
        assert!(
            reg_json.len() <= HUB_FRAME_MAX_BYTES,
            "max registration {} bytes exceeds frame cap {}",
            reg_json.len(),
            HUB_FRAME_MAX_BYTES
        );

        let worst_text = "\u{0001}".repeat(HUB_EVENT_TEXT_MAX_BYTES * 2);
        let worst_option = "\u{0002}".repeat(HUB_EVENT_OPTION_MAX_BYTES * 2);
        let event = HubEvent::AskPrompt {
            request_id: "\u{0003}".repeat(HUB_EVENT_SHORT_FIELD_MAX_BYTES * 2),
            question: worst_text,
            options: vec![worst_option; HUB_EVENT_OPTIONS_MAX * 2],
        };
        let (event, truncated) = bound_hub_event(event);
        assert!(truncated);

        let producer_epoch = "a".repeat(HUB_PRODUCER_EPOCH_MAX_BYTES);
        let upload = HubEventUpload {
            seq: HUB_PRODUCER_SEQ_MAX,
            ts: u64::MAX,
            session_id: session_id.clone(),
            producer_epoch,
            event: event.clone(),
            child_id: None,
            truncated,
        };
        assert!(validate_hub_event_upload(&upload).is_ok());
        let upload_len = serde_json::to_vec(&upload).expect("serialize upload").len();
        assert!(
            upload_len <= HUB_EVENT_MAX_BYTES,
            "max metadata upload {upload_len} bytes exceeds cap {HUB_EVENT_MAX_BYTES}"
        );

        let envelope = HubEventEnvelope {
            seq: u64::MAX,
            stream_epoch: generate_hub_epoch(),
            ts: u64::MAX,
            session_id,
            event,
            truncated,
        };
        let envelope_len = serde_json::to_vec(&envelope)
            .expect("serialize envelope")
            .len();
        assert!(
            envelope_len <= HUB_EVENT_MAX_BYTES,
            "max metadata envelope {envelope_len} bytes exceeds cap {HUB_EVENT_MAX_BYTES}"
        );
    }

    #[test]
    fn hub_stream_cursor_encodes_and_parses_strictly() {
        let epoch = generate_hub_epoch();
        assert_eq!(epoch.len(), 32);
        assert!(
            epoch
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );
        assert_ne!(epoch, generate_hub_epoch());

        let cursor = HubStreamCursor {
            stream_epoch: epoch.clone(),
            seq: 42,
        };
        assert_eq!(cursor.encode(), format!("{epoch}:42"));
        assert_eq!(HubStreamCursor::parse(&cursor.encode()), Some(cursor));

        for invalid in [
            String::new(),
            format!("{epoch}:"),
            format!("{epoch}:0"),
            format!("{epoch}:042"),
            format!("{epoch}:-1"),
            format!("{epoch}:+1"),
            format!("{epoch}:1:2"),
            format!("{}:1", "A".repeat(32)),
            format!("{}:1", &epoch[..31]),
            format!("{}0:1", "g".repeat(31)),
            "abc:1".to_string(),
        ] {
            assert_eq!(
                HubStreamCursor::parse(&invalid),
                None,
                "cursor {invalid:?} must be rejected"
            );
        }
    }

    #[test]
    fn protocol_v2_event_frames_and_envelopes_are_rejected() {
        let old_upload = serde_json::json!({
            "type": "event",
            "seq": 1,
            "ts": 1,
            "session_id": "sess",
            "event": { "kind": "turn_start" }
        });
        assert!(
            serde_json::from_value::<HubFrame>(old_upload).is_err(),
            "v2 upload without producer_epoch must be rejected"
        );

        let old_envelope = serde_json::json!({
            "seq": 1,
            "ts": 1,
            "session_id": "sess",
            "event": { "kind": "turn_start" }
        });
        assert!(
            serde_json::from_value::<HubEventEnvelope>(old_envelope).is_err(),
            "v2 envelope without stream_epoch/truncated must be rejected"
        );

        let control = HubStreamControl::Gap {
            stream_epoch: generate_hub_epoch(),
            from_seq: 3,
            to_seq: 5,
            oldest_seq: Some(6),
            latest_seq: Some(10),
        };
        let json = serde_json::to_value(&control).unwrap();
        assert_eq!(json["type"], "gap");
        assert_eq!(
            serde_json::from_value::<HubStreamControl>(json).unwrap(),
            control
        );
    }

    fn sample_child_registration() -> HubChildRegistration {
        HubChildRegistration {
            child_id: "subagent-1".to_string(),
            label: "Explore".to_string(),
            provider: "openai".to_string(),
            model: "gpt-5".to_string(),
            run_state: HubRunState::Running,
        }
    }

    #[test]
    fn hub_child_registration_validation_enforces_token_and_field_bounds() {
        let valid = HubChildRegistration {
            child_id: "a".repeat(HUB_CHILD_ID_MAX_BYTES),
            label: "l".repeat(HUB_CHILD_LABEL_MAX_BYTES),
            provider: "p".repeat(HUB_REGISTRATION_PROVIDER_MAX_BYTES),
            model: "m".repeat(HUB_REGISTRATION_MODEL_MAX_BYTES),
            run_state: HubRunState::Finished,
        };
        assert!(validate_hub_child_registration(&valid).is_ok());
        assert!(is_valid_child_id("agent-1_A"));

        for bad_child_id in [
            String::new(),
            "has space".to_string(),
            "path/sep".to_string(),
            "..".to_string(),
            "é".to_string(),
            "a".repeat(HUB_CHILD_ID_MAX_BYTES + 1),
        ] {
            assert!(
                !is_valid_child_id(&bad_child_id),
                "child id {bad_child_id:?} must be rejected"
            );
            let mut reg = valid.clone();
            reg.child_id = bad_child_id.clone();
            assert!(
                validate_hub_child_registration(&reg).is_err(),
                "registration with child id {bad_child_id:?} must be rejected"
            );
        }

        let mut over = valid.clone();
        over.label.push('x');
        assert!(validate_hub_child_registration(&over).is_err());
        let mut over = valid.clone();
        over.provider.push('x');
        assert!(validate_hub_child_registration(&over).is_err());
        let mut over = valid.clone();
        over.model.push('x');
        assert!(validate_hub_child_registration(&over).is_err());
    }

    #[test]
    fn child_frames_and_user_message_round_trip_with_wire_tags() {
        let reg = sample_child_registration();
        let frame = HubFrame::ChildRegister(reg.clone());
        let value = serde_json::to_value(&frame).expect("serialize child register");
        assert_eq!(value["type"], "child_register");
        assert_eq!(value["child_id"], "subagent-1");
        assert_eq!(value["label"], "Explore");
        assert_eq!(value["run_state"], "running");
        assert!(value.get("done").is_none());
        assert_eq!(
            serde_json::from_value::<HubFrame>(value.clone()).expect("parse child register"),
            frame
        );
        let mut unknown = value;
        unknown["extra"] = serde_json::json!(true);
        assert!(
            serde_json::from_value::<HubFrame>(unknown).is_err(),
            "unknown child register fields must be rejected"
        );

        let retire = HubFrame::ChildRetire {
            child_id: "subagent-1".to_string(),
        };
        let value = serde_json::to_value(&retire).expect("serialize child retire");
        assert_eq!(value["type"], "child_retire");
        assert_eq!(value["child_id"], "subagent-1");
        assert_eq!(
            serde_json::from_value::<HubFrame>(value).expect("parse child retire"),
            retire
        );

        let complete = HubFrame::ChildSyncComplete;
        let value = serde_json::to_value(&complete).expect("serialize child sync complete");
        assert_eq!(value["type"], "child_sync_complete");
        assert_eq!(
            serde_json::from_value::<HubFrame>(value).expect("parse child sync complete"),
            complete
        );

        let message = HubEvent::UserMessage {
            text: "hello child".to_string(),
        };
        let value = serde_json::to_value(&message).expect("serialize user message");
        assert_eq!(value["kind"], "user_message");
        assert_eq!(value["text"], "hello child");
        assert_eq!(
            serde_json::from_value::<HubEvent>(value).expect("parse user message"),
            message
        );
    }

    #[test]
    fn hub_event_upload_child_id_is_optional_and_validated() {
        let parent = HubEventUpload {
            seq: 1,
            ts: 1,
            session_id: "sess".to_string(),
            producer_epoch: generate_hub_epoch(),
            event: HubEvent::TurnStart,
            child_id: None,
            truncated: false,
        };
        let value = serde_json::to_value(&parent).expect("serialize parent upload");
        assert!(
            value.get("child_id").is_none(),
            "parent upload omits child_id"
        );
        assert_eq!(
            serde_json::from_value::<HubEventUpload>(value)
                .expect("parse parent upload without child_id")
                .child_id,
            None
        );
        assert!(validate_hub_event_upload(&parent).is_ok());

        let child = HubEventUpload {
            child_id: Some("subagent-1".to_string()),
            ..parent.clone()
        };
        let value = serde_json::to_value(&child).expect("serialize child upload");
        assert_eq!(value["child_id"], "subagent-1");
        assert_eq!(
            serde_json::from_value::<HubEventUpload>(value).expect("parse child upload"),
            child
        );
        assert!(validate_hub_event_upload(&child).is_ok());

        let max = HubEventUpload {
            child_id: Some("a".repeat(HUB_CHILD_ID_MAX_BYTES)),
            ..parent.clone()
        };
        assert!(validate_hub_event_upload(&max).is_ok());
        for bad in [
            Some(String::new()),
            Some("has space".to_string()),
            Some("path/sep".to_string()),
            Some("a".repeat(HUB_CHILD_ID_MAX_BYTES + 1)),
        ] {
            let upload = HubEventUpload {
                child_id: bad.clone(),
                ..parent.clone()
            };
            assert!(
                validate_hub_event_upload(&upload).is_err(),
                "child_id {bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn bound_hub_event_truncates_user_message_utf8_safely_and_idempotently() {
        let long = format!("{}🚀", "é".repeat(HUB_EVENT_TEXT_MAX_BYTES));
        let (bounded, truncated) = bound_hub_event(HubEvent::UserMessage { text: long });
        assert!(truncated);
        let HubEvent::UserMessage { text } = bounded else {
            panic!("expected UserMessage");
        };
        assert!(text.ends_with("…[truncated]"));
        assert!(text.len() <= HUB_EVENT_TEXT_MAX_BYTES);
        assert!(std::str::from_utf8(text.as_bytes()).is_ok());
        let (again, truncated_again) =
            bound_hub_event(HubEvent::UserMessage { text: text.clone() });
        assert!(!truncated_again);
        assert_eq!(again, HubEvent::UserMessage { text });
    }

    /// Connects a node-side and a hub-side [`HubNoiseStream`] over loopback.
    async fn loopback_hub_streams() -> (HubNoiseStream, HubNoiseStream) {
        const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(5);

        let hub_key = InstallKey::generate();
        let node_key = InstallKey::generate();
        let hub_noise_pk = hub_key.noise_keypair().public;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            // Production hub and node sockets both set this before the
            // handshake; without it the split header write waits on Nagle.
            let _ = sock.set_nodelay(true);
            noise_accept_node(sock, &hub_key.noise_keypair(), |_| true, HANDSHAKE_DEADLINE)
                .await
                .unwrap()
                .0
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let _ = stream.set_nodelay(true);
        let node = noise_connect_to_hub(
            stream,
            &node_key.noise_keypair(),
            &hub_noise_pk,
            HANDSHAKE_DEADLINE,
        )
        .await
        .unwrap();
        let hub = server.await.unwrap();
        (node, hub)
    }

    #[tokio::test]
    async fn write_bytes_and_read_bytes_round_trip_across_chunk_boundaries() {
        const FRAME_DEADLINE: Duration = Duration::from_secs(5);

        let (node, hub) = loopback_hub_streams().await;
        let (_, mut writer) = node.into_split();
        let (mut reader, _) = hub.into_split();

        let first_chunk = NOISE_CHUNK_MAX_BYTES - LENGTH_PREFIX_BYTES;
        // Empty (prefix-only), one chunk, its boundaries, two chunks, a whole
        // continuation chunk, the maximum frame, and a small frame after the
        // maximum so stale bytes from a reused buffer would show.
        let sizes = [
            0usize,
            1,
            first_chunk - 1,
            first_chunk,
            first_chunk + 1,
            first_chunk + NOISE_CHUNK_MAX_BYTES,
            HUB_FRAME_MAX_BYTES,
            48,
        ];
        for size in sizes {
            // Varies per byte and per size so a stale slice or shifted copy
            // cannot match.
            let payload: Vec<u8> = (0..size)
                .map(|i| (i % 251) as u8 ^ (size % 17) as u8)
                .collect();
            let (written, read) = tokio::join!(
                writer.write_bytes(&payload, FRAME_DEADLINE),
                reader.read_bytes(Some(FRAME_DEADLINE)),
            );
            written.unwrap();
            let read = read.unwrap();
            assert_eq!(read.len(), payload.len(), "length of a {size}-byte frame");
            assert!(read == payload, "content of a {size}-byte frame");
        }
    }

    #[tokio::test]
    async fn hub_frames_allocate_no_max_size_noise_buffer() {
        const FRAME_DEADLINE: Duration = Duration::from_secs(5);
        const FRAMES: usize = 64;

        let (node, hub) = loopback_hub_streams().await;
        let (_, mut writer) = node.into_split();
        let (mut reader, _) = hub.into_split();

        let payload = vec![0x5au8; 48];
        let (written, read) = tokio::join!(
            writer.write_bytes(&payload, FRAME_DEADLINE),
            reader.read_bytes(Some(FRAME_DEADLINE)),
        );
        written.unwrap();
        assert_eq!(read.unwrap(), payload);

        let before = crate::test_alloc::large_allocations();
        for frame in 0..FRAMES {
            let (written, read) = tokio::join!(
                writer.write_bytes(&payload, FRAME_DEADLINE),
                reader.read_bytes(Some(FRAME_DEADLINE)),
            );
            written.unwrap();
            assert_eq!(read.unwrap(), payload, "frame {frame} round trip");
        }
        assert_eq!(
            crate::test_alloc::large_allocations() - before,
            0,
            "each hub frame must reuse its stream half's Noise buffer"
        );
    }
}
