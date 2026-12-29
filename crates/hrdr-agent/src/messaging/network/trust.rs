//! Pinned peers authorized for Noise IK connections.

use std::collections::HashMap;

use ed25519_dalek::PUBLIC_KEY_LENGTH;

use crate::messaging::identity::{
    InstallKey,
    NOISE_KEY_LENGTH,
};

/// A pinned peer authorized to connect over Noise IK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedPeer {
    /// Human-readable machine name for remote provenance, or `None` for loopback.
    pub machine: Option<String>,
    /// Pinned 32-byte Noise X25519 static public key.
    pub noise_public_key: [u8; NOISE_KEY_LENGTH],
    /// Pinned 32-byte Ed25519 install public key used to verify [`SignedEnvelope`]s.
    ///
    /// [`SignedEnvelope`]: crate::messaging::identity::SignedEnvelope
    pub install_public_key: [u8; PUBLIC_KEY_LENGTH],
}

/// Registry of pinned peers authorized for Noise IK connections, indexed by
/// their 32-byte Noise X25519 static public key.
#[derive(Debug, Clone, Default)]
pub struct PeerTrust {
    peers: HashMap<[u8; NOISE_KEY_LENGTH], TrustedPeer>,
}

impl PeerTrust {
    pub fn new() -> Self {
        Self::default()
    }

    /// Authorize a pinned peer.
    pub fn insert(&mut self, peer: TrustedPeer) {
        self.peers.insert(peer.noise_public_key, peer);
    }

    /// Authorize a peer directly from its [`InstallKey`] (deriving its Noise
    /// X25519 static public key automatically).
    pub fn insert_install_key(&mut self, install_key: &InstallKey, machine: Option<String>) {
        self.insert(TrustedPeer {
            machine,
            noise_public_key: install_key.noise_keypair().public,
            install_public_key: install_key.public_key_bytes(),
        });
    }

    /// Remove an authorized peer by its Noise static public key.
    pub fn remove(&mut self, noise_public_key: &[u8; NOISE_KEY_LENGTH]) -> Option<TrustedPeer> {
        self.peers.remove(noise_public_key)
    }

    /// Look up an authorized peer by its Noise static public key.
    pub fn get(&self, noise_public_key: &[u8; NOISE_KEY_LENGTH]) -> Option<&TrustedPeer> {
        self.peers.get(noise_public_key)
    }

    pub fn len(&self) -> usize {
        self.peers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }
}
