//! Ed25519 trust chain, signed envelopes, and receiver-side request deduplication.
//!
//! Authentication is a layer above every transport (local IPC, loopback TCP,
//! remote TCP):
//!
//! - [`InstallKey`] is a per-machine Ed25519 keypair stored in the hrdr config
//!   directory (`0600` on Unix, no OS keystore).
//! - [`SessionKey`] is an ephemeral per-session Ed25519 keypair certified by
//!   the [`InstallKey`] via a [`SessionCertificate`].
//! - [`ChildKey`] is a short-lived sub-agent Ed25519 keypair certified by the
//!   parent's [`SessionKey`] via a [`ChildCertificate`], expiring with its task.
//! - Every peer message is carried in a [`SignedEnvelope`] and verified by
//!   [`verify_envelope`] before deduplication ([`RequestDedupe`]) or mailbox
//!   admission.

use std::collections::{
    HashMap,
    VecDeque,
};
use std::fmt;
use std::io;
use std::path::{
    Path,
    PathBuf,
};
use std::time::{
    Duration,
    Instant,
    SystemTime,
    UNIX_EPOCH,
};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{
    PUBLIC_KEY_LENGTH,
    SECRET_KEY_LENGTH,
    SIGNATURE_LENGTH,
    Signature,
    Signer,
    SigningKey,
    VerifyingKey,
};
use hrdr_tools::local_ipc::Harness;
use rand::RngExt;
use serde::{
    Deserialize,
    Serialize,
};
use sha2::{
    Digest,
    Sha256,
};
use snow::params::DHChoice;
use snow::resolvers::{
    CryptoResolver,
    DefaultResolver,
};

use super::attachments::{
    ATTACHMENT_CHUNK_MAX_BYTES,
    AttachmentManifest,
    PEER_ATTACHMENT_MAX_BYTES,
    PEER_ATTACHMENTS_MAX_COUNT,
    PEER_ATTACHMENTS_TOTAL_MAX_BYTES,
    SignedAttachmentChunk,
    validate_attachment_manifests,
};
use super::outbox::is_valid_request_id;
use crate::store_lock::{
    StoreKind,
    StoreLock,
};

/// Default media type for peer message bodies.
pub const DEFAULT_CONTENT_TYPE: &str = "text/markdown";

/// Control media type for peer/remote session rename requests (`{"name": "..."}`).
pub const CONTENT_TYPE_SESSION_RENAME: &str = "application/vnd.hrdr.session-rename+json";

/// Filename of the machine's persistent Ed25519 install key inside [`crate::config_dir`].
pub const INSTALL_KEY_FILENAME: &str = "install.key";

/// Default lifetime of a [`SessionCertificate`], in seconds (24 hours).
pub const DEFAULT_SESSION_CERT_TTL_SECS: u64 = 24 * 60 * 60;

/// Default lifetime of a [`ChildCertificate`], in seconds (1 hour).
pub const DEFAULT_CHILD_CERT_TTL_SECS: u64 = 60 * 60;

/// Maximum number of accepted `request_id` entries retained by [`RequestDedupe`].
pub const DEDUPE_CAPACITY: usize = 1024;

/// How long an accepted `request_id` is remembered by [`RequestDedupe`].
pub const DEDUPE_TTL: Duration = Duration::from_secs(10 * 60);

/// Default clock-skew allowance (in seconds) when verifying remote certificates.
pub const DEFAULT_CLOCK_SKEW_SECS: u64 = 60;

/// Length in bytes of a Noise X25519 static key.
pub const NOISE_KEY_LENGTH: usize = 32;

/// Domain separation prefix for deriving a deterministic X25519 Noise static
/// key from an [`InstallKey`]'s 32-byte Ed25519 seed.
const NOISE_KEY_DOMAIN: &[u8] = b"hrdr-noise-x25519-v1\0";

/// Domain separation prefix for [`SessionCertificate`] signatures.
const SESSION_CERT_DOMAIN: &[u8] = b"hrdr-session-cert-v1\0";

/// Domain separation prefix for [`ChildCertificate`] signatures.
const CHILD_CERT_DOMAIN: &[u8] = b"hrdr-child-cert-v1\0";

/// Domain separation prefix for [`SignedEnvelope`] signatures.
const ENVELOPE_DOMAIN: &[u8] = b"hrdr-envelope-v1\0";

/// Domain separation prefix for [`SignedAttachmentChunk`] signatures.
const ATTACHMENT_CHUNK_DOMAIN: &[u8] = b"hrdr-attachment-chunk-v1\0";

/// Current wall-clock time as whole seconds since the Unix epoch.
pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Deterministic SHA-256 fingerprint of a 32-byte Ed25519 public key (`sha256:<hex>`).
pub fn fingerprint_from_bytes(public_key: &[u8; PUBLIC_KEY_LENGTH]) -> String {
    format!("sha256:{}", hrdr_llm::sha256_hex(public_key))
}

/// Generate a random 128-bit lowercase hex request identifier.
pub fn generate_request_id() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill(&mut bytes);
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn default_content_type() -> String {
    DEFAULT_CONTENT_TYPE.to_string()
}

/// Returns `true` when `content_type` is a valid `text/*` media type
/// (optional `; parameters` allowed, empty subtype or non-text rejected).
pub fn is_valid_text_content_type(content_type: &str) -> bool {
    if content_type.is_empty()
        || content_type.bytes().any(|b| b.is_ascii_control())
        || content_type != content_type.trim()
    {
        return false;
    }
    let essence = content_type
        .split_once(';')
        .map_or(content_type, |(left, _)| left.trim_end());
    let Some((ty, subtype)) = essence.split_once('/') else {
        return false;
    };
    if !ty.eq_ignore_ascii_case("text") || subtype.is_empty() {
        return false;
    }
    subtype.bytes().all(is_media_token_byte)
}

/// Returns `true` when `content_type` is an allowed [`SignedEnvelope`] media
/// type: either a valid `text/*` media type or a supported `hrdr` control media
/// type (such as [`CONTENT_TYPE_SESSION_RENAME`]).
pub fn is_allowed_envelope_content_type(content_type: &str) -> bool {
    is_valid_text_content_type(content_type) || content_type == CONTENT_TYPE_SESSION_RENAME
}

pub(super) fn is_media_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn random_signing_key() -> SigningKey {
    let mut secret = [0u8; SECRET_KEY_LENGTH];
    rand::rng().fill(&mut secret);
    SigningKey::from_bytes(&secret)
}

/// Persistent per-install Ed25519 identity key (`0600` file in config dir).
pub struct InstallKey {
    signing: SigningKey,
}

impl fmt::Debug for InstallKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstallKey")
            .field("fingerprint", &self.fingerprint())
            .finish_non_exhaustive()
    }
}

impl InstallKey {
    /// Generate a fresh random install key in memory.
    pub fn generate() -> Self {
        Self {
            signing: random_signing_key(),
        }
    }

    /// Construct an [`InstallKey`] from raw 32-byte Ed25519 secret key material.
    pub fn from_bytes(secret: &[u8; SECRET_KEY_LENGTH]) -> Self {
        Self {
            signing: SigningKey::from_bytes(secret),
        }
    }

    /// Default path to the install key in hrdr's config directory
    /// (`$XDG_CONFIG_HOME/hrdr/install.key` / `~/.config/hrdr/install.key`).
    pub fn default_path() -> io::Result<PathBuf> {
        crate::config_dir()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "could not resolve hrdr config directory",
                )
            })
            .map(|dir| dir.join(INSTALL_KEY_FILENAME))
    }

    /// Load the install key from `path`, or generate and persist one atomically
    /// with owner-only (`0600`) permissions if it does not yet exist.
    ///
    /// On Unix, parent directories are created with `0700` and an existing key
    /// file that is a symlink or readable/writable by group or others
    /// (`mode & 0o077 != 0`) is refused with [`io::ErrorKind::PermissionDenied`].
    pub fn load_or_create(path: &Path) -> io::Result<Self> {
        match Self::try_load_existing(path)? {
            Some(key) => Ok(key),
            None => {
                let parent = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                crate::auth::create_dir_owner_only(parent)?;
                // Serialize first-time creation across concurrent processes so
                // two sessions starting simultaneously share the same key.
                let _lock = StoreLock::acquire(path, StoreKind::SmallFileRewrite, true)
                    .map_err(|err| io::Error::other(format!("locking install key: {err}")))?;
                if let Some(key) = Self::try_load_existing(path)? {
                    return Ok(key);
                }
                let key = Self::generate();
                let encoded = format!("{}\n", STANDARD.encode(key.signing.to_bytes()));
                crate::write_atomic(path, encoded.as_bytes())?;
                Ok(key)
            }
        }
    }

    fn try_load_existing(path: &Path) -> io::Result<Option<Self>> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "install key path must be a regular file",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = metadata.permissions().mode();
            if mode & 0o077 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "install key permissions {:04o} are too permissive; expected 0600",
                        mode & 0o777
                    ),
                ));
            }
        }
        let raw = std::fs::read_to_string(path)?;
        let decoded = STANDARD.decode(raw.trim()).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid install key encoding: {err}"),
            )
        })?;
        let secret: [u8; SECRET_KEY_LENGTH] = decoded.try_into().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "install key must decode to 32 bytes",
            )
        })?;
        Ok(Some(Self::from_bytes(&secret)))
    }

    /// The Ed25519 verifying (public) key.
    pub fn verifying_key(&self) -> VerifyingKey {
        self.signing.verifying_key()
    }

    /// The raw 32-byte Ed25519 public key.
    pub fn public_key_bytes(&self) -> [u8; PUBLIC_KEY_LENGTH] {
        self.signing.verifying_key().to_bytes()
    }

    /// Standard base64 encoding of the 32-byte Ed25519 public key.
    pub fn public_key_b64(&self) -> String {
        STANDARD.encode(self.public_key_bytes())
    }

    /// Deterministic SHA-256 fingerprint (`sha256:<hex>`) of the public key.
    pub fn fingerprint(&self) -> String {
        fingerprint_from_bytes(&self.public_key_bytes())
    }

    /// Sign an already domain-separated byte payload with this install key.
    pub(crate) fn sign_bytes(&self, message: &[u8]) -> [u8; SIGNATURE_LENGTH] {
        self.signing.sign(message).to_bytes()
    }

    /// Derive a deterministic X25519 static keypair for Noise IK from this
    /// install key's 32-byte Ed25519 seed using domain-separated SHA-256.
    pub fn noise_keypair(&self) -> NoiseKeypair {
        let mut hasher = Sha256::new();
        hasher.update(NOISE_KEY_DOMAIN);
        hasher.update(self.signing.to_bytes());
        let private: [u8; NOISE_KEY_LENGTH] = hasher.finalize().into();

        let mut dh = DefaultResolver
            .resolve_dh(&DHChoice::Curve25519)
            .expect("Curve25519 DH is enabled in snow's default resolver");
        dh.set(&private);
        let mut public = [0u8; NOISE_KEY_LENGTH];
        public.copy_from_slice(dh.pubkey());

        NoiseKeypair { private, public }
    }

    /// Issue a [`SessionCertificate`] binding `session_public_key` to
    /// `session_id`, optional `machine`, [`Harness::Hrdr`], and validity window.
    pub fn certify_session(
        &self,
        session_public_key: &[u8; PUBLIC_KEY_LENGTH],
        session_id: impl Into<String>,
        machine: Option<String>,
        issued_at_secs: u64,
        expires_at_secs: u64,
    ) -> SessionCertificate {
        self.certify_session_for_harness(
            session_public_key,
            session_id,
            machine,
            Harness::Hrdr,
            issued_at_secs,
            expires_at_secs,
        )
    }

    /// Issue a [`SessionCertificate`] binding `session_public_key` to
    /// `session_id`, optional `machine`, `harness`, and validity window.
    pub fn certify_session_for_harness(
        &self,
        session_public_key: &[u8; PUBLIC_KEY_LENGTH],
        session_id: impl Into<String>,
        machine: Option<String>,
        harness: Harness,
        issued_at_secs: u64,
        expires_at_secs: u64,
    ) -> SessionCertificate {
        let mut cert = SessionCertificate {
            install_public_key: self.public_key_b64(),
            session_public_key: STANDARD.encode(session_public_key),
            session_id: session_id.into(),
            machine,
            harness,
            issued_at_secs,
            expires_at_secs,
            signature: String::new(),
        };
        let sig = self.signing.sign(&session_cert_signing_bytes(&cert));
        cert.signature = STANDARD.encode(sig.to_bytes());
        cert
    }
}

/// Deterministic X25519 static keypair derived from an [`InstallKey`] for
/// Noise IK transport authentication.
#[derive(Clone, PartialEq, Eq)]
pub struct NoiseKeypair {
    pub private: [u8; NOISE_KEY_LENGTH],
    pub public: [u8; NOISE_KEY_LENGTH],
}

impl NoiseKeypair {
    /// Standard base64 encoding of the 32-byte X25519 public key.
    pub fn public_key_b64(&self) -> String {
        STANDARD.encode(self.public)
    }

    /// Deterministic SHA-256 fingerprint (`sha256:<hex>`) of the X25519 public key.
    pub fn fingerprint(&self) -> String {
        fingerprint_from_bytes(&self.public)
    }
}

impl fmt::Debug for NoiseKeypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print `private` key material in Debug output.
        f.debug_struct("NoiseKeypair")
            .field("public", &self.public_key_b64())
            .finish_non_exhaustive()
    }
}

impl Drop for NoiseKeypair {
    fn drop(&mut self) {
        for byte in &mut self.private {
            // Best-effort zeroization without pulling an extra dependency.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

/// Certificate signed by an [`InstallKey`] delegating identity to a session key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCertificate {
    pub install_public_key: String,
    pub session_public_key: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    pub harness: Harness,
    pub issued_at_secs: u64,
    pub expires_at_secs: u64,
    pub signature: String,
}

/// Ephemeral per-session Ed25519 keypair paired with its [`SessionCertificate`].
pub struct SessionKey {
    signing: SigningKey,
    certificate: SessionCertificate,
}

impl fmt::Debug for SessionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionKey")
            .field("session_id", &self.certificate.session_id)
            .field("session_public_key", &self.certificate.session_public_key)
            .finish_non_exhaustive()
    }
}

impl SessionKey {
    /// Generate a fresh per-session keypair for [`Harness::Hrdr`] and certify it
    /// with `install_key`.
    pub fn generate(
        install_key: &InstallKey,
        session_id: impl Into<String>,
        machine: Option<String>,
        now_secs: u64,
        ttl_secs: u64,
    ) -> Self {
        Self::generate_for_harness(
            install_key,
            session_id,
            machine,
            Harness::Hrdr,
            now_secs,
            ttl_secs,
        )
    }

    /// Generate a fresh per-session keypair for `harness` and certify it with
    /// `install_key`.
    pub fn generate_for_harness(
        install_key: &InstallKey,
        session_id: impl Into<String>,
        machine: Option<String>,
        harness: Harness,
        now_secs: u64,
        ttl_secs: u64,
    ) -> Self {
        let signing = random_signing_key();
        let pub_bytes = signing.verifying_key().to_bytes();
        let certificate = install_key.certify_session_for_harness(
            &pub_bytes,
            session_id,
            machine,
            harness,
            now_secs,
            now_secs.saturating_add(ttl_secs),
        );
        Self {
            signing,
            certificate,
        }
    }

    /// Re-certify this session keypair under a new `session_id` / validity window,
    /// preserving its certified [`Harness`].
    pub fn recertify(
        &mut self,
        install_key: &InstallKey,
        session_id: impl Into<String>,
        machine: Option<String>,
        now_secs: u64,
        ttl_secs: u64,
    ) {
        let pub_bytes = self.signing.verifying_key().to_bytes();
        let harness = self.certificate.harness;
        self.certificate = install_key.certify_session_for_harness(
            &pub_bytes,
            session_id,
            machine,
            harness,
            now_secs,
            now_secs.saturating_add(ttl_secs),
        );
    }

    /// The [`Harness`] certified for this session key.
    pub fn harness(&self) -> Harness {
        self.certificate.harness
    }

    /// The session's Ed25519 verifying key.
    pub fn verifying_key(&self) -> VerifyingKey {
        self.signing.verifying_key()
    }

    /// The raw 32-byte session public key.
    pub fn public_key_bytes(&self) -> [u8; PUBLIC_KEY_LENGTH] {
        self.signing.verifying_key().to_bytes()
    }

    /// Standard base64 encoding of the session public key.
    pub fn public_key_b64(&self) -> String {
        STANDARD.encode(self.public_key_bytes())
    }

    /// The current [`SessionCertificate`].
    pub fn certificate(&self) -> &SessionCertificate {
        &self.certificate
    }

    /// Issue a [`ChildCertificate`] binding `child_public_key` to `agent_id`
    /// under this session.
    pub fn certify_child(
        &self,
        child_public_key: &[u8; PUBLIC_KEY_LENGTH],
        agent_id: impl Into<String>,
        issued_at_secs: u64,
        expires_at_secs: u64,
    ) -> ChildCertificate {
        let mut cert = ChildCertificate {
            session_id: self.certificate.session_id.clone(),
            agent_id: agent_id.into(),
            child_public_key: STANDARD.encode(child_public_key),
            issued_at_secs,
            expires_at_secs,
            signature: String::new(),
        };
        let sig = self.signing.sign(&child_cert_signing_bytes(&cert));
        cert.signature = STANDARD.encode(sig.to_bytes());
        cert
    }

    /// Sign a [`SignedEnvelope`] as the session's `"main"` agent with a freshly
    /// generated `request_id`.
    pub fn sign_envelope(
        &self,
        recipient_session_id: impl Into<String>,
        recipient_agent: impl Into<String>,
        content_type: impl Into<String>,
        body: impl Into<String>,
    ) -> Result<SignedEnvelope, EnvelopeError> {
        self.sign_envelope_with_id(
            generate_request_id(),
            recipient_session_id,
            recipient_agent,
            content_type,
            body,
        )
    }

    /// Sign a [`SignedEnvelope`] as `"main"` using an explicit `request_id`.
    pub fn sign_envelope_with_id(
        &self,
        request_id: impl Into<String>,
        recipient_session_id: impl Into<String>,
        recipient_agent: impl Into<String>,
        content_type: impl Into<String>,
        body: impl Into<String>,
    ) -> Result<SignedEnvelope, EnvelopeError> {
        self.sign_envelope_with_attachments(
            request_id,
            recipient_session_id,
            recipient_agent,
            content_type,
            body,
            Vec::new(),
        )
    }

    /// Sign a [`SignedEnvelope`] as `"main"` with explicit `request_id` and
    /// cryptographically bound [`AttachmentManifest`]s.
    pub fn sign_envelope_with_attachments(
        &self,
        request_id: impl Into<String>,
        recipient_session_id: impl Into<String>,
        recipient_agent: impl Into<String>,
        content_type: impl Into<String>,
        body: impl Into<String>,
        attachments: Vec<AttachmentManifest>,
    ) -> Result<SignedEnvelope, EnvelopeError> {
        let request_id = request_id.into();
        if request_id.trim().is_empty() {
            return Err(EnvelopeError::EmptyRequestId);
        }
        let content_type = content_type.into();
        if !is_allowed_envelope_content_type(&content_type) {
            return Err(EnvelopeError::InvalidContentType(content_type));
        }
        if !attachments.is_empty() {
            validate_attachment_manifests(
                &attachments,
                PEER_ATTACHMENT_MAX_BYTES,
                PEER_ATTACHMENTS_TOTAL_MAX_BYTES,
                PEER_ATTACHMENTS_MAX_COUNT,
            )
            .map_err(|err| EnvelopeError::InvalidAttachment(err.to_string()))?;
        }
        let mut envelope = SignedEnvelope {
            request_id,
            sender_session_id: self.certificate.session_id.clone(),
            sender_agent: "main".to_string(),
            sender_machine: self.certificate.machine.clone(),
            harness: self.certificate.harness,
            recipient_session_id: recipient_session_id.into(),
            recipient_agent: recipient_agent.into(),
            content_type,
            body: body.into(),
            attachments,
            session_cert: self.certificate.clone(),
            child_cert: None,
            signature: String::new(),
        };
        let sig = self.signing.sign(&envelope_signing_bytes(&envelope));
        envelope.signature = STANDARD.encode(sig.to_bytes());
        Ok(envelope)
    }

    /// Sign one [`SignedAttachmentChunk`] as `"main"`.
    pub fn sign_attachment_chunk(
        &self,
        request_id: impl Into<String>,
        attachment_id: impl Into<String>,
        chunk_index: u32,
        data: &[u8],
    ) -> Result<SignedAttachmentChunk, EnvelopeError> {
        let request_id = request_id.into();
        if request_id.trim().is_empty() {
            return Err(EnvelopeError::EmptyRequestId);
        }
        let attachment_id = attachment_id.into();
        if !is_valid_request_id(&attachment_id) {
            return Err(EnvelopeError::InvalidAttachment(format!(
                "invalid attachment_id {attachment_id:?}"
            )));
        }
        if data.len() > ATTACHMENT_CHUNK_MAX_BYTES {
            return Err(EnvelopeError::InvalidAttachment(format!(
                "chunk size {} exceeds limit of {ATTACHMENT_CHUNK_MAX_BYTES} bytes",
                data.len()
            )));
        }
        let mut chunk = SignedAttachmentChunk {
            request_id,
            attachment_id,
            chunk_index,
            data_b64: STANDARD.encode(data),
            session_cert: self.certificate.clone(),
            child_cert: None,
            signature: String::new(),
        };
        let sig = self.signing.sign(&attachment_chunk_signing_bytes(&chunk));
        chunk.signature = STANDARD.encode(sig.to_bytes());
        Ok(chunk)
    }
}

/// Certificate signed by a [`SessionKey`] delegating identity to a sub-agent key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildCertificate {
    pub session_id: String,
    pub agent_id: String,
    pub child_public_key: String,
    pub issued_at_secs: u64,
    pub expires_at_secs: u64,
    pub signature: String,
}

/// Short-lived sub-agent Ed25519 keypair certified by its parent [`SessionKey`].
pub struct ChildKey {
    signing: SigningKey,
    session_cert: SessionCertificate,
    certificate: ChildCertificate,
}

impl fmt::Debug for ChildKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChildKey")
            .field("session_id", &self.certificate.session_id)
            .field("agent_id", &self.certificate.agent_id)
            .field("child_public_key", &self.certificate.child_public_key)
            .finish_non_exhaustive()
    }
}

impl ChildKey {
    /// Generate a short-lived keypair for `agent_id` certified by `session_key`.
    pub fn generate(
        session_key: &SessionKey,
        agent_id: impl Into<String>,
        now_secs: u64,
        ttl_secs: u64,
    ) -> Self {
        let signing = random_signing_key();
        let pub_bytes = signing.verifying_key().to_bytes();
        let certificate = session_key.certify_child(
            &pub_bytes,
            agent_id,
            now_secs,
            now_secs.saturating_add(ttl_secs),
        );
        Self {
            signing,
            session_cert: session_key.certificate().clone(),
            certificate,
        }
    }

    /// The sub-agent's Ed25519 verifying key.
    pub fn verifying_key(&self) -> VerifyingKey {
        self.signing.verifying_key()
    }

    /// The raw 32-byte sub-agent public key.
    pub fn public_key_bytes(&self) -> [u8; PUBLIC_KEY_LENGTH] {
        self.signing.verifying_key().to_bytes()
    }

    /// Standard base64 encoding of the sub-agent public key.
    pub fn public_key_b64(&self) -> String {
        STANDARD.encode(self.public_key_bytes())
    }

    /// The sub-agent's [`ChildCertificate`].
    pub fn certificate(&self) -> &ChildCertificate {
        &self.certificate
    }

    /// Sign a [`SignedEnvelope`] as this sub-agent with a freshly generated `request_id`.
    pub fn sign_envelope(
        &self,
        recipient_session_id: impl Into<String>,
        recipient_agent: impl Into<String>,
        content_type: impl Into<String>,
        body: impl Into<String>,
    ) -> Result<SignedEnvelope, EnvelopeError> {
        self.sign_envelope_with_id(
            generate_request_id(),
            recipient_session_id,
            recipient_agent,
            content_type,
            body,
        )
    }

    /// Sign a [`SignedEnvelope`] as this sub-agent using an explicit `request_id`.
    pub fn sign_envelope_with_id(
        &self,
        request_id: impl Into<String>,
        recipient_session_id: impl Into<String>,
        recipient_agent: impl Into<String>,
        content_type: impl Into<String>,
        body: impl Into<String>,
    ) -> Result<SignedEnvelope, EnvelopeError> {
        self.sign_envelope_with_attachments(
            request_id,
            recipient_session_id,
            recipient_agent,
            content_type,
            body,
            Vec::new(),
        )
    }

    /// Sign a [`SignedEnvelope`] as this sub-agent with explicit `request_id`
    /// and cryptographically bound [`AttachmentManifest`]s.
    pub fn sign_envelope_with_attachments(
        &self,
        request_id: impl Into<String>,
        recipient_session_id: impl Into<String>,
        recipient_agent: impl Into<String>,
        content_type: impl Into<String>,
        body: impl Into<String>,
        attachments: Vec<AttachmentManifest>,
    ) -> Result<SignedEnvelope, EnvelopeError> {
        let request_id = request_id.into();
        if request_id.trim().is_empty() {
            return Err(EnvelopeError::EmptyRequestId);
        }
        let content_type = content_type.into();
        if !is_allowed_envelope_content_type(&content_type) {
            return Err(EnvelopeError::InvalidContentType(content_type));
        }
        if !attachments.is_empty() {
            validate_attachment_manifests(
                &attachments,
                PEER_ATTACHMENT_MAX_BYTES,
                PEER_ATTACHMENTS_TOTAL_MAX_BYTES,
                PEER_ATTACHMENTS_MAX_COUNT,
            )
            .map_err(|err| EnvelopeError::InvalidAttachment(err.to_string()))?;
        }
        let mut envelope = SignedEnvelope {
            request_id,
            sender_session_id: self.certificate.session_id.clone(),
            sender_agent: self.certificate.agent_id.clone(),
            sender_machine: self.session_cert.machine.clone(),
            harness: self.session_cert.harness,
            recipient_session_id: recipient_session_id.into(),
            recipient_agent: recipient_agent.into(),
            content_type,
            body: body.into(),
            attachments,
            session_cert: self.session_cert.clone(),
            child_cert: Some(self.certificate.clone()),
            signature: String::new(),
        };
        let sig = self.signing.sign(&envelope_signing_bytes(&envelope));
        envelope.signature = STANDARD.encode(sig.to_bytes());
        Ok(envelope)
    }

    /// Sign one [`SignedAttachmentChunk`] as this sub-agent.
    pub fn sign_attachment_chunk(
        &self,
        request_id: impl Into<String>,
        attachment_id: impl Into<String>,
        chunk_index: u32,
        data: &[u8],
    ) -> Result<SignedAttachmentChunk, EnvelopeError> {
        let request_id = request_id.into();
        if request_id.trim().is_empty() {
            return Err(EnvelopeError::EmptyRequestId);
        }
        let attachment_id = attachment_id.into();
        if !is_valid_request_id(&attachment_id) {
            return Err(EnvelopeError::InvalidAttachment(format!(
                "invalid attachment_id {attachment_id:?}"
            )));
        }
        if data.len() > ATTACHMENT_CHUNK_MAX_BYTES {
            return Err(EnvelopeError::InvalidAttachment(format!(
                "chunk size {} exceeds limit of {ATTACHMENT_CHUNK_MAX_BYTES} bytes",
                data.len()
            )));
        }
        let mut chunk = SignedAttachmentChunk {
            request_id,
            attachment_id,
            chunk_index,
            data_b64: STANDARD.encode(data),
            session_cert: self.session_cert.clone(),
            child_cert: Some(self.certificate.clone()),
            signature: String::new(),
        };
        let sig = self.signing.sign(&attachment_chunk_signing_bytes(&chunk));
        chunk.signature = STANDARD.encode(sig.to_bytes());
        Ok(chunk)
    }
}

/// Transport-agnostic signed peer message envelope.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedEnvelope {
    pub request_id: String,
    pub sender_session_id: String,
    pub sender_agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_machine: Option<String>,
    pub harness: Harness,
    pub recipient_session_id: String,
    pub recipient_agent: String,
    #[serde(default = "default_content_type")]
    pub content_type: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentManifest>,
    pub session_cert: SessionCertificate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_cert: Option<ChildCertificate>,
    pub signature: String,
}

impl fmt::Debug for SignedEnvelope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Deliberately omit `body` so message content never leaks into debug logs.
        f.debug_struct("SignedEnvelope")
            .field("request_id", &self.request_id)
            .field("sender_session_id", &self.sender_session_id)
            .field("sender_agent", &self.sender_agent)
            .field("sender_machine", &self.sender_machine)
            .field("harness", &self.harness)
            .field("recipient_session_id", &self.recipient_session_id)
            .field("recipient_agent", &self.recipient_agent)
            .field("content_type", &self.content_type)
            .field("body_bytes", &self.body.len())
            .field("attachments", &self.attachments.len())
            .field("has_child_cert", &self.child_cert.is_some())
            .finish_non_exhaustive()
    }
}

/// Cryptographically verified sender provenance extracted from a [`SignedEnvelope`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSender {
    pub session_id: String,
    pub agent: String,
    pub machine: Option<String>,
    pub harness: Harness,
    pub install_public_key: [u8; PUBLIC_KEY_LENGTH],
    pub fingerprint: String,
}

/// Reason a [`SignedEnvelope`] failed signing or verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvelopeError {
    EmptyRequestId,
    InvalidContentType(String),
    InvalidEncoding(&'static str),
    PinnedKeyMismatch { expected: String, actual: String },
    SessionCertExpired,
    SessionCertNotYetValid,
    SessionCertInvalidSignature,
    SessionIdMismatch,
    MachineMismatch,
    HarnessMismatch,
    MissingChildCert,
    UnexpectedChildCert,
    ChildCertExpired,
    ChildCertNotYetValid,
    ChildCertInvalidSignature,
    ChildCertSessionMismatch,
    ChildCertAgentMismatch,
    InvalidAttachment(String),
    InvalidSignature,
}

impl fmt::Display for EnvelopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyRequestId => write!(f, "envelope request_id must not be empty"),
            Self::InvalidContentType(ct) => {
                write!(
                    f,
                    "unsupported envelope content_type {ct:?}; expected text/* or a supported hrdr control media type"
                )
            }
            Self::InvalidEncoding(field) => write!(f, "invalid cryptographic encoding in {field}"),
            Self::PinnedKeyMismatch { expected, actual } => {
                write!(f, "install key mismatch: expected {expected}, got {actual}")
            }
            Self::SessionCertExpired => write!(f, "session certificate has expired"),
            Self::SessionCertNotYetValid => write!(f, "session certificate is not yet valid"),
            Self::SessionCertInvalidSignature => {
                write!(f, "session certificate signature is invalid")
            }
            Self::SessionIdMismatch => {
                write!(
                    f,
                    "envelope sender_session_id does not match session certificate"
                )
            }
            Self::MachineMismatch => {
                write!(
                    f,
                    "envelope sender_machine does not match session certificate"
                )
            }
            Self::HarnessMismatch => {
                write!(f, "envelope harness does not match session certificate")
            }
            Self::MissingChildCert => {
                write!(f, "sub-agent envelope requires a child certificate")
            }
            Self::UnexpectedChildCert => {
                write!(f, "main agent envelope must not carry a child certificate")
            }
            Self::ChildCertExpired => write!(f, "child certificate has expired"),
            Self::ChildCertNotYetValid => write!(f, "child certificate is not yet valid"),
            Self::ChildCertInvalidSignature => {
                write!(f, "child certificate signature is invalid")
            }
            Self::ChildCertSessionMismatch => {
                write!(f, "child certificate session_id does not match envelope")
            }
            Self::ChildCertAgentMismatch => {
                write!(f, "child certificate agent_id does not match envelope")
            }
            Self::InvalidAttachment(reason) => write!(f, "invalid attachment manifest: {reason}"),
            Self::InvalidSignature => write!(f, "envelope signature is invalid"),
        }
    }
}

impl std::error::Error for EnvelopeError {}

/// Verify the full trust chain (`InstallKey` -> `SessionKey`, and optionally
/// `ChildKey`) and signature of `envelope` at `now_secs` with zero clock-skew
/// tolerance.
///
/// When `pinned_install_key` is `Some`, the certificate's `install_public_key`
/// must match it byte-for-byte.
pub fn verify_envelope(
    envelope: &SignedEnvelope,
    now_secs: u64,
    pinned_install_key: Option<&[u8; PUBLIC_KEY_LENGTH]>,
) -> Result<VerifiedSender, EnvelopeError> {
    verify_envelope_with_skew(envelope, now_secs, 0, pinned_install_key)
}

/// Verify the full trust chain and signature of `envelope` at `now_secs`,
/// allowing up to `clock_skew_secs` of NTP drift on certificate validity bounds.
///
/// When `pinned_install_key` is `Some`, the certificate's `install_public_key`
/// must match it byte-for-byte.
pub fn verify_envelope_with_skew(
    envelope: &SignedEnvelope,
    now_secs: u64,
    clock_skew_secs: u64,
    pinned_install_key: Option<&[u8; PUBLIC_KEY_LENGTH]>,
) -> Result<VerifiedSender, EnvelopeError> {
    if envelope.request_id.trim().is_empty() {
        return Err(EnvelopeError::EmptyRequestId);
    }
    if !is_allowed_envelope_content_type(&envelope.content_type) {
        return Err(EnvelopeError::InvalidContentType(
            envelope.content_type.clone(),
        ));
    }
    if !envelope.attachments.is_empty() {
        validate_attachment_manifests(
            &envelope.attachments,
            PEER_ATTACHMENT_MAX_BYTES,
            PEER_ATTACHMENTS_TOTAL_MAX_BYTES,
            PEER_ATTACHMENTS_MAX_COUNT,
        )
        .map_err(|err| EnvelopeError::InvalidAttachment(err.to_string()))?;
    }

    let install_pk_bytes = decode_key_bytes(
        &envelope.session_cert.install_public_key,
        "install_public_key",
    )?;
    if let Some(pinned) = pinned_install_key
        && &install_pk_bytes != pinned
    {
        return Err(EnvelopeError::PinnedKeyMismatch {
            expected: fingerprint_from_bytes(pinned),
            actual: fingerprint_from_bytes(&install_pk_bytes),
        });
    }
    let install_vk = VerifyingKey::from_bytes(&install_pk_bytes)
        .map_err(|_| EnvelopeError::InvalidEncoding("install_public_key"))?;

    let session_pk_bytes = decode_key_bytes(
        &envelope.session_cert.session_public_key,
        "session_public_key",
    )?;
    let session_vk = VerifyingKey::from_bytes(&session_pk_bytes)
        .map_err(|_| EnvelopeError::InvalidEncoding("session_public_key"))?;

    let session_cert_sig =
        decode_signature(&envelope.session_cert.signature, "session_cert.signature")?;
    install_vk
        .verify_strict(
            &session_cert_signing_bytes(&envelope.session_cert),
            &session_cert_sig,
        )
        .map_err(|_| EnvelopeError::SessionCertInvalidSignature)?;

    if envelope.session_cert.expires_at_secs <= envelope.session_cert.issued_at_secs
        || now_secs
            >= envelope
                .session_cert
                .expires_at_secs
                .saturating_add(clock_skew_secs)
    {
        return Err(EnvelopeError::SessionCertExpired);
    }
    if now_secs.saturating_add(clock_skew_secs) < envelope.session_cert.issued_at_secs {
        return Err(EnvelopeError::SessionCertNotYetValid);
    }
    if envelope.session_cert.session_id != envelope.sender_session_id {
        return Err(EnvelopeError::SessionIdMismatch);
    }
    if envelope.session_cert.machine != envelope.sender_machine {
        return Err(EnvelopeError::MachineMismatch);
    }
    if envelope.session_cert.harness != envelope.harness {
        return Err(EnvelopeError::HarnessMismatch);
    }

    let signing_vk = if envelope.sender_agent == "main" {
        if envelope.child_cert.is_some() {
            return Err(EnvelopeError::UnexpectedChildCert);
        }
        session_vk
    } else {
        let Some(child_cert) = &envelope.child_cert else {
            return Err(EnvelopeError::MissingChildCert);
        };
        let child_pk_bytes =
            decode_key_bytes(&child_cert.child_public_key, "child_cert.child_public_key")?;
        let child_vk = VerifyingKey::from_bytes(&child_pk_bytes)
            .map_err(|_| EnvelopeError::InvalidEncoding("child_cert.child_public_key"))?;
        let child_sig = decode_signature(&child_cert.signature, "child_cert.signature")?;
        session_vk
            .verify_strict(&child_cert_signing_bytes(child_cert), &child_sig)
            .map_err(|_| EnvelopeError::ChildCertInvalidSignature)?;

        if child_cert.expires_at_secs <= child_cert.issued_at_secs
            || now_secs >= child_cert.expires_at_secs.saturating_add(clock_skew_secs)
        {
            return Err(EnvelopeError::ChildCertExpired);
        }
        if now_secs.saturating_add(clock_skew_secs) < child_cert.issued_at_secs {
            return Err(EnvelopeError::ChildCertNotYetValid);
        }
        if child_cert.session_id != envelope.sender_session_id {
            return Err(EnvelopeError::ChildCertSessionMismatch);
        }
        if child_cert.agent_id != envelope.sender_agent {
            return Err(EnvelopeError::ChildCertAgentMismatch);
        }
        child_vk
    };

    let env_sig = decode_signature(&envelope.signature, "envelope.signature")?;
    signing_vk
        .verify_strict(&envelope_signing_bytes(envelope), &env_sig)
        .map_err(|_| EnvelopeError::InvalidSignature)?;

    Ok(VerifiedSender {
        session_id: envelope.sender_session_id.clone(),
        agent: envelope.sender_agent.clone(),
        machine: envelope.sender_machine.clone(),
        harness: envelope.harness,
        install_public_key: install_pk_bytes,
        fingerprint: fingerprint_from_bytes(&install_pk_bytes),
    })
}

/// Verify the full trust chain (`InstallKey` -> `SessionKey`, and optionally
/// `ChildKey`) and signature of `chunk` at `now_secs` with zero clock-skew
/// tolerance.
pub fn verify_attachment_chunk(
    chunk: &SignedAttachmentChunk,
    now_secs: u64,
    pinned_install_key: Option<&[u8; PUBLIC_KEY_LENGTH]>,
) -> Result<VerifiedSender, EnvelopeError> {
    verify_attachment_chunk_with_skew(chunk, now_secs, 0, pinned_install_key)
}

/// Verify the full trust chain and signature of `chunk` at `now_secs`,
/// allowing up to `clock_skew_secs` of NTP drift on certificate validity
/// bounds.
pub fn verify_attachment_chunk_with_skew(
    chunk: &SignedAttachmentChunk,
    now_secs: u64,
    clock_skew_secs: u64,
    pinned_install_key: Option<&[u8; PUBLIC_KEY_LENGTH]>,
) -> Result<VerifiedSender, EnvelopeError> {
    if chunk.request_id.trim().is_empty() {
        return Err(EnvelopeError::EmptyRequestId);
    }
    if !is_valid_request_id(&chunk.attachment_id) {
        return Err(EnvelopeError::InvalidAttachment(format!(
            "invalid attachment_id {:?}",
            chunk.attachment_id
        )));
    }

    let install_pk_bytes =
        decode_key_bytes(&chunk.session_cert.install_public_key, "install_public_key")?;
    if let Some(pinned) = pinned_install_key
        && &install_pk_bytes != pinned
    {
        return Err(EnvelopeError::PinnedKeyMismatch {
            expected: fingerprint_from_bytes(pinned),
            actual: fingerprint_from_bytes(&install_pk_bytes),
        });
    }
    let install_vk = VerifyingKey::from_bytes(&install_pk_bytes)
        .map_err(|_| EnvelopeError::InvalidEncoding("install_public_key"))?;

    let session_pk_bytes =
        decode_key_bytes(&chunk.session_cert.session_public_key, "session_public_key")?;
    let session_vk = VerifyingKey::from_bytes(&session_pk_bytes)
        .map_err(|_| EnvelopeError::InvalidEncoding("session_public_key"))?;

    let session_cert_sig =
        decode_signature(&chunk.session_cert.signature, "session_cert.signature")?;
    install_vk
        .verify_strict(
            &session_cert_signing_bytes(&chunk.session_cert),
            &session_cert_sig,
        )
        .map_err(|_| EnvelopeError::SessionCertInvalidSignature)?;

    if chunk.session_cert.expires_at_secs <= chunk.session_cert.issued_at_secs
        || now_secs
            >= chunk
                .session_cert
                .expires_at_secs
                .saturating_add(clock_skew_secs)
    {
        return Err(EnvelopeError::SessionCertExpired);
    }
    if now_secs.saturating_add(clock_skew_secs) < chunk.session_cert.issued_at_secs {
        return Err(EnvelopeError::SessionCertNotYetValid);
    }

    let (signing_vk, agent) = match &chunk.child_cert {
        None => (session_vk, "main".to_string()),
        Some(child_cert) => {
            let child_pk_bytes =
                decode_key_bytes(&child_cert.child_public_key, "child_cert.child_public_key")?;
            let child_vk = VerifyingKey::from_bytes(&child_pk_bytes)
                .map_err(|_| EnvelopeError::InvalidEncoding("child_cert.child_public_key"))?;
            let child_sig = decode_signature(&child_cert.signature, "child_cert.signature")?;
            session_vk
                .verify_strict(&child_cert_signing_bytes(child_cert), &child_sig)
                .map_err(|_| EnvelopeError::ChildCertInvalidSignature)?;

            if child_cert.expires_at_secs <= child_cert.issued_at_secs
                || now_secs >= child_cert.expires_at_secs.saturating_add(clock_skew_secs)
            {
                return Err(EnvelopeError::ChildCertExpired);
            }
            if now_secs.saturating_add(clock_skew_secs) < child_cert.issued_at_secs {
                return Err(EnvelopeError::ChildCertNotYetValid);
            }
            if child_cert.session_id != chunk.session_cert.session_id {
                return Err(EnvelopeError::ChildCertSessionMismatch);
            }
            (child_vk, child_cert.agent_id.clone())
        }
    };

    let chunk_sig = decode_signature(&chunk.signature, "chunk.signature")?;
    signing_vk
        .verify_strict(&attachment_chunk_signing_bytes(chunk), &chunk_sig)
        .map_err(|_| EnvelopeError::InvalidSignature)?;

    Ok(VerifiedSender {
        session_id: chunk.session_cert.session_id.clone(),
        agent,
        machine: chunk.session_cert.machine.clone(),
        harness: chunk.session_cert.harness,
        install_public_key: install_pk_bytes,
        fingerprint: fingerprint_from_bytes(&install_pk_bytes),
    })
}

fn decode_key_bytes(
    encoded: &str,
    field: &'static str,
) -> Result<[u8; PUBLIC_KEY_LENGTH], EnvelopeError> {
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| EnvelopeError::InvalidEncoding(field))?;
    bytes
        .try_into()
        .map_err(|_| EnvelopeError::InvalidEncoding(field))
}

fn decode_signature(encoded: &str, field: &'static str) -> Result<Signature, EnvelopeError> {
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| EnvelopeError::InvalidEncoding(field))?;
    let arr: [u8; SIGNATURE_LENGTH] = bytes
        .try_into()
        .map_err(|_| EnvelopeError::InvalidEncoding(field))?;
    Ok(Signature::from_bytes(&arr))
}

fn push_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    buf.extend_from_slice(bytes);
}

fn push_str(buf: &mut Vec<u8>, value: &str) {
    push_bytes(buf, value.as_bytes());
}

fn push_opt_str(buf: &mut Vec<u8>, value: Option<&str>) {
    match value {
        None => buf.push(0),
        Some(s) => {
            buf.push(1);
            push_str(buf, s);
        }
    }
}

fn push_u64(buf: &mut Vec<u8>, value: u64) {
    buf.extend_from_slice(&value.to_be_bytes());
}

fn session_cert_signing_bytes(cert: &SessionCertificate) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(SESSION_CERT_DOMAIN);
    push_str(&mut buf, &cert.install_public_key);
    push_str(&mut buf, &cert.session_public_key);
    push_str(&mut buf, &cert.session_id);
    push_opt_str(&mut buf, cert.machine.as_deref());
    push_str(&mut buf, cert.harness.as_str());
    push_u64(&mut buf, cert.issued_at_secs);
    push_u64(&mut buf, cert.expires_at_secs);
    buf
}

fn child_cert_signing_bytes(cert: &ChildCertificate) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(CHILD_CERT_DOMAIN);
    push_str(&mut buf, &cert.session_id);
    push_str(&mut buf, &cert.agent_id);
    push_str(&mut buf, &cert.child_public_key);
    push_u64(&mut buf, cert.issued_at_secs);
    push_u64(&mut buf, cert.expires_at_secs);
    buf
}

fn envelope_signing_bytes(envelope: &SignedEnvelope) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(ENVELOPE_DOMAIN);
    push_str(&mut buf, &envelope.request_id);
    push_str(&mut buf, &envelope.sender_session_id);
    push_str(&mut buf, &envelope.sender_agent);
    push_opt_str(&mut buf, envelope.sender_machine.as_deref());
    push_str(&mut buf, envelope.harness.as_str());
    push_str(&mut buf, &envelope.recipient_session_id);
    push_str(&mut buf, &envelope.recipient_agent);
    push_str(&mut buf, &envelope.content_type);
    push_str(&mut buf, &envelope.body);
    push_u64(&mut buf, envelope.attachments.len() as u64);
    for att in &envelope.attachments {
        push_str(&mut buf, &att.attachment_id);
        push_str(&mut buf, &att.filename);
        push_str(&mut buf, &att.media_type);
        push_u64(&mut buf, att.byte_len);
        push_str(&mut buf, &att.sha256);
        push_u64(&mut buf, u64::from(att.chunk_count));
    }
    push_bytes(
        &mut buf,
        &session_cert_signing_bytes(&envelope.session_cert),
    );
    push_str(&mut buf, &envelope.session_cert.signature);
    match &envelope.child_cert {
        None => buf.push(0),
        Some(child) => {
            buf.push(1);
            push_bytes(&mut buf, &child_cert_signing_bytes(child));
            push_str(&mut buf, &child.signature);
        }
    }
    buf
}

fn attachment_chunk_signing_bytes(chunk: &SignedAttachmentChunk) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(ATTACHMENT_CHUNK_DOMAIN);
    push_str(&mut buf, &chunk.request_id);
    push_str(&mut buf, &chunk.attachment_id);
    push_u64(&mut buf, u64::from(chunk.chunk_index));
    push_str(&mut buf, &chunk.data_b64);
    push_bytes(&mut buf, &session_cert_signing_bytes(&chunk.session_cert));
    push_str(&mut buf, &chunk.session_cert.signature);
    match &chunk.child_cert {
        None => buf.push(0),
        Some(child) => {
            buf.push(1);
            push_bytes(&mut buf, &child_cert_signing_bytes(child));
            push_str(&mut buf, &child.signature);
        }
    }
    buf
}

/// Bounded, TTL-evicting cache of accepted `request_id`s on the receiver.
#[derive(Debug)]
pub struct RequestDedupe {
    capacity: usize,
    ttl: Duration,
    seen: HashMap<String, Instant>,
    order: VecDeque<(String, Instant)>,
}

impl Default for RequestDedupe {
    fn default() -> Self {
        Self::new(DEDUPE_CAPACITY, DEDUPE_TTL)
    }
}

impl RequestDedupe {
    pub fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            capacity,
            ttl,
            seen: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn evict_expired(&mut self, now: Instant) {
        while let Some((_, recorded_at)) = self.order.front() {
            if now.saturating_duration_since(*recorded_at) >= self.ttl {
                if let Some((id, ts)) = self.order.pop_front()
                    && self.seen.get(&id).copied() == Some(ts)
                {
                    self.seen.remove(&id);
                }
            } else {
                break;
            }
        }
    }

    /// Returns `true` if `request_id` was accepted within the TTL window.
    pub fn contains(&mut self, request_id: &str, now: Instant) -> bool {
        self.evict_expired(now);
        self.seen.contains_key(request_id)
    }

    /// Record `request_id` as accepted at `now`, evicting the oldest entry if
    /// the cache is at capacity.
    pub fn record(&mut self, request_id: String, now: Instant) {
        self.evict_expired(now);
        if self.capacity == 0 || self.seen.contains_key(&request_id) {
            return;
        }
        while self.seen.len() >= self.capacity {
            let Some((oldest_id, oldest_ts)) = self.order.pop_front() else {
                break;
            };
            if self.seen.get(&oldest_id).copied() == Some(oldest_ts) {
                self.seen.remove(&oldest_id);
            }
        }
        self.seen.insert(request_id.clone(), now);
        self.order.push_back((request_id, now));
    }

    /// Number of currently retained request ids (excluding already-evicted entries).
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_key_creates_reloads_and_enforces_unix_0600_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nested").join(INSTALL_KEY_FILENAME);

        let created = InstallKey::load_or_create(&nested).unwrap();
        assert!(created.fingerprint().starts_with("sha256:"));
        assert_eq!(created.fingerprint().len(), "sha256:".len() + 64);
        assert_eq!(
            created.fingerprint(),
            fingerprint_from_bytes(&created.public_key_bytes())
        );

        let reloaded = InstallKey::load_or_create(&nested).unwrap();
        assert_eq!(created.public_key_bytes(), reloaded.public_key_bytes());
        assert_eq!(created.public_key_b64(), reloaded.public_key_b64());
        assert_eq!(created.fingerprint(), reloaded.fingerprint());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            let dir_mode = std::fs::metadata(nested.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);

            std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o644)).unwrap();
            let err = InstallKey::load_or_create(&nested).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

            std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o660)).unwrap();
            let err = InstallKey::load_or_create(&nested).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

            std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o600)).unwrap();
            let symlink_path = dir.path().join("install.key.link");
            std::os::unix::fs::symlink(&nested, &symlink_path).unwrap();
            let err = InstallKey::load_or_create(&symlink_path).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn session_and_child_certificate_chains_verify_cleanly() {
        let now = 1_700_000_000;
        let install = InstallKey::generate();
        let session = SessionKey::generate(
            &install,
            "session-a",
            Some("box-1".into()),
            now,
            DEFAULT_SESSION_CERT_TTL_SECS,
        );
        let child = ChildKey::generate(&session, "task-42", now, DEFAULT_CHILD_CERT_TTL_SECS);

        let main_env = session
            .sign_envelope("session-b", "main", DEFAULT_CONTENT_TYPE, "# Hello")
            .unwrap();
        let verified_main =
            verify_envelope(&main_env, now + 10, Some(&install.public_key_bytes())).unwrap();
        assert_eq!(verified_main.session_id, "session-a");
        assert_eq!(verified_main.agent, "main");
        assert_eq!(verified_main.machine.as_deref(), Some("box-1"));
        assert_eq!(verified_main.install_public_key, install.public_key_bytes());
        assert_eq!(verified_main.fingerprint, install.fingerprint());

        let child_env = child
            .sign_envelope("session-b", "main", "text/plain", "sub-agent note")
            .unwrap();
        let verified_child =
            verify_envelope(&child_env, now + 10, Some(&install.public_key_bytes())).unwrap();
        assert_eq!(verified_child.session_id, "session-a");
        assert_eq!(verified_child.agent, "task-42");
        assert_eq!(verified_child.machine.as_deref(), Some("box-1"));
        assert_eq!(verified_child.fingerprint, install.fingerprint());
    }

    #[test]
    fn envelope_verification_refuses_tampering_expiry_mismatches_and_bad_types() {
        let now = 1_700_000_000;
        let install = InstallKey::generate();
        let other_install = InstallKey::generate();
        let session = SessionKey::generate(&install, "session-a", None, now, 300);
        let child = ChildKey::generate(&session, "task-7", now, 120);

        let valid_main = session
            .sign_envelope("session-b", "main", DEFAULT_CONTENT_TYPE, "original body")
            .unwrap();
        let valid_child = child
            .sign_envelope("session-b", "main", DEFAULT_CONTENT_TYPE, "child body")
            .unwrap();

        // Tampered body
        let mut tampered_body = valid_main.clone();
        tampered_body.body = "evil body".into();
        assert_eq!(
            verify_envelope(&tampered_body, now + 1, None),
            Err(EnvelopeError::InvalidSignature)
        );

        // Tampered content_type
        let mut tampered_ct = valid_main.clone();
        tampered_ct.content_type = "text/plain".into();
        assert_eq!(
            verify_envelope(&tampered_ct, now + 1, None),
            Err(EnvelopeError::InvalidSignature)
        );

        // Bad signature
        let mut bad_sig = valid_main.clone();
        bad_sig.signature = STANDARD.encode([0u8; SIGNATURE_LENGTH]);
        assert_eq!(
            verify_envelope(&bad_sig, now + 1, None),
            Err(EnvelopeError::InvalidSignature)
        );

        // Expired session cert
        assert_eq!(
            verify_envelope(&valid_main, now + 300, None),
            Err(EnvelopeError::SessionCertExpired)
        );

        // Not yet valid session cert
        assert_eq!(
            verify_envelope(&valid_main, now - 1, None),
            Err(EnvelopeError::SessionCertNotYetValid)
        );

        // Expired child cert (while session cert is still valid)
        assert_eq!(
            verify_envelope(&valid_child, now + 120, None),
            Err(EnvelopeError::ChildCertExpired)
        );

        // Mismatched agent_id in child cert
        let mut wrong_agent = valid_child.clone();
        wrong_agent.sender_agent = "task-999".into();
        assert_eq!(
            verify_envelope(&wrong_agent, now + 1, None),
            Err(EnvelopeError::ChildCertAgentMismatch)
        );

        // Missing child cert for sub-agent
        let mut missing_child = valid_child.clone();
        missing_child.child_cert = None;
        assert_eq!(
            verify_envelope(&missing_child, now + 1, None),
            Err(EnvelopeError::MissingChildCert)
        );

        // Unexpected child cert for main
        let mut unexpected_child = valid_main.clone();
        unexpected_child.child_cert = Some(child.certificate().clone());
        assert_eq!(
            verify_envelope(&unexpected_child, now + 1, None),
            Err(EnvelopeError::UnexpectedChildCert)
        );

        // Mismatched pinned install key
        assert!(matches!(
            verify_envelope(
                &valid_main,
                now + 1,
                Some(&other_install.public_key_bytes())
            ),
            Err(EnvelopeError::PinnedKeyMismatch { .. })
        ));

        // Non-text content_type refused on sign and verify
        assert!(matches!(
            session.sign_envelope("session-b", "main", "application/json", "{}"),
            Err(EnvelopeError::InvalidContentType(_))
        ));
        assert!(matches!(
            session.sign_envelope("session-b", "main", "", "empty"),
            Err(EnvelopeError::InvalidContentType(_))
        ));
        let mut bad_ct = valid_main.clone();
        bad_ct.content_type = "image/png".into();
        assert_eq!(
            verify_envelope(&bad_ct, now + 1, None),
            Err(EnvelopeError::InvalidContentType("image/png".into()))
        );
    }

    #[test]
    fn default_content_type_is_markdown_and_other_text_types_are_accepted() {
        assert_eq!(DEFAULT_CONTENT_TYPE, "text/markdown");
        assert!(is_valid_text_content_type("text/markdown"));
        assert!(is_valid_text_content_type("text/plain"));
        assert!(is_valid_text_content_type("text/plain; charset=utf-8"));
        assert!(is_valid_text_content_type("text/x-diff"));
        assert!(!is_valid_text_content_type("text/"));
        assert!(!is_valid_text_content_type("application/octet-stream"));
        assert!(!is_valid_text_content_type(""));

        let now = 1_700_000_000;
        let install = InstallKey::generate();
        let session = SessionKey::generate(&install, "s1", None, now, 300);
        let env = session
            .sign_envelope("s2", "main", "text/csv; charset=utf-8", "a,b\n1,2")
            .unwrap();
        assert!(verify_envelope(&env, now + 1, None).is_ok());

        // Deserializing an envelope without `content_type` defaults to `text/markdown`.
        let mut json = serde_json::to_value(
            session
                .sign_envelope("s2", "main", DEFAULT_CONTENT_TYPE, "hi")
                .unwrap(),
        )
        .unwrap();
        json.as_object_mut().unwrap().remove("content_type");
        let parsed: SignedEnvelope = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.content_type, "text/markdown");
        assert!(verify_envelope(&parsed, now + 1, None).is_ok());
    }

    #[test]
    fn request_dedupe_bounds_capacity_and_evicts_expired_entries() {
        let start = Instant::now();
        let mut dedupe = RequestDedupe::new(2, Duration::from_secs(60));
        assert!(!dedupe.contains("r1", start));
        dedupe.record("r1".into(), start);
        dedupe.record("r2".into(), start + Duration::from_secs(10));
        assert!(dedupe.contains("r1", start + Duration::from_secs(20)));
        assert!(dedupe.contains("r2", start + Duration::from_secs(20)));

        // Capacity eviction drops oldest (`r1`).
        dedupe.record("r3".into(), start + Duration::from_secs(30));
        assert_eq!(dedupe.len(), 2);
        assert!(!dedupe.contains("r1", start + Duration::from_secs(30)));
        assert!(dedupe.contains("r2", start + Duration::from_secs(30)));
        assert!(dedupe.contains("r3", start + Duration::from_secs(30)));

        // TTL eviction drops `r2` at start+70s while keeping `r3`.
        assert!(!dedupe.contains("r2", start + Duration::from_secs(70)));
        assert!(dedupe.contains("r3", start + Duration::from_secs(70)));
        assert_eq!(dedupe.len(), 1);
    }

    #[test]
    fn signed_envelope_debug_never_prints_message_body() {
        let now = 1_700_000_000;
        let install = InstallKey::generate();
        let session = SessionKey::generate(&install, "s1", None, now, 300);
        let env = session
            .sign_envelope("s2", "main", DEFAULT_CONTENT_TYPE, "TOP_SECRET_PAYLOAD")
            .unwrap();
        let debug = format!("{env:?}");
        assert!(!debug.contains("TOP_SECRET_PAYLOAD"));
        assert!(debug.contains("body_bytes"));
    }

    #[test]
    fn install_key_derives_deterministic_noise_x25519_keypair_matching_snow() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INSTALL_KEY_FILENAME);
        let first = InstallKey::load_or_create(&path).unwrap();
        let reloaded = InstallKey::load_or_create(&path).unwrap();
        let other = InstallKey::generate();

        let kp1 = first.noise_keypair();
        let kp2 = reloaded.noise_keypair();
        let kp_other = other.noise_keypair();

        assert_eq!(kp1, kp2);
        assert_ne!(kp1.public, kp_other.public);
        assert_ne!(kp1.private, kp_other.private);

        // Verify Debug never leaks the private key bytes or base64 encoding.
        let debug = format!("{kp1:?}");
        assert!(debug.contains(&kp1.public_key_b64()));
        assert!(!debug.contains(&STANDARD.encode(kp1.private)));
        assert!(!debug.contains("private"));

        // Verify `snow::Builder` accepts the derived keypair and derives the exact same public key.
        let params: snow::params::NoiseParams =
            "Noise_IK_25519_ChaChaPoly_BLAKE2s".parse().unwrap();
        let mut initiator = snow::Builder::new(params.clone())
            .local_private_key(&kp1.private)
            .unwrap()
            .remote_public_key(&kp_other.public)
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut responder = snow::Builder::new(params)
            .local_private_key(&kp_other.private)
            .unwrap()
            .build_responder()
            .unwrap();

        let mut msg1 = vec![0u8; 256];
        let mut out = vec![0u8; 256];
        let n1 = initiator.write_message(&[], &mut msg1).unwrap();
        responder.read_message(&msg1[..n1], &mut out).unwrap();
        assert_eq!(
            responder.get_remote_static(),
            Some(kp1.public.as_slice()),
            "snow must compute the exact same static public key from the derived private key"
        );
    }

    #[test]
    fn verify_envelope_with_skew_allows_bounded_ntp_drift_and_rejects_excess() {
        let now = 1_700_000_000;
        let install = InstallKey::generate();
        let session = SessionKey::generate(&install, "s1", None, now, 300);
        let env = session
            .sign_envelope("s2", "main", DEFAULT_CONTENT_TYPE, "hello")
            .unwrap();

        // Within 60s before issued_at and after expires_at succeeds with DEFAULT_CLOCK_SKEW_SECS.
        assert!(verify_envelope_with_skew(&env, now - 60, DEFAULT_CLOCK_SKEW_SECS, None).is_ok());
        assert!(verify_envelope_with_skew(&env, now + 359, DEFAULT_CLOCK_SKEW_SECS, None).is_ok());

        // Beyond 60s skew is refused.
        assert_eq!(
            verify_envelope_with_skew(&env, now - 61, DEFAULT_CLOCK_SKEW_SECS, None),
            Err(EnvelopeError::SessionCertNotYetValid)
        );
        assert_eq!(
            verify_envelope_with_skew(&env, now + 360, DEFAULT_CLOCK_SKEW_SECS, None),
            Err(EnvelopeError::SessionCertExpired)
        );

        // Strict `verify_envelope` remains zero-skew.
        assert_eq!(
            verify_envelope(&env, now - 1, None),
            Err(EnvelopeError::SessionCertNotYetValid)
        );
        assert_eq!(
            verify_envelope(&env, now + 300, None),
            Err(EnvelopeError::SessionCertExpired)
        );
    }

    #[test]
    fn signed_envelope_binds_harness_cryptographically() {
        let now = 1_700_000_000;
        let install = InstallKey::generate();
        let session = SessionKey::generate_for_harness(
            &install,
            "claude-sess-1",
            None,
            Harness::Claude,
            now,
            300,
        );
        let env = session
            .sign_envelope("hrdr-sess-2", "main", DEFAULT_CONTENT_TYPE, "hi")
            .unwrap();
        let verified = verify_envelope(&env, now, Some(&install.public_key_bytes())).unwrap();
        assert_eq!(verified.harness, Harness::Claude);

        // Tampering envelope.harness alone fails with HarnessMismatch.
        let mut tampered_env = env.clone();
        tampered_env.harness = Harness::Hrdr;
        assert_eq!(
            verify_envelope(&tampered_env, now, None),
            Err(EnvelopeError::HarnessMismatch)
        );

        // Tampering both envelope.harness and session_cert.harness fails cert signature verification.
        let mut tampered_both = env.clone();
        tampered_both.harness = Harness::Codex;
        tampered_both.session_cert.harness = Harness::Codex;
        assert_eq!(
            verify_envelope(&tampered_both, now, None),
            Err(EnvelopeError::SessionCertInvalidSignature)
        );
    }

    #[test]
    fn signed_envelope_and_attachment_chunk_reject_tampered_manifest_chunk_and_sender() {
        use super::super::attachments::OutgoingAttachment;

        let now = 1_700_000_000;
        let install = InstallKey::generate();
        let other_install = InstallKey::generate();
        let session = SessionKey::generate(&install, "session-a", None, now, 300);
        let child = ChildKey::generate(&session, "task-9", now, 120);

        let att =
            OutgoingAttachment::from_bytes("image.png", "image/png", b"png-bytes-12345".to_vec())
                .unwrap();
        let env = session
            .sign_envelope_with_attachments(
                "reqatt1",
                "session-b",
                "main",
                DEFAULT_CONTENT_TYPE,
                "see attached",
                vec![att.manifest().clone()],
            )
            .unwrap();
        assert!(verify_envelope(&env, now + 1, Some(&install.public_key_bytes())).is_ok());

        // Tampered manifest sha256 fails signature verification.
        let mut tampered_sha = env.clone();
        tampered_sha.attachments[0].sha256 = "0".repeat(64);
        assert_eq!(
            verify_envelope(&tampered_sha, now + 1, None),
            Err(EnvelopeError::InvalidSignature)
        );

        // SignedAttachmentChunk verifies for both SessionKey and ChildKey.
        let chunk = session
            .sign_attachment_chunk(
                "reqatt1",
                &att.manifest().attachment_id,
                0,
                &att.chunks()[0],
            )
            .unwrap();
        let verified_main =
            verify_attachment_chunk(&chunk, now + 1, Some(&install.public_key_bytes())).unwrap();
        assert_eq!(verified_main.session_id, "session-a");
        assert_eq!(verified_main.agent, "main");

        let child_chunk = child
            .sign_attachment_chunk(
                "reqatt1",
                &att.manifest().attachment_id,
                0,
                &att.chunks()[0],
            )
            .unwrap();
        let verified_child =
            verify_attachment_chunk(&child_chunk, now + 1, Some(&install.public_key_bytes()))
                .unwrap();
        assert_eq!(verified_child.agent, "task-9");

        // Tampered chunk bytes fail signature verification.
        let mut tampered_bytes = chunk.clone();
        tampered_bytes.data_b64 = STANDARD.encode(b"evil-bytes");
        assert_eq!(
            verify_attachment_chunk(&tampered_bytes, now + 1, None),
            Err(EnvelopeError::InvalidSignature)
        );

        // Tampered chunk_index fails signature verification.
        let mut tampered_idx = chunk.clone();
        tampered_idx.chunk_index = 1;
        assert_eq!(
            verify_attachment_chunk(&tampered_idx, now + 1, None),
            Err(EnvelopeError::InvalidSignature)
        );

        // Mismatched pinned sender key fails verification.
        assert!(matches!(
            verify_attachment_chunk(&chunk, now + 1, Some(&other_install.public_key_bytes())),
            Err(EnvelopeError::PinnedKeyMismatch { .. })
        ));
    }
}
