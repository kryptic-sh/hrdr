//! Chunked binary attachments over authenticated peer messaging.
//!
//! Large binary payloads ride outside [`SignedEnvelope::body`] (which remains
//! bounded to `text/*` and [`super::MAX_MESSAGE_BYTES`]):
//!
//! 1. The sender hashes each file with SHA-256, splits it into
//!    [`ATTACHMENT_CHUNK_MAX_BYTES`] slices, and binds the resulting
//!    [`AttachmentManifest`] list into the [`SignedEnvelope`]'s Ed25519
//!    signature.
//! 2. Each raw chunk is wrapped in a [`SignedAttachmentChunk`] signed by the
//!    same [`super::SessionKey`] (or [`super::ChildKey`]) with a domain-separated
//!    payload (`hrdr-attachment-chunk-v1\0`).
//! 3. On the receiver, [`AttachmentAssembler`] tracks bounded, TTL-evicted
//!    in-flight transfers, verifies every chunk's sender identity and bounds,
//!    reassembles all attachments, and checks exact byte length and SHA-256
//!    before persisting verified blobs atomically (`0600` on Unix) into an
//!    owner-only (`0700` on Unix) directory and releasing the completed
//!    [`PeerMessage`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use super::identity::{
    ChildCertificate, SessionCertificate, SignedEnvelope, VerifiedSender, generate_request_id,
    is_media_token_byte,
};
use super::outbox::is_valid_request_id;
use crate::{PeerAttachment, PeerIdentity, PeerMessage};

/// Maximum raw payload bytes carried in a single [`SignedAttachmentChunk`].
///
/// Sized at 32 KiB so the base64-encoded chunk (~43.7 KiB) plus JSON framing
/// and certificate chain fits comfortably inside a single 64–128 KiB wire
/// frame on both local IPC and TCP + Noise IK transports.
pub const ATTACHMENT_CHUNK_MAX_BYTES: usize = 32 * 1024;

/// Default maximum size of a single peer attachment (10 MiB).
pub const PEER_ATTACHMENT_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Default maximum combined size of all attachments on one peer message (20 MiB).
pub const PEER_ATTACHMENTS_TOTAL_MAX_BYTES: u64 = 20 * 1024 * 1024;

/// Maximum number of attachments permitted on a single peer message.
pub const PEER_ATTACHMENTS_MAX_COUNT: usize = 8;

/// Maximum UTF-8 byte length of an [`AttachmentManifest::filename`].
pub const ATTACHMENT_FILENAME_MAX_BYTES: usize = 255;

/// Maximum UTF-8 byte length of an [`AttachmentManifest::media_type`].
pub const ATTACHMENT_MEDIA_TYPE_MAX_BYTES: usize = 128;

/// Maximum number of concurrent in-flight attachment transfers retained by an
/// [`AttachmentAssembler`].
pub const ATTACHMENT_TRANSFERS_CAPACITY: usize = 32;

/// Default time-to-live for an incomplete transfer in [`AttachmentAssembler`].
pub const DEFAULT_ATTACHMENT_TRANSFER_TTL: Duration = Duration::from_secs(120);

/// Maximum base64-encoded length of a valid [`ATTACHMENT_CHUNK_MAX_BYTES`] chunk.
const ATTACHMENT_CHUNK_MAX_B64_BYTES: usize = ATTACHMENT_CHUNK_MAX_BYTES.div_ceil(3) * 4;

/// Failure validating, loading, or assembling peer message attachments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentError {
    InvalidAttachmentId(String),
    InvalidFilename(String),
    InvalidMediaType(String),
    EmptyAttachment,
    AttachmentTooLarge { byte_len: u64, max_bytes: u64 },
    TooManyAttachments { count: usize, max_count: usize },
    TotalBytesExceeded { total_bytes: u64, max_bytes: u64 },
    DuplicateAttachmentId(String),
    InvalidSha256(String),
    InvalidChunkCount { expected: u32, actual: u32 },
    EmptyManifestList,
    UnknownTransfer,
    SenderMismatch,
    UnknownAttachment,
    ChunkIndexOutOfRange { chunk_index: u32, chunk_count: u32 },
    DuplicateChunk { chunk_index: u32 },
    ChunkOversize { len: usize, max_bytes: usize },
    InvalidChunkEncoding,
    ByteLengthMismatch { expected: u64, actual: u64 },
    Sha256Mismatch { expected: String, actual: String },
    TransferCapacityExceeded,
    StorageError(String),
}

impl fmt::Display for AttachmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAttachmentId(id) => {
                write!(
                    f,
                    "invalid attachment_id {id:?}: must be ASCII alphanumeric"
                )
            }
            Self::InvalidFilename(name) => {
                write!(
                    f,
                    "invalid attachment filename {name:?}: must be a safe basename"
                )
            }
            Self::InvalidMediaType(mt) => {
                write!(
                    f,
                    "invalid attachment media_type {mt:?}: expected type/subtype"
                )
            }
            Self::EmptyAttachment => write!(f, "attachment must not be empty"),
            Self::AttachmentTooLarge {
                byte_len,
                max_bytes,
            } => write!(
                f,
                "attachment size {byte_len} bytes exceeds limit of {max_bytes} bytes"
            ),
            Self::TooManyAttachments { count, max_count } => write!(
                f,
                "attachment count {count} exceeds limit of {max_count} attachments"
            ),
            Self::TotalBytesExceeded {
                total_bytes,
                max_bytes,
            } => write!(
                f,
                "combined attachment size {total_bytes} bytes exceeds limit of {max_bytes} bytes"
            ),
            Self::DuplicateAttachmentId(id) => {
                write!(f, "duplicate attachment_id {id:?} in message")
            }
            Self::InvalidSha256(digest) => {
                write!(
                    f,
                    "invalid attachment sha256 {digest:?}: expected 64 lowercase hex chars"
                )
            }
            Self::InvalidChunkCount { expected, actual } => write!(
                f,
                "invalid attachment chunk_count {actual}: expected {expected}"
            ),
            Self::EmptyManifestList => write!(f, "attachment transfer requires at least one item"),
            Self::UnknownTransfer => write!(f, "unknown or expired attachment transfer"),
            Self::SenderMismatch => {
                write!(f, "attachment chunk sender does not match envelope sender")
            }
            Self::UnknownAttachment => {
                write!(f, "attachment_id is not declared in transfer manifest")
            }
            Self::ChunkIndexOutOfRange {
                chunk_index,
                chunk_count,
            } => write!(
                f,
                "chunk_index {chunk_index} is out of range for chunk_count {chunk_count}"
            ),
            Self::DuplicateChunk { chunk_index } => {
                write!(f, "duplicate attachment chunk_index {chunk_index}")
            }
            Self::ChunkOversize { len, max_bytes } => write!(
                f,
                "attachment chunk size {len} bytes exceeds limit of {max_bytes} bytes"
            ),
            Self::InvalidChunkEncoding => write!(f, "invalid base64 encoding in attachment chunk"),
            Self::ByteLengthMismatch { expected, actual } => write!(
                f,
                "reassembled attachment byte length {actual} does not match manifest {expected}"
            ),
            Self::Sha256Mismatch { expected, actual } => write!(
                f,
                "reassembled attachment sha256 {actual} does not match manifest {expected}"
            ),
            Self::TransferCapacityExceeded => {
                write!(f, "in-flight attachment transfer capacity exceeded")
            }
            Self::StorageError(msg) => write!(f, "persisting verified attachment failed: {msg}"),
        }
    }
}

impl std::error::Error for AttachmentError {}

/// Returns `true` when `filename` is a safe, non-empty basename with no path
/// separators, `..`, control characters, or bidi/line-separator overrides.
pub fn is_valid_attachment_filename(filename: &str) -> bool {
    if filename.is_empty()
        || filename.trim().is_empty()
        || filename.len() > ATTACHMENT_FILENAME_MAX_BYTES
        || filename == "."
        || filename == ".."
        || filename.contains("..")
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains(':')
        || filename.contains('\0')
    {
        return false;
    }
    !filename
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

/// Returns `true` when `media_type` is a valid `type/subtype` media type
/// (optional `; parameters` allowed, no control chars, bounded length).
pub fn is_valid_media_type(media_type: &str) -> bool {
    if media_type.is_empty()
        || media_type.len() > ATTACHMENT_MEDIA_TYPE_MAX_BYTES
        || media_type.bytes().any(|b| b.is_ascii_control())
        || media_type != media_type.trim()
    {
        return false;
    }
    let essence = media_type
        .split_once(';')
        .map_or(media_type, |(left, _)| left.trim_end());
    let Some((ty, subtype)) = essence.split_once('/') else {
        return false;
    };
    !ty.is_empty()
        && !subtype.is_empty()
        && ty.bytes().all(is_media_token_byte)
        && subtype.bytes().all(is_media_token_byte)
}

fn is_valid_sha256_hex(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Manifest entry carried inside [`SignedEnvelope::attachments`], binding an
/// attachment's identity, size, SHA-256 digest, and chunk count to the
/// envelope's Ed25519 signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentManifest {
    pub attachment_id: String,
    pub filename: String,
    pub media_type: String,
    pub byte_len: u64,
    pub sha256: String,
    pub chunk_count: u32,
}

impl AttachmentManifest {
    /// Validate this manifest against `max_bytes`.
    pub fn validate(&self, max_bytes: u64) -> Result<(), AttachmentError> {
        if !is_valid_request_id(&self.attachment_id) {
            return Err(AttachmentError::InvalidAttachmentId(
                self.attachment_id.clone(),
            ));
        }
        if !is_valid_attachment_filename(&self.filename) {
            return Err(AttachmentError::InvalidFilename(self.filename.clone()));
        }
        if !is_valid_media_type(&self.media_type) {
            return Err(AttachmentError::InvalidMediaType(self.media_type.clone()));
        }
        if self.byte_len == 0 {
            return Err(AttachmentError::EmptyAttachment);
        }
        if self.byte_len > max_bytes {
            return Err(AttachmentError::AttachmentTooLarge {
                byte_len: self.byte_len,
                max_bytes,
            });
        }
        if !is_valid_sha256_hex(&self.sha256) {
            return Err(AttachmentError::InvalidSha256(self.sha256.clone()));
        }
        let expected_chunks = u32::try_from(
            self.byte_len.div_ceil(ATTACHMENT_CHUNK_MAX_BYTES as u64),
        )
        .map_err(|_| AttachmentError::AttachmentTooLarge {
            byte_len: self.byte_len,
            max_bytes,
        })?;
        if self.chunk_count != expected_chunks {
            return Err(AttachmentError::InvalidChunkCount {
                expected: expected_chunks,
                actual: self.chunk_count,
            });
        }
        Ok(())
    }
}

/// Validate a slice of [`AttachmentManifest`]s for individual validity, unique
/// `attachment_id`s, count ceiling, and combined byte budget.
pub fn validate_attachment_manifests(
    manifests: &[AttachmentManifest],
    max_per_attachment: u64,
    max_total_bytes: u64,
    max_count: usize,
) -> Result<(), AttachmentError> {
    if manifests.len() > max_count {
        return Err(AttachmentError::TooManyAttachments {
            count: manifests.len(),
            max_count,
        });
    }
    let mut seen_ids = HashSet::with_capacity(manifests.len());
    let mut total_bytes = 0u64;
    for manifest in manifests {
        manifest.validate(max_per_attachment)?;
        if !seen_ids.insert(manifest.attachment_id.as_str()) {
            return Err(AttachmentError::DuplicateAttachmentId(
                manifest.attachment_id.clone(),
            ));
        }
        total_bytes = total_bytes.saturating_add(manifest.byte_len);
        if total_bytes > max_total_bytes {
            return Err(AttachmentError::TotalBytesExceeded {
                total_bytes,
                max_bytes: max_total_bytes,
            });
        }
    }
    Ok(())
}

/// Prepared outbound attachment holding its validated [`AttachmentManifest`]
/// and raw [`ATTACHMENT_CHUNK_MAX_BYTES`]-bounded byte chunks.
#[derive(Clone, PartialEq, Eq)]
pub struct OutgoingAttachment {
    manifest: AttachmentManifest,
    chunks: Vec<Vec<u8>>,
}

impl fmt::Debug for OutgoingAttachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutgoingAttachment")
            .field("manifest", &self.manifest)
            .field("chunk_count", &self.chunks.len())
            .finish_non_exhaustive()
    }
}

impl OutgoingAttachment {
    /// Construct an [`OutgoingAttachment`] from in-memory bytes, enforcing
    /// [`PEER_ATTACHMENT_MAX_BYTES`].
    pub fn from_bytes(
        filename: impl Into<String>,
        media_type: impl Into<String>,
        bytes: Vec<u8>,
    ) -> Result<Self, AttachmentError> {
        Self::from_bytes_with_limit(filename, media_type, bytes, PEER_ATTACHMENT_MAX_BYTES)
    }

    /// Construct an [`OutgoingAttachment`] from in-memory bytes with an
    /// explicit byte ceiling.
    pub fn from_bytes_with_limit(
        filename: impl Into<String>,
        media_type: impl Into<String>,
        bytes: Vec<u8>,
        max_bytes: u64,
    ) -> Result<Self, AttachmentError> {
        let filename = filename.into();
        let media_type = media_type.into();
        let byte_len = bytes.len() as u64;
        if byte_len == 0 {
            return Err(AttachmentError::EmptyAttachment);
        }
        if byte_len > max_bytes {
            return Err(AttachmentError::AttachmentTooLarge {
                byte_len,
                max_bytes,
            });
        }
        let sha256 = hrdr_llm::sha256_hex(&bytes);
        let chunks: Vec<Vec<u8>> = bytes
            .chunks(ATTACHMENT_CHUNK_MAX_BYTES)
            .map(<[u8]>::to_vec)
            .collect();
        let chunk_count =
            u32::try_from(chunks.len()).map_err(|_| AttachmentError::AttachmentTooLarge {
                byte_len,
                max_bytes,
            })?;
        let manifest = AttachmentManifest {
            attachment_id: generate_request_id(),
            filename,
            media_type,
            byte_len,
            sha256,
            chunk_count,
        };
        manifest.validate(max_bytes)?;
        Ok(Self { manifest, chunks })
    }

    /// Load a regular, non-symlink file from `path` with a bounded read up to
    /// `max_bytes`.
    pub fn from_path(
        path: &Path,
        media_type_override: Option<&str>,
        max_bytes: u64,
    ) -> io::Result<Self> {
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "attachment path must be a regular non-symlink file: {}",
                    path.display()
                ),
            ));
        }
        if meta.len() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                AttachmentError::EmptyAttachment.to_string(),
            ));
        }
        if meta.len() > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                AttachmentError::AttachmentTooLarge {
                    byte_len: meta.len(),
                    max_bytes,
                }
                .to_string(),
            ));
        }

        let file = hrdr_llm::owner_only_options_no_follow()
            .read(true)
            .open(path)?;
        let opened_meta = file.metadata()?;
        if opened_meta.file_type().is_symlink() || !opened_meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("attachment path is not a regular file: {}", path.display()),
            ));
        }

        let mut buf = Vec::with_capacity(opened_meta.len().min(max_bytes) as usize);
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut buf)?;
        if buf.len() as u64 > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                AttachmentError::AttachmentTooLarge {
                    byte_len: buf.len() as u64,
                    max_bytes,
                }
                .to_string(),
            ));
        }

        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "attachment path has no valid UTF-8 filename: {}",
                        path.display()
                    ),
                )
            })?
            .to_string();

        let media_type = media_type_override
            .map(str::to_string)
            .unwrap_or_else(|| infer_media_type(path).to_string());

        Self::from_bytes_with_limit(filename, media_type, buf, max_bytes)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))
    }

    /// The attachment's validated [`AttachmentManifest`].
    pub fn manifest(&self) -> &AttachmentManifest {
        &self.manifest
    }

    /// The ordered raw byte chunks (`<= ATTACHMENT_CHUNK_MAX_BYTES` each).
    pub fn chunks(&self) -> &[Vec<u8>] {
        &self.chunks
    }
}

fn infer_media_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        Some("txt" | "log") => "text/plain",
        Some("md" | "markdown") => "text/markdown",
        Some("csv") => "text/csv",
        Some("zip") => "application/zip",
        Some("tar") => "application/x-tar",
        Some("gz") => "application/gzip",
        _ => "application/octet-stream",
    }
}

/// Cryptographically signed binary attachment chunk carried over the peer wire
/// protocol after the manifest [`SignedEnvelope`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedAttachmentChunk {
    pub request_id: String,
    pub attachment_id: String,
    pub chunk_index: u32,
    pub data_b64: String,
    pub session_cert: SessionCertificate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_cert: Option<ChildCertificate>,
    pub signature: String,
}

impl fmt::Debug for SignedAttachmentChunk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Deliberately omit `data_b64` so attachment bytes never leak into debug logs.
        f.debug_struct("SignedAttachmentChunk")
            .field("request_id", &self.request_id)
            .field("attachment_id", &self.attachment_id)
            .field("chunk_index", &self.chunk_index)
            .field("chunk_bytes", &self.data_b64.len())
            .field("has_child_cert", &self.child_cert.is_some())
            .finish_non_exhaustive()
    }
}

struct PendingAttachment {
    manifest: AttachmentManifest,
    chunks: Vec<Option<Vec<u8>>>,
    received_chunks: usize,
    received_bytes: u64,
}

struct PendingTransfer {
    sender: VerifiedSender,
    peer_identity: PeerIdentity,
    recipient_agent: String,
    content_type: String,
    body: String,
    created_at: Instant,
    attachments: Vec<PendingAttachment>,
    index_by_id: HashMap<String, usize>,
}

/// Bounded, TTL-evicting receiver-side reassembler for chunked binary
/// attachments.
///
/// Verified blobs are persisted atomically (`0600` on Unix) into an owner-only
/// (`0700` on Unix) directory only after every chunk of every manifest in the
/// transfer has arrived and passed exact byte-length and SHA-256 verification.
pub struct AttachmentAssembler {
    storage_dir: PathBuf,
    capacity: usize,
    ttl: Duration,
    max_attachment_bytes: u64,
    max_total_bytes: u64,
    max_count: usize,
    transfers: HashMap<String, PendingTransfer>,
    order: VecDeque<(String, Instant)>,
}

impl Default for AttachmentAssembler {
    fn default() -> Self {
        let storage_dir = Self::default_storage_dir()
            .unwrap_or_else(|_| std::env::temp_dir().join("hrdr-peer-attachments"));
        Self::new(
            storage_dir,
            ATTACHMENT_TRANSFERS_CAPACITY,
            DEFAULT_ATTACHMENT_TRANSFER_TTL,
        )
    }
}

impl fmt::Debug for AttachmentAssembler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentAssembler")
            .field("storage_dir", &self.storage_dir)
            .field("capacity", &self.capacity)
            .field("ttl", &self.ttl)
            .field("in_flight", &self.transfers.len())
            .finish_non_exhaustive()
    }
}

impl AttachmentAssembler {
    /// Default storage directory under hrdr's data directory
    /// (`$XDG_DATA_HOME/hrdr/peer-attachments` / `~/.local/share/hrdr/peer-attachments`).
    pub fn default_storage_dir() -> io::Result<PathBuf> {
        hjkl_xdg::data_dir("hrdr")
            .map(|dir| dir.join("peer-attachments"))
            .map_err(|err| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("could not resolve hrdr data directory: {err}"),
                )
            })
    }

    /// Create an assembler with explicit storage directory, transfer capacity,
    /// and TTL.
    pub fn new(storage_dir: PathBuf, capacity: usize, ttl: Duration) -> Self {
        Self {
            storage_dir,
            capacity,
            ttl,
            max_attachment_bytes: PEER_ATTACHMENT_MAX_BYTES,
            max_total_bytes: PEER_ATTACHMENTS_TOTAL_MAX_BYTES,
            max_count: PEER_ATTACHMENTS_MAX_COUNT,
            transfers: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// Update the storage directory where verified attachments are persisted.
    pub fn set_storage_dir(&mut self, storage_dir: PathBuf) {
        self.storage_dir = storage_dir;
    }

    /// Number of currently active (non-evicted) in-flight transfers.
    pub fn len(&self) -> usize {
        self.transfers.len()
    }

    /// Whether no transfers are currently in flight.
    pub fn is_empty(&self) -> bool {
        self.transfers.is_empty()
    }

    fn evict_expired(&mut self, now: Instant) {
        while let Some((request_id, created_at)) = self.order.front() {
            let stale = self
                .transfers
                .get(request_id)
                .is_none_or(|transfer| transfer.created_at != *created_at);
            if stale {
                self.order.pop_front();
            } else if now.saturating_duration_since(*created_at) >= self.ttl {
                if let Some((request_id, _)) = self.order.pop_front() {
                    self.transfers.remove(&request_id);
                }
            } else {
                break;
            }
        }
        if self.order.len() > self.capacity.saturating_mul(2) {
            self.order.retain(|(request_id, created_at)| {
                self.transfers
                    .get(request_id)
                    .is_some_and(|t| t.created_at == *created_at)
            });
        }
    }

    /// Register a new pending transfer after the manifest [`SignedEnvelope`]
    /// has been cryptographically verified.
    pub fn begin_transfer(
        &mut self,
        envelope: &SignedEnvelope,
        verified_sender: VerifiedSender,
        peer_identity: PeerIdentity,
        now: Instant,
    ) -> Result<(), AttachmentError> {
        self.evict_expired(now);
        if envelope.attachments.is_empty() {
            return Err(AttachmentError::EmptyManifestList);
        }
        validate_attachment_manifests(
            &envelope.attachments,
            self.max_attachment_bytes,
            self.max_total_bytes,
            self.max_count,
        )?;
        if let Some(existing) = self.transfers.get(&envelope.request_id) {
            if same_sender(&existing.sender, &verified_sender)
                && existing.recipient_agent == envelope.recipient_agent
                && existing.body == envelope.body
                && existing.attachments.len() == envelope.attachments.len()
                && existing
                    .attachments
                    .iter()
                    .zip(&envelope.attachments)
                    .all(|(a, b)| a.manifest == *b)
            {
                return Ok(());
            }
            return Err(AttachmentError::SenderMismatch);
        }
        if self.capacity == 0 || self.transfers.len() >= self.capacity {
            return Err(AttachmentError::TransferCapacityExceeded);
        }

        let mut attachments = Vec::with_capacity(envelope.attachments.len());
        let mut index_by_id = HashMap::with_capacity(envelope.attachments.len());
        for (idx, manifest) in envelope.attachments.iter().cloned().enumerate() {
            index_by_id.insert(manifest.attachment_id.clone(), idx);
            let count = manifest.chunk_count as usize;
            attachments.push(PendingAttachment {
                manifest,
                chunks: vec![None; count],
                received_chunks: 0,
                received_bytes: 0,
            });
        }

        self.transfers.insert(
            envelope.request_id.clone(),
            PendingTransfer {
                sender: verified_sender,
                peer_identity,
                recipient_agent: envelope.recipient_agent.clone(),
                content_type: envelope.content_type.clone(),
                body: envelope.body.clone(),
                created_at: now,
                attachments,
                index_by_id,
            },
        );
        self.order.push_back((envelope.request_id.clone(), now));
        Ok(())
    }

    /// Accept one cryptographically verified [`SignedAttachmentChunk`].
    ///
    /// Returns `Ok(None)` while more chunks are still expected, or
    /// `Ok(Some(PeerMessage))` once every chunk of every attachment has
    /// arrived, passed byte-length and SHA-256 verification, and been persisted
    /// atomically to disk.
    ///
    /// On SHA-256 or byte-length mismatch, the entire transfer is aborted and
    /// discarded without persisting or delivering anything.
    pub fn accept_chunk(
        &mut self,
        chunk: &SignedAttachmentChunk,
        verified_sender: &VerifiedSender,
        now: Instant,
    ) -> Result<Option<PeerMessage>, AttachmentError> {
        self.accept_chunk_addressed(chunk, verified_sender, now)
            .map(|opt| opt.map(|(_, message)| message))
    }

    /// Like [`Self::accept_chunk`], also returning the verified
    /// `recipient_agent` from the initiating [`SignedEnvelope`].
    pub fn accept_chunk_addressed(
        &mut self,
        chunk: &SignedAttachmentChunk,
        verified_sender: &VerifiedSender,
        now: Instant,
    ) -> Result<Option<(String, PeerMessage)>, AttachmentError> {
        self.evict_expired(now);

        let transfer = self
            .transfers
            .get_mut(&chunk.request_id)
            .ok_or(AttachmentError::UnknownTransfer)?;

        if !same_sender(&transfer.sender, verified_sender) {
            return Err(AttachmentError::SenderMismatch);
        }

        let Some(&att_idx) = transfer.index_by_id.get(&chunk.attachment_id) else {
            return Err(AttachmentError::UnknownAttachment);
        };
        let att = &mut transfer.attachments[att_idx];

        let idx = chunk.chunk_index as usize;
        if idx >= att.chunks.len() {
            return Err(AttachmentError::ChunkIndexOutOfRange {
                chunk_index: chunk.chunk_index,
                chunk_count: att.manifest.chunk_count,
            });
        }
        if att.chunks[idx].is_some() {
            return Err(AttachmentError::DuplicateChunk {
                chunk_index: chunk.chunk_index,
            });
        }
        if chunk.data_b64.len() > ATTACHMENT_CHUNK_MAX_B64_BYTES {
            return Err(AttachmentError::ChunkOversize {
                len: chunk.data_b64.len(),
                max_bytes: ATTACHMENT_CHUNK_MAX_BYTES,
            });
        }
        let decoded = STANDARD
            .decode(&chunk.data_b64)
            .map_err(|_| AttachmentError::InvalidChunkEncoding)?;
        if decoded.len() > ATTACHMENT_CHUNK_MAX_BYTES {
            return Err(AttachmentError::ChunkOversize {
                len: decoded.len(),
                max_bytes: ATTACHMENT_CHUNK_MAX_BYTES,
            });
        }
        let next_bytes = att.received_bytes.saturating_add(decoded.len() as u64);
        if next_bytes > att.manifest.byte_len {
            return Err(AttachmentError::ByteLengthMismatch {
                expected: att.manifest.byte_len,
                actual: next_bytes,
            });
        }

        att.chunks[idx] = Some(decoded);
        att.received_chunks += 1;
        att.received_bytes = next_bytes;

        let all_complete = transfer
            .attachments
            .iter()
            .all(|a| a.received_chunks == a.chunks.len());
        if !all_complete {
            return Ok(None);
        }

        // Remove the transfer before finalizing so any integrity failure aborts
        // and discards the entire transfer cleanly.
        let completed = self
            .transfers
            .remove(&chunk.request_id)
            .expect("transfer verified present above");
        let recipient_agent = completed.recipient_agent.clone();
        self.finalize_transfer(completed)
            .map(|message| Some((recipient_agent, message)))
    }

    fn finalize_transfer(&self, transfer: PendingTransfer) -> Result<PeerMessage, AttachmentError> {
        let mut verified_blobs: Vec<(AttachmentManifest, Vec<u8>)> =
            Vec::with_capacity(transfer.attachments.len());

        for att in transfer.attachments {
            let mut assembled = Vec::with_capacity(att.manifest.byte_len as usize);
            for slot in att.chunks {
                let bytes = slot.ok_or(AttachmentError::ByteLengthMismatch {
                    expected: att.manifest.byte_len,
                    actual: assembled.len() as u64,
                })?;
                assembled.extend_from_slice(&bytes);
            }
            if assembled.len() as u64 != att.manifest.byte_len {
                return Err(AttachmentError::ByteLengthMismatch {
                    expected: att.manifest.byte_len,
                    actual: assembled.len() as u64,
                });
            }
            let actual_sha = hrdr_llm::sha256_hex(&assembled);
            if actual_sha != att.manifest.sha256 {
                return Err(AttachmentError::Sha256Mismatch {
                    expected: att.manifest.sha256,
                    actual: actual_sha,
                });
            }
            verified_blobs.push((att.manifest, assembled));
        }

        ensure_storage_dir_not_symlink(&self.storage_dir)?;
        crate::auth::create_dir_owner_only(&self.storage_dir)
            .map_err(|err| AttachmentError::StorageError(err.to_string()))?;
        ensure_storage_dir_not_symlink(&self.storage_dir)?;

        let mut peer_attachments = Vec::with_capacity(verified_blobs.len());
        let mut created_dirs: Vec<PathBuf> = Vec::with_capacity(verified_blobs.len());
        for (manifest, bytes) in verified_blobs {
            let id_prefix = &manifest.attachment_id[..manifest.attachment_id.len().min(32)];
            let subdir = self
                .storage_dir
                .join(format!("{}-{id_prefix}", generate_request_id()));
            if let Err(err) = create_fresh_owner_only_dir(&subdir) {
                for dir in &created_dirs {
                    let _ = std::fs::remove_dir_all(dir);
                }
                return Err(AttachmentError::StorageError(err.to_string()));
            }
            created_dirs.push(subdir.clone());
            let dest = subdir.join(&manifest.filename);
            if let Err(err) = crate::write_atomic(&dest, &bytes) {
                for dir in &created_dirs {
                    let _ = std::fs::remove_dir_all(dir);
                }
                return Err(AttachmentError::StorageError(err.to_string()));
            }
            peer_attachments.push(PeerAttachment {
                filename: manifest.filename,
                media_type: manifest.media_type,
                byte_len: manifest.byte_len,
                sha256: manifest.sha256,
                path: dest,
            });
        }

        Ok(PeerMessage {
            sender: transfer.peer_identity,
            body: transfer.body,
            content_type: transfer.content_type,
            attachments: peer_attachments,
        })
    }
}

fn ensure_storage_dir_not_symlink(dir: &Path) -> Result<(), AttachmentError> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(AttachmentError::StorageError(format!(
                    "attachment storage_dir must be a real directory, not a symlink: {}",
                    dir.display()
                )));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(AttachmentError::StorageError(err.to_string())),
    }
}

fn create_fresh_owner_only_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new().mode(0o700).create(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(dir)
    }
}

/// Best-effort cleanup of persisted attachment files and their per-attachment
/// subdirectories when a completed message is rejected by the receiver mailbox.
pub(crate) fn cleanup_persisted_attachments(paths: &[PathBuf]) {
    for path in paths {
        let _ = std::fs::remove_file(path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

fn same_sender(a: &VerifiedSender, b: &VerifiedSender) -> bool {
    a.install_public_key == b.install_public_key
        && a.session_id == b.session_id
        && a.agent == b.agent
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::identity::{
        DEFAULT_CONTENT_TYPE, DEFAULT_SESSION_CERT_TTL_SECS, InstallKey, SessionKey,
        verify_attachment_chunk, verify_envelope,
    };

    fn sample_peer_identity(sender: &VerifiedSender) -> PeerIdentity {
        PeerIdentity {
            session_id: sender.session_id.clone(),
            session_name: "sender".into(),
            cwd: "/tmp".into(),
            agent: sender.agent.clone(),
            machine: sender.machine.clone(),
            fingerprint: Some(sender.fingerprint.clone()),
            harness: Some(sender.harness),
        }
    }

    #[test]
    fn attachment_manifest_validation_rejects_traversal_controls_sizes_hashes_and_counts() {
        let valid_bytes = b"hello binary world".to_vec();
        let valid = OutgoingAttachment::from_bytes("report.pdf", "application/pdf", valid_bytes)
            .unwrap()
            .manifest()
            .clone();
        assert!(valid.validate(PEER_ATTACHMENT_MAX_BYTES).is_ok());

        // Path traversal, separators & Windows drive/ADS colons
        for bad_name in [
            "",
            "   ",
            ".",
            "..",
            "../secret.txt",
            "dir/file.txt",
            "dir\\file.txt",
            "C:evil.txt",
            "file.txt:ads",
            "a..b.txt",
            "null\0byte.bin",
            "ctrl\nname.bin",
            "bidi\u{202e}txt.exe",
        ] {
            let mut m = valid.clone();
            m.filename = bad_name.into();
            assert!(
                matches!(
                    m.validate(PEER_ATTACHMENT_MAX_BYTES),
                    Err(AttachmentError::InvalidFilename(_))
                ),
                "expected InvalidFilename for {bad_name:?}"
            );
        }

        // Oversize filename
        let mut long_name = valid.clone();
        long_name.filename = "a".repeat(ATTACHMENT_FILENAME_MAX_BYTES + 1);
        assert!(matches!(
            long_name.validate(PEER_ATTACHMENT_MAX_BYTES),
            Err(AttachmentError::InvalidFilename(_))
        ));

        // Bad attachment_id
        let mut bad_id = valid.clone();
        bad_id.attachment_id = "bad-id/1".into();
        assert!(matches!(
            bad_id.validate(PEER_ATTACHMENT_MAX_BYTES),
            Err(AttachmentError::InvalidAttachmentId(_))
        ));

        // Bad media_type
        for bad_mt in ["", "application", "application/", "/png", "image/png\n"] {
            let mut m = valid.clone();
            m.media_type = bad_mt.into();
            assert!(
                matches!(
                    m.validate(PEER_ATTACHMENT_MAX_BYTES),
                    Err(AttachmentError::InvalidMediaType(_))
                ),
                "expected InvalidMediaType for {bad_mt:?}"
            );
        }

        // Zero bytes & oversize bytes
        let mut zero = valid.clone();
        zero.byte_len = 0;
        assert_eq!(
            zero.validate(PEER_ATTACHMENT_MAX_BYTES),
            Err(AttachmentError::EmptyAttachment)
        );
        let mut huge = valid.clone();
        huge.byte_len = PEER_ATTACHMENT_MAX_BYTES + 1;
        assert!(matches!(
            huge.validate(PEER_ATTACHMENT_MAX_BYTES),
            Err(AttachmentError::AttachmentTooLarge { .. })
        ));

        // Bad sha256 (wrong length / uppercase / non-hex)
        for bad_sha in ["abcd", &"A".repeat(64), &"g".repeat(64)] {
            let mut m = valid.clone();
            m.sha256 = bad_sha.into();
            assert!(matches!(
                m.validate(PEER_ATTACHMENT_MAX_BYTES),
                Err(AttachmentError::InvalidSha256(_))
            ));
        }

        // Bad chunk count
        let mut bad_chunks = valid.clone();
        bad_chunks.chunk_count = 2;
        assert_eq!(
            bad_chunks.validate(PEER_ATTACHMENT_MAX_BYTES),
            Err(AttachmentError::InvalidChunkCount {
                expected: 1,
                actual: 2
            })
        );

        // Too many attachments
        let many: Vec<AttachmentManifest> = (0..=PEER_ATTACHMENTS_MAX_COUNT)
            .map(|i| {
                let mut m = valid.clone();
                m.attachment_id = format!("att{i}");
                m
            })
            .collect();
        assert_eq!(
            validate_attachment_manifests(
                &many,
                PEER_ATTACHMENT_MAX_BYTES,
                PEER_ATTACHMENTS_TOTAL_MAX_BYTES,
                PEER_ATTACHMENTS_MAX_COUNT,
            ),
            Err(AttachmentError::TooManyAttachments {
                count: PEER_ATTACHMENTS_MAX_COUNT + 1,
                max_count: PEER_ATTACHMENTS_MAX_COUNT,
            })
        );
    }

    #[test]
    fn assembler_rejects_sha256_mismatch_duplicates_out_of_range_and_enforces_capacity_ttl_and_0600()
     {
        let now_secs = 1_700_000_000;
        let install = InstallKey::generate();
        let session = SessionKey::generate(
            &install,
            "session-a",
            None,
            now_secs,
            DEFAULT_SESSION_CERT_TTL_SECS,
        );
        let dir = tempfile::tempdir().unwrap();
        let start = Instant::now();

        // 1. Happy path + 0600 permissions on Unix
        let payload = vec![0x5a; ATTACHMENT_CHUNK_MAX_BYTES + 123];
        let att =
            OutgoingAttachment::from_bytes("blob.bin", "application/octet-stream", payload.clone())
                .unwrap();
        let env = session
            .sign_envelope_with_attachments(
                "reqok1",
                "session-b",
                "main",
                DEFAULT_CONTENT_TYPE,
                "attached blob",
                vec![att.manifest().clone()],
            )
            .unwrap();
        let verified_env = verify_envelope(&env, now_secs + 1, None).unwrap();
        let mut assembler =
            AttachmentAssembler::new(dir.path().join("blobs"), 2, Duration::from_secs(60));
        assembler
            .begin_transfer(
                &env,
                verified_env.clone(),
                sample_peer_identity(&verified_env),
                start,
            )
            .unwrap();

        let chunk0 = session
            .sign_attachment_chunk("reqok1", &att.manifest().attachment_id, 0, &att.chunks()[0])
            .unwrap();
        let chunk1 = session
            .sign_attachment_chunk("reqok1", &att.manifest().attachment_id, 1, &att.chunks()[1])
            .unwrap();
        let v0 = verify_attachment_chunk(&chunk0, now_secs + 1, None).unwrap();
        let v1 = verify_attachment_chunk(&chunk1, now_secs + 1, None).unwrap();

        // Duplicate chunk 0 rejected; out-of-range chunk 2 rejected
        assert!(
            assembler
                .accept_chunk(&chunk0, &v0, start)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            assembler.accept_chunk(&chunk0, &v0, start),
            Err(AttachmentError::DuplicateChunk { chunk_index: 0 })
        );
        let bad_idx_chunk = session
            .sign_attachment_chunk("reqok1", &att.manifest().attachment_id, 2, b"x")
            .unwrap();
        assert_eq!(
            assembler.accept_chunk(&bad_idx_chunk, &v0, start),
            Err(AttachmentError::ChunkIndexOutOfRange {
                chunk_index: 2,
                chunk_count: 2
            })
        );

        let completed = assembler
            .accept_chunk(&chunk1, &v1, start)
            .unwrap()
            .expect("transfer completes on last chunk");
        assert_eq!(completed.body, "attached blob");
        assert_eq!(completed.attachments.len(), 1);
        assert_eq!(completed.attachments[0].filename, "blob.bin");
        assert_eq!(completed.attachments[0].byte_len, payload.len() as u64);
        assert_eq!(
            std::fs::read(&completed.attachments[0].path).unwrap(),
            payload
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&completed.attachments[0].path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
            let dir_mode = std::fs::metadata(completed.attachments[0].path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }

        // 2. SHA-256 mismatch aborts and discards transfer without persisting or delivering
        let mut wrong_sha_manifest = att.manifest().clone();
        wrong_sha_manifest.sha256 = "0".repeat(64);
        let env_bad = session
            .sign_envelope_with_attachments(
                "reqbadsha",
                "session-b",
                "main",
                DEFAULT_CONTENT_TYPE,
                "corrupted",
                vec![wrong_sha_manifest.clone()],
            )
            .unwrap();
        let v_bad = verify_envelope(&env_bad, now_secs + 1, None).unwrap();
        assembler
            .begin_transfer(&env_bad, v_bad.clone(), sample_peer_identity(&v_bad), start)
            .unwrap();
        let bc0 = session
            .sign_attachment_chunk(
                "reqbadsha",
                &wrong_sha_manifest.attachment_id,
                0,
                &att.chunks()[0],
            )
            .unwrap();
        let bc1 = session
            .sign_attachment_chunk(
                "reqbadsha",
                &wrong_sha_manifest.attachment_id,
                1,
                &att.chunks()[1],
            )
            .unwrap();
        assert!(
            assembler
                .accept_chunk(&bc0, &v_bad, start)
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            assembler.accept_chunk(&bc1, &v_bad, start),
            Err(AttachmentError::Sha256Mismatch { .. })
        ));
        assert!(assembler.is_empty(), "aborted transfer must be discarded");

        // 3. Capacity enforcement and TTL eviction
        let e1 = session
            .sign_envelope_with_attachments(
                "reqcap1",
                "session-b",
                "main",
                DEFAULT_CONTENT_TYPE,
                "one",
                vec![att.manifest().clone()],
            )
            .unwrap();
        let e2 = session
            .sign_envelope_with_attachments(
                "reqcap2",
                "session-b",
                "main",
                DEFAULT_CONTENT_TYPE,
                "two",
                vec![att.manifest().clone()],
            )
            .unwrap();
        let e3 = session
            .sign_envelope_with_attachments(
                "reqcap3",
                "session-b",
                "main",
                DEFAULT_CONTENT_TYPE,
                "three",
                vec![att.manifest().clone()],
            )
            .unwrap();
        assembler
            .begin_transfer(
                &e1,
                verified_env.clone(),
                sample_peer_identity(&verified_env),
                start,
            )
            .unwrap();
        assembler
            .begin_transfer(
                &e2,
                verified_env.clone(),
                sample_peer_identity(&verified_env),
                start + Duration::from_secs(10),
            )
            .unwrap();
        assert_eq!(
            assembler.begin_transfer(
                &e3,
                verified_env.clone(),
                sample_peer_identity(&verified_env),
                start + Duration::from_secs(20),
            ),
            Err(AttachmentError::TransferCapacityExceeded)
        );
        // After TTL expires for e1 (at start + 60s), e3 is admitted.
        assembler
            .begin_transfer(
                &e3,
                verified_env.clone(),
                sample_peer_identity(&verified_env),
                start + Duration::from_secs(60),
            )
            .unwrap();
        assert_eq!(assembler.len(), 2);
    }

    #[test]
    fn signed_attachment_chunk_debug_redacts_base64_payload() {
        let now_secs = 1_700_000_000;
        let install = InstallKey::generate();
        let session = SessionKey::generate(
            &install,
            "session-a",
            None,
            now_secs,
            DEFAULT_SESSION_CERT_TTL_SECS,
        );
        let secret = b"TOP_SECRET_ATTACHMENT_BYTES";
        let chunk = session
            .sign_attachment_chunk("req1", "att1", 0, secret)
            .unwrap();
        let debug = format!("{chunk:?}");
        assert!(debug.contains("chunk_bytes"));
        assert!(!debug.contains(&chunk.data_b64));
        assert!(!debug.contains("TOP_SECRET"));
    }

    #[cfg(unix)]
    #[test]
    fn outgoing_attachment_from_path_refuses_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.bin");
        std::fs::write(&target, b"real bytes").unwrap();
        let link = dir.path().join("link.bin");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err =
            OutgoingAttachment::from_path(&link, None, PEER_ATTACHMENT_MAX_BYTES).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let ok = OutgoingAttachment::from_path(&target, None, PEER_ATTACHMENT_MAX_BYTES).unwrap();
        assert_eq!(ok.manifest().filename, "real.bin");
        assert_eq!(ok.manifest().byte_len, 10);
    }

    #[cfg(unix)]
    #[test]
    fn assembler_refuses_symlinked_storage_dir() {
        let now_secs = 1_700_000_000;
        let install = InstallKey::generate();
        let session = SessionKey::generate(
            &install,
            "session-a",
            None,
            now_secs,
            DEFAULT_SESSION_CERT_TTL_SECS,
        );
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real-storage");
        std::fs::create_dir(&real_dir).unwrap();
        let link_dir = dir.path().join("link-storage");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        let att =
            OutgoingAttachment::from_bytes("a.bin", "application/octet-stream", b"hello".to_vec())
                .unwrap();
        let env = session
            .sign_envelope_with_attachments(
                "reqsymlink1",
                "session-b",
                "main",
                DEFAULT_CONTENT_TYPE,
                "symlink test",
                vec![att.manifest().clone()],
            )
            .unwrap();
        let verified = verify_envelope(&env, now_secs + 1, None).unwrap();
        let chunk = session
            .sign_attachment_chunk(
                "reqsymlink1",
                &att.manifest().attachment_id,
                0,
                &att.chunks()[0],
            )
            .unwrap();
        let v_chunk = verify_attachment_chunk(&chunk, now_secs + 1, None).unwrap();

        let mut assembler = AttachmentAssembler::new(link_dir, 4, Duration::from_secs(60));
        let now = Instant::now();
        assembler
            .begin_transfer(&env, verified.clone(), sample_peer_identity(&verified), now)
            .unwrap();
        let err = assembler.accept_chunk(&chunk, &v_chunk, now).unwrap_err();
        assert!(
            matches!(err, AttachmentError::StorageError(ref msg) if msg.contains("symlink")),
            "expected symlink StorageError, got {err:?}"
        );
        assert!(
            std::fs::read_dir(&real_dir).unwrap().next().is_none(),
            "nothing must be written through a symlinked storage_dir"
        );
    }
}
