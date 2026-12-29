//! Peer configuration (`[[peers]]`), validation, and pairing trust store.
//!
//! `[[peers]]` in `config.toml` is the trust store for remote messaging:
//! - Paired peers carry both `public_key` (base64 32-byte Ed25519 install key)
//!   and `noise_public_key` (base64 32-byte X25519 Noise static key).
//! - Unpaired configured candidates omit both keys and can be probed for
//!   reachability, but never expose sessions or accept messages until paired.
//! - Fingerprints are always derived from `public_key` via
//!   [`fingerprint_from_bytes`] and are never persisted in `config.toml`.
//! - Pairing refuses a changed key by default and requires explicit
//!   `force_repair = true` to overwrite an existing paired peer's keys.

use std::collections::HashSet;
use std::fmt;
use std::net::{
    IpAddr,
    Ipv4Addr,
    SocketAddr,
};
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{
    PUBLIC_KEY_LENGTH,
    VerifyingKey,
};
use serde::{
    Deserialize,
    Serialize,
};

use super::identity::{
    InstallKey,
    NOISE_KEY_LENGTH,
    fingerprint_from_bytes,
};
use super::network::{
    RemotePeer,
    TrustedPeer,
};

/// Per-peer transport selector (`transport = "auto" | "local" | "tcp"`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerTransport {
    /// Choose local IPC for same-machine peers and TCP + Noise IK for remote peers.
    #[default]
    Auto,
    /// Force local IPC transport.
    Local,
    /// Force TCP + Noise IK transport.
    Tcp,
}

impl PeerTransport {
    /// Canonical lowercase config spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Local => "local",
            Self::Tcp => "tcp",
        }
    }
}

/// One remote peer entry from `[[peers]]` in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerConfig {
    /// Unique human-readable peer/machine name.
    pub name: String,
    /// IP address or hostname to connect to.
    pub host: String,
    /// Remote TCP listener port (must be > 0).
    pub port: u16,
    /// Base64-encoded 32-byte Ed25519 install public key.
    ///
    /// Fingerprints are always derived from this key via
    /// [`fingerprint_from_bytes`] and are never stored in `config.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
    /// Base64-encoded 32-byte X25519 Noise static public key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noise_public_key: Option<String>,
    /// Transport selection (`"auto"`, `"local"`, or `"tcp"`).
    #[serde(default)]
    pub transport: PeerTransport,
}

impl PeerConfig {
    /// Decode and validate the Ed25519 install public key, if present.
    pub fn decode_public_key(&self) -> Result<Option<[u8; PUBLIC_KEY_LENGTH]>, String> {
        match self.public_key.as_deref() {
            None => Ok(None),
            Some(raw) => decode_ed25519_public_key(raw).map(Some),
        }
    }

    /// Decode and validate the X25519 Noise static public key, if present.
    pub fn decode_noise_public_key(&self) -> Result<Option<[u8; NOISE_KEY_LENGTH]>, String> {
        match self.noise_public_key.as_deref() {
            None => Ok(None),
            Some(raw) => decode_noise_public_key(raw).map(Some),
        }
    }

    /// Derive the SHA-256 fingerprint (`sha256:<hex>`) from `public_key`.
    ///
    /// Returns `None` if `public_key` is absent or invalid.
    pub fn fingerprint(&self) -> Option<String> {
        self.decode_public_key()
            .ok()
            .flatten()
            .map(|bytes| fingerprint_from_bytes(&bytes))
    }

    /// Whether this peer carries both a valid Ed25519 `public_key` and a valid
    /// X25519 `noise_public_key`.
    pub fn is_paired(&self) -> bool {
        matches!(
            (self.decode_public_key(), self.decode_noise_public_key()),
            (Ok(Some(_)), Ok(Some(_)))
        )
    }

    /// Convert a paired peer entry into a [`TrustedPeer`] for [`super::PeerTrust`].
    ///
    /// Returns `None` for unpaired or invalid entries.
    pub fn to_trusted_peer(&self) -> Option<TrustedPeer> {
        let install_public_key = self.decode_public_key().ok()??;
        let noise_public_key = self.decode_noise_public_key().ok()??;
        Some(TrustedPeer {
            machine: Some(self.name.clone()),
            noise_public_key,
            install_public_key,
        })
    }

    /// Convert a paired peer entry with an IP literal (or `"localhost"`) host
    /// into a [`RemotePeer`] for [`super::NetworkTransport`].
    ///
    /// Returns `None` for unpaired entries, invalid keys/port, or hostnames
    /// that require asynchronous DNS resolution.
    pub fn to_remote_peer(&self) -> Option<RemotePeer> {
        if self.port == 0 {
            return None;
        }
        // Require both keys so an unpaired or half-configured peer never
        // produces a dialable RemotePeer.
        let _install_public_key = self.decode_public_key().ok()??;
        let noise_public_key = self.decode_noise_public_key().ok()??;
        let ip = parse_literal_host(&self.host)?;
        Some(RemotePeer {
            addr: SocketAddr::new(ip, self.port),
            noise_public_key,
            machine: Some(self.name.clone()),
        })
    }

    /// Convert a paired peer entry into a [`RemotePeer`] using an already
    /// resolved socket address.
    pub fn to_remote_peer_with_addr(&self, addr: SocketAddr) -> Option<RemotePeer> {
        if self.port == 0 {
            return None;
        }
        let _install_public_key = self.decode_public_key().ok()??;
        let noise_public_key = self.decode_noise_public_key().ok()??;
        Some(RemotePeer {
            addr,
            noise_public_key,
            machine: Some(self.name.clone()),
        })
    }

    /// Resolve a paired peer entry (IP literal, `"localhost"`, or DNS hostname)
    /// into a [`RemotePeer`] within `deadline`.
    pub async fn resolve_remote_peer(
        &self,
        deadline: std::time::Duration,
    ) -> std::io::Result<RemotePeer> {
        if self.port == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("peer {:?} has invalid port 0", self.name),
            ));
        }
        if !self.is_paired() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("peer {:?} is not paired", self.name),
            ));
        }
        if let Some(remote) = self.to_remote_peer() {
            return Ok(remote);
        }
        let addr = super::discovery::resolve_socket_addr(&self.host, self.port, deadline).await?;
        self.to_remote_peer_with_addr(addr).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("peer {:?} has invalid key configuration", self.name),
            )
        })
    }
}

fn parse_literal_host(host: &str) -> Option<IpAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some(ip);
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    None
}

/// Decode a standard base64-encoded 32-byte Ed25519 verifying key.
pub(crate) fn decode_ed25519_public_key(raw: &str) -> Result<[u8; PUBLIC_KEY_LENGTH], String> {
    let bytes = decode_key_bytes(raw, PUBLIC_KEY_LENGTH, "public_key")?;
    VerifyingKey::from_bytes(&bytes)
        .map_err(|err| format!("public_key is not a valid Ed25519 verifying key: {err}"))?;
    Ok(bytes)
}

/// Decode a standard base64-encoded 32-byte X25519 Noise static public key.
pub(crate) fn decode_noise_public_key(raw: &str) -> Result<[u8; NOISE_KEY_LENGTH], String> {
    decode_key_bytes(raw, NOISE_KEY_LENGTH, "noise_public_key")
}

fn decode_key_bytes<const N: usize>(
    raw: &str,
    expected_len: usize,
    field: &str,
) -> Result<[u8; N], String> {
    if raw.is_empty() || raw.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(format!("{field} must be non-empty standard base64"));
    }
    let decoded = STANDARD
        .decode(raw)
        .map_err(|err| format!("{field} is not valid base64: {err}"))?;
    decoded.try_into().map_err(|vec: Vec<u8>| {
        format!(
            "{field} must decode to {expected_len} bytes (got {})",
            vec.len()
        )
    })
}

pub(crate) fn is_valid_peer_name(name: &str) -> bool {
    !name.is_empty() && name.trim() == name && !name.chars().any(char::is_control)
}

pub(crate) fn is_valid_peer_host(host: &str) -> bool {
    !host.is_empty() && !host.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Validate a slice of `[[peers]]` entries, accumulating every problem found.
pub fn validate_peers(peers: &[PeerConfig]) -> Vec<String> {
    let mut errors = Vec::new();
    let mut seen_names = HashSet::new();

    for (idx, peer) in peers.iter().enumerate() {
        let label = if peer.name.is_empty() {
            format!("peers[{idx}]")
        } else {
            format!("peers[{idx}] ({:?})", peer.name)
        };

        if !is_valid_peer_name(&peer.name) {
            errors.push(format!(
                "{label}: name must be non-empty with no leading/trailing whitespace or control characters"
            ));
        } else if !seen_names.insert(peer.name.as_str()) {
            errors.push(format!(
                "{label}: duplicate peer name {:?}; peer names must be unique",
                peer.name
            ));
        }

        if !is_valid_peer_host(&peer.host) {
            errors.push(format!(
                "{label}: host {:?} must be non-empty with no whitespace or control characters",
                peer.host
            ));
        }

        if peer.port == 0 {
            errors.push(format!("{label}: port = 0 is invalid; must be 1..=65535"));
        }

        match (&peer.public_key, &peer.noise_public_key) {
            (None, None) => {}
            (Some(_), None) | (None, Some(_)) => {
                errors.push(format!(
                    "{label}: paired peers must set both `public_key` and `noise_public_key` \
                     (or omit both for an unpaired candidate)"
                ));
            }
            (Some(pk), Some(nk)) => {
                if let Err(err) = decode_ed25519_public_key(pk) {
                    errors.push(format!("{label}: {err}"));
                }
                if let Err(err) = decode_noise_public_key(nk) {
                    errors.push(format!("{label}: {err}"));
                }
            }
        }
    }

    errors
}

/// Candidate peer identity presented for explicit pairing into `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingCandidate {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub public_key: [u8; PUBLIC_KEY_LENGTH],
    pub noise_public_key: [u8; NOISE_KEY_LENGTH],
}

impl PairingCandidate {
    /// Construct a [`PairingCandidate`] directly from an [`InstallKey`].
    pub fn from_install_key(
        name: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        install_key: &InstallKey,
    ) -> Self {
        Self {
            name: name.into(),
            host: host.into(),
            port,
            public_key: install_key.public_key_bytes(),
            noise_public_key: install_key.noise_keypair().public,
        }
    }

    /// Deterministic SHA-256 fingerprint (`sha256:<hex>`) derived from `public_key`.
    pub fn fingerprint(&self) -> String {
        fingerprint_from_bytes(&self.public_key)
    }

    /// Standard base64 encoding of `public_key`.
    pub fn public_key_b64(&self) -> String {
        STANDARD.encode(self.public_key)
    }

    /// Standard base64 encoding of `noise_public_key`.
    pub fn noise_public_key_b64(&self) -> String {
        STANDARD.encode(self.noise_public_key)
    }

    fn validate(&self) -> Result<(), PairingError> {
        if !is_valid_peer_name(&self.name) {
            return Err(PairingError::InvalidCandidate(
                "peer name must be non-empty with no leading/trailing whitespace or control characters"
                    .to_string(),
            ));
        }
        if !is_valid_peer_host(&self.host) {
            return Err(PairingError::InvalidCandidate(format!(
                "peer host {:?} must be non-empty with no whitespace or control characters",
                self.host
            )));
        }
        if self.port == 0 {
            return Err(PairingError::InvalidCandidate(
                "peer port must be greater than 0".to_string(),
            ));
        }
        VerifyingKey::from_bytes(&self.public_key).map_err(|err| {
            PairingError::InvalidCandidate(format!(
                "peer public_key is not a valid Ed25519 verifying key: {err}"
            ))
        })?;
        Ok(())
    }
}

/// Outcome of a successful [`pair_peer_in_config`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingOutcome {
    /// Added a new paired `[[peers]]` entry (or paired an existing unpaired candidate).
    Paired {
        peer_name: String,
        fingerprint: String,
    },
    /// Peer was already paired with the same keys; address metadata was updated if needed.
    AlreadyPaired {
        peer_name: String,
        fingerprint: String,
    },
    /// Existing paired peer had its keys replaced via explicit `force_repair`.
    Repaired {
        peer_name: String,
        old_fingerprint: String,
        new_fingerprint: String,
    },
}

/// Error returned by [`pair_peer_in_config`].
#[derive(Debug)]
pub enum PairingError {
    /// Existing paired peer has a different key and `force_repair` was `false`.
    FingerprintChanged {
        peer_name: String,
        old_fingerprint: String,
        new_fingerprint: String,
    },
    /// Candidate or existing `[[peers]]` table is invalid.
    InvalidCandidate(String),
    /// Reading, parsing, or atomically writing `config.toml` failed.
    ConfigIo(anyhow::Error),
}

impl fmt::Display for PairingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FingerprintChanged {
                peer_name,
                old_fingerprint,
                new_fingerprint,
            } => write!(
                f,
                "peer {peer_name:?} fingerprint changed (old: {old_fingerprint}, new: {new_fingerprint}); \
                 refusing to overwrite without explicit re-pair"
            ),
            Self::InvalidCandidate(msg) => write!(f, "invalid pairing candidate: {msg}"),
            Self::ConfigIo(err) => write!(f, "updating config.toml: {err}"),
        }
    }
}

impl std::error::Error for PairingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ConfigIo(err) => Some(err.as_ref()),
            _ => None,
        }
    }
}

/// Pair (or explicitly re-pair) `candidate` into `[[peers]]` in `config_path`.
///
/// Preserves existing comments and unrelated keys via `toml_edit`, writes
/// atomically with `0600` permissions on Unix, and never writes a `fingerprint`
/// field into `config.toml`.
///
/// If an existing paired entry matches `candidate.name` or `(candidate.host,
/// candidate.port)` with a different `public_key` or `noise_public_key`:
/// - When `force_repair == false`, returns [`PairingError::FingerprintChanged`]
///   without modifying `config_path`.
/// - When `force_repair == true`, updates the entry's keys and address and
///   returns [`PairingOutcome::Repaired`].
pub fn pair_peer_in_config(
    config_path: &Path,
    candidate: &PairingCandidate,
    force_repair: bool,
) -> Result<PairingOutcome, PairingError> {
    candidate.validate()?;

    let mut doc =
        crate::config::read_config_doc(config_path, true).map_err(PairingError::ConfigIo)?;

    let new_pk_b64 = candidate.public_key_b64();
    let new_nk_b64 = candidate.noise_public_key_b64();
    let new_fingerprint = candidate.fingerprint();

    // Ensure `doc["peers"]` is an array of tables (or absent).
    let has_peers = doc.contains_key("peers");
    if has_peers && !doc["peers"].is_array_of_tables() {
        return Err(PairingError::InvalidCandidate(
            "`peers` in config.toml must be an array of tables (`[[peers]]`)".to_string(),
        ));
    }

    let mut matched_index: Option<usize> = None;
    if let Some(peers_aot) = doc.get("peers").and_then(|item| item.as_array_of_tables()) {
        // Prefer an exact name match first, then fall back to matching `(host, port)`.
        for (idx, table) in peers_aot.iter().enumerate() {
            if table.get("name").and_then(|v| v.as_str()) == Some(candidate.name.as_str()) {
                matched_index = Some(idx);
                break;
            }
        }
        if matched_index.is_none() {
            for (idx, table) in peers_aot.iter().enumerate() {
                let same_host =
                    table.get("host").and_then(|v| v.as_str()) == Some(candidate.host.as_str());
                let same_port = table.get("port").and_then(|v| v.as_integer())
                    == Some(i64::from(candidate.port));
                if same_host && same_port {
                    matched_index = Some(idx);
                    break;
                }
            }
        }
    }

    let outcome = if let Some(idx) = matched_index {
        let peers_aot = doc["peers"]
            .as_array_of_tables_mut()
            .expect("verified array of tables above");
        let table = peers_aot.get_mut(idx).expect("matched index is in bounds");

        let existing_name = table
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(&candidate.name)
            .to_string();
        let existing_pk = table
            .get("public_key")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let existing_nk = table
            .get("noise_public_key")
            .and_then(|v| v.as_str())
            .map(str::to_owned);

        let was_paired = existing_pk.is_some() || existing_nk.is_some();
        if was_paired {
            let same_keys = existing_pk.as_deref() == Some(new_pk_b64.as_str())
                && existing_nk.as_deref() == Some(new_nk_b64.as_str());
            if same_keys {
                table["host"] = toml_edit::value(candidate.host.as_str());
                table["port"] = toml_edit::value(i64::from(candidate.port));
                table.remove("fingerprint");
                PairingOutcome::AlreadyPaired {
                    peer_name: existing_name,
                    fingerprint: new_fingerprint,
                }
            } else {
                let old_fingerprint = match existing_pk.as_deref() {
                    Some(raw) => match decode_ed25519_public_key(raw) {
                        Ok(bytes) => fingerprint_from_bytes(&bytes),
                        Err(_) => format!("invalid:{raw}"),
                    },
                    None => "missing".to_string(),
                };
                if !force_repair {
                    return Err(PairingError::FingerprintChanged {
                        peer_name: existing_name,
                        old_fingerprint,
                        new_fingerprint,
                    });
                }
                table["host"] = toml_edit::value(candidate.host.as_str());
                table["port"] = toml_edit::value(i64::from(candidate.port));
                table["public_key"] = toml_edit::value(new_pk_b64.as_str());
                table["noise_public_key"] = toml_edit::value(new_nk_b64.as_str());
                table.remove("fingerprint");
                PairingOutcome::Repaired {
                    peer_name: existing_name,
                    old_fingerprint,
                    new_fingerprint,
                }
            }
        } else {
            // Existing unpaired candidate — fill in its verified keys.
            table["host"] = toml_edit::value(candidate.host.as_str());
            table["port"] = toml_edit::value(i64::from(candidate.port));
            table["public_key"] = toml_edit::value(new_pk_b64.as_str());
            table["noise_public_key"] = toml_edit::value(new_nk_b64.as_str());
            table.remove("fingerprint");
            PairingOutcome::Paired {
                peer_name: existing_name,
                fingerprint: new_fingerprint,
            }
        }
    } else {
        let mut table = toml_edit::Table::new();
        table["name"] = toml_edit::value(candidate.name.as_str());
        table["host"] = toml_edit::value(candidate.host.as_str());
        table["port"] = toml_edit::value(i64::from(candidate.port));
        table["public_key"] = toml_edit::value(new_pk_b64.as_str());
        table["noise_public_key"] = toml_edit::value(new_nk_b64.as_str());

        if !has_peers {
            let mut aot = toml_edit::ArrayOfTables::new();
            aot.push(table);
            doc["peers"] = toml_edit::Item::ArrayOfTables(aot);
        } else {
            doc["peers"]
                .as_array_of_tables_mut()
                .expect("verified array of tables above")
                .push(table);
        }

        PairingOutcome::Paired {
            peer_name: candidate.name.clone(),
            fingerprint: new_fingerprint,
        }
    };

    crate::config::write_config_doc(config_path, &doc, true).map_err(PairingError::ConfigIo)?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FileConfig;

    fn temp_config_path() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        (dir, path)
    }

    #[test]
    fn peers_config_defaults_to_empty_and_parses_paired_and_unpaired_entries() {
        let empty: FileConfig = toml::from_str("").unwrap();
        assert!(empty.peers.is_empty());
        assert!(empty.validate(true).is_empty());

        let key = InstallKey::generate();
        let pk_b64 = key.public_key_b64();
        let nk_b64 = key.noise_keypair().public_key_b64();
        let toml_text = format!(
            r#"
[[peers]]
name = "box2"
host = "100.64.0.2"
port = 45845
public_key = "{pk_b64}"
noise_public_key = "{nk_b64}"
transport = "tcp"

[[peers]]
name = "candidate-lan"
host = "192.168.1.40"
port = 45845
"#
        );
        let fc: FileConfig = toml::from_str(&toml_text).unwrap();
        assert!(fc.validate(true).is_empty(), "{:?}", fc.validate(true));
        assert_eq!(fc.peers.len(), 2);

        let paired = &fc.peers[0];
        assert!(paired.is_paired());
        assert_eq!(paired.transport, PeerTransport::Tcp);
        assert_eq!(paired.fingerprint(), Some(key.fingerprint()));
        let trusted = paired.to_trusted_peer().expect("paired trusted peer");
        assert_eq!(trusted.machine.as_deref(), Some("box2"));
        assert_eq!(trusted.install_public_key, key.public_key_bytes());
        assert_eq!(trusted.noise_public_key, key.noise_keypair().public);
        let remote = paired.to_remote_peer().expect("paired remote peer");
        assert_eq!(remote.addr, "100.64.0.2:45845".parse().unwrap());
        assert_eq!(remote.noise_public_key, key.noise_keypair().public);

        let unpaired = &fc.peers[1];
        assert!(!unpaired.is_paired());
        assert_eq!(unpaired.transport, PeerTransport::Auto);
        assert_eq!(unpaired.fingerprint(), None);
        assert!(unpaired.to_trusted_peer().is_none());
        assert!(unpaired.to_remote_peer().is_none());
    }

    #[test]
    fn peers_validation_rejects_empty_duplicate_names_bad_host_port_and_malformed_keys() {
        let key = InstallKey::generate();
        let pk_b64 = key.public_key_b64();
        let nk_b64 = key.noise_keypair().public_key_b64();

        let cases = [
            // Empty name
            PeerConfig {
                name: String::new(),
                host: "127.0.0.1".into(),
                port: 9000,
                public_key: None,
                noise_public_key: None,
                transport: PeerTransport::Auto,
            },
            // Host with whitespace
            PeerConfig {
                name: "bad-host".into(),
                host: "127.0.0.1 extra".into(),
                port: 9000,
                public_key: None,
                noise_public_key: None,
                transport: PeerTransport::Auto,
            },
            // Port zero
            PeerConfig {
                name: "bad-port".into(),
                host: "127.0.0.1".into(),
                port: 0,
                public_key: None,
                noise_public_key: None,
                transport: PeerTransport::Auto,
            },
            // Half-paired (only public_key)
            PeerConfig {
                name: "half-paired".into(),
                host: "127.0.0.1".into(),
                port: 9000,
                public_key: Some(pk_b64.clone()),
                noise_public_key: None,
                transport: PeerTransport::Auto,
            },
            // Invalid base64
            PeerConfig {
                name: "bad-b64".into(),
                host: "127.0.0.1".into(),
                port: 9000,
                public_key: Some("not!valid!base64".into()),
                noise_public_key: Some(nk_b64.clone()),
                transport: PeerTransport::Auto,
            },
            // Wrong key length
            PeerConfig {
                name: "short-key".into(),
                host: "127.0.0.1".into(),
                port: 9000,
                public_key: Some(pk_b64.clone()),
                noise_public_key: Some(STANDARD.encode([1u8; 16])),
                transport: PeerTransport::Auto,
            },
        ];

        for case in cases {
            let errs = validate_peers(std::slice::from_ref(&case));
            assert!(
                !errs.is_empty(),
                "expected validation error for peer {:?}",
                case.name
            );
        }

        // Duplicate name
        let dup = vec![
            PeerConfig {
                name: "same".into(),
                host: "127.0.0.1".into(),
                port: 9001,
                public_key: None,
                noise_public_key: None,
                transport: PeerTransport::Auto,
            },
            PeerConfig {
                name: "same".into(),
                host: "127.0.0.1".into(),
                port: 9002,
                public_key: None,
                noise_public_key: None,
                transport: PeerTransport::Auto,
            },
        ];
        let dup_errs = validate_peers(&dup);
        assert!(
            dup_errs.iter().any(|e| e.contains("duplicate peer name")),
            "{dup_errs:?}"
        );
    }

    #[test]
    fn pairing_derives_fingerprint_and_never_writes_fingerprint_to_config_toml() {
        let (_dir, path) = temp_config_path();
        std::fs::write(&path, "# user comment\nmemory = true\n").unwrap();

        let key = InstallKey::generate();
        let candidate = PairingCandidate::from_install_key("box2", "10.0.0.2", 45845, &key);
        let outcome = pair_peer_in_config(&path, &candidate, false).unwrap();
        assert_eq!(
            outcome,
            PairingOutcome::Paired {
                peer_name: "box2".into(),
                fingerprint: key.fingerprint(),
            }
        );

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("# user comment"), "{raw}");
        assert!(raw.contains("memory = true"), "{raw}");
        assert!(
            !raw.contains("fingerprint"),
            "must not persist fingerprint:\n{raw}"
        );

        let fc: FileConfig = toml::from_str(&raw).unwrap();
        assert!(fc.validate(true).is_empty());
        assert_eq!(fc.peers.len(), 1);
        assert_eq!(fc.peers[0].fingerprint(), Some(key.fingerprint()));
    }

    #[test]
    fn pairing_refuses_changed_fingerprint_until_explicit_force_repair() {
        let (_dir, path) = temp_config_path();
        std::fs::write(&path, "# keep this comment\nsession_messaging = true\n").unwrap();

        let key_old = InstallKey::generate();
        let key_new = InstallKey::generate();
        let cand_old =
            PairingCandidate::from_install_key("workstation", "10.0.0.5", 45845, &key_old);
        let cand_new =
            PairingCandidate::from_install_key("workstation", "10.0.0.6", 45846, &key_new);

        pair_peer_in_config(&path, &cand_old, false).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        // Refused without force_repair, exposing both old and new fingerprints.
        let err = pair_peer_in_config(&path, &cand_new, false).unwrap_err();
        match err {
            PairingError::FingerprintChanged {
                peer_name,
                old_fingerprint,
                new_fingerprint,
            } => {
                assert_eq!(peer_name, "workstation");
                assert_eq!(old_fingerprint, key_old.fingerprint());
                assert_eq!(new_fingerprint, key_new.fingerprint());
            }
            other => panic!("expected FingerprintChanged, got {other:?}"),
        }
        // File must be untouched after refusal.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

        // Explicit force_repair succeeds and preserves comments & unrelated keys.
        let outcome = pair_peer_in_config(&path, &cand_new, true).unwrap();
        assert_eq!(
            outcome,
            PairingOutcome::Repaired {
                peer_name: "workstation".into(),
                old_fingerprint: key_old.fingerprint(),
                new_fingerprint: key_new.fingerprint(),
            }
        );

        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("# keep this comment"), "{after}");
        assert!(after.contains("session_messaging = true"), "{after}");
        assert!(!after.contains("fingerprint"), "{after}");

        let fc: FileConfig = toml::from_str(&after).unwrap();
        assert!(fc.validate(true).is_empty());
        assert_eq!(fc.peers.len(), 1);
        assert_eq!(fc.peers[0].host, "10.0.0.6");
        assert_eq!(fc.peers[0].port, 45846);
        assert_eq!(fc.peers[0].fingerprint(), Some(key_new.fingerprint()));
    }

    #[test]
    fn pairing_refuses_host_port_collision_with_different_name_and_keeps_existing_name_on_repair() {
        let (_dir, path) = temp_config_path();
        let key_old = InstallKey::generate();
        let key_new = InstallKey::generate();

        let original =
            PairingCandidate::from_install_key("alpha-box", "10.0.0.10", 45845, &key_old);
        pair_peer_in_config(&path, &original, false).unwrap();

        let colliding =
            PairingCandidate::from_install_key("renamed-box", "10.0.0.10", 45845, &key_new);
        let err = pair_peer_in_config(&path, &colliding, false).unwrap_err();
        match err {
            PairingError::FingerprintChanged {
                peer_name,
                old_fingerprint,
                new_fingerprint,
            } => {
                assert_eq!(peer_name, "alpha-box");
                assert_eq!(old_fingerprint, key_old.fingerprint());
                assert_eq!(new_fingerprint, key_new.fingerprint());
            }
            other => panic!("expected FingerprintChanged, got {other:?}"),
        }

        let outcome = pair_peer_in_config(&path, &colliding, true).unwrap();
        assert_eq!(
            outcome,
            PairingOutcome::Repaired {
                peer_name: "alpha-box".into(),
                old_fingerprint: key_old.fingerprint(),
                new_fingerprint: key_new.fingerprint(),
            }
        );

        let raw = std::fs::read_to_string(&path).unwrap();
        let fc: FileConfig = toml::from_str(&raw).unwrap();
        assert!(fc.validate(true).is_empty());
        assert_eq!(fc.peers.len(), 1);
        assert_eq!(fc.peers[0].name, "alpha-box");
        assert_eq!(fc.peers[0].fingerprint(), Some(key_new.fingerprint()));
    }

    #[test]
    fn pairing_refuses_changed_noise_key_even_when_public_key_matches_until_force_repair() {
        let (_dir, path) = temp_config_path();
        let key = InstallKey::generate();
        let other_noise = InstallKey::generate().noise_keypair().public;

        let original = PairingCandidate::from_install_key("noise-box", "10.0.0.20", 45845, &key);
        pair_peer_in_config(&path, &original, false).unwrap();

        let mutated_noise = PairingCandidate {
            name: "noise-box".into(),
            host: "10.0.0.20".into(),
            port: 45845,
            public_key: key.public_key_bytes(),
            noise_public_key: other_noise,
        };
        let err = pair_peer_in_config(&path, &mutated_noise, false).unwrap_err();
        assert!(
            matches!(
                err,
                PairingError::FingerprintChanged {
                    ref peer_name,
                    ..
                } if peer_name == "noise-box"
            ),
            "expected FingerprintChanged, got {err:?}"
        );

        let outcome = pair_peer_in_config(&path, &mutated_noise, true).unwrap();
        assert_eq!(
            outcome,
            PairingOutcome::Repaired {
                peer_name: "noise-box".into(),
                old_fingerprint: key.fingerprint(),
                new_fingerprint: key.fingerprint(),
            }
        );

        let raw = std::fs::read_to_string(&path).unwrap();
        let fc: FileConfig = toml::from_str(&raw).unwrap();
        assert!(fc.validate(true).is_empty());
        assert_eq!(fc.peers.len(), 1);
        assert_eq!(
            fc.peers[0].decode_noise_public_key().unwrap(),
            Some(other_noise)
        );
    }

    #[test]
    fn pairing_promotes_unpaired_candidate_and_is_idempotent_with_identical_keys() {
        let (_dir, path) = temp_config_path();
        std::fs::write(
            &path,
            r#"[[peers]]
name = "lan-candidate"
host = "192.168.1.50"
port = 45845
"#,
        )
        .unwrap();

        let key = InstallKey::generate();
        let candidate =
            PairingCandidate::from_install_key("lan-candidate", "192.168.1.50", 45845, &key);
        let first = pair_peer_in_config(&path, &candidate, false).unwrap();
        assert_eq!(
            first,
            PairingOutcome::Paired {
                peer_name: "lan-candidate".into(),
                fingerprint: key.fingerprint(),
            }
        );

        // Re-pairing with identical keys (even with an updated port) returns AlreadyPaired.
        let same_keys_new_port =
            PairingCandidate::from_install_key("lan-candidate", "192.168.1.51", 45846, &key);
        let second = pair_peer_in_config(&path, &same_keys_new_port, false).unwrap();
        assert_eq!(
            second,
            PairingOutcome::AlreadyPaired {
                peer_name: "lan-candidate".into(),
                fingerprint: key.fingerprint(),
            }
        );

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("fingerprint"), "{raw}");
        let fc: FileConfig = toml::from_str(&raw).unwrap();
        assert!(fc.validate(true).is_empty());
        assert_eq!(fc.peers.len(), 1);
        assert!(fc.peers[0].is_paired());
        assert_eq!(fc.peers[0].host, "192.168.1.51");
        assert_eq!(fc.peers[0].port, 45846);
    }
}
