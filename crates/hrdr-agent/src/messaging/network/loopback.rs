//! Single-use, short-TTL tokens authenticating loopback TCP callers.

use std::collections::{
    HashMap,
    VecDeque,
};
use std::fmt;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{
    Duration,
    Instant,
};

use rand::RngExt as _;

/// Default lifetime of a single-use loopback OS-user authentication token.
pub const LOOPBACK_TOKEN_TTL: Duration = Duration::from_secs(10);

/// Maximum number of active loopback tokens retained by [`LoopbackTokenStore`].
pub const LOOPBACK_TOKEN_CAPACITY: usize = 256;

/// Single-use loopback authentication grant returned over `local_ipc`.
#[derive(Clone, PartialEq, Eq)]
pub struct LoopbackTokenGrant {
    pub port: u16,
    pub token: String,
}

impl fmt::Debug for LoopbackTokenGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print the secret loopback token in Debug output.
        f.debug_struct("LoopbackTokenGrant")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

struct LoopbackTokenEntry {
    listener_port: u16,
    client_ip: IpAddr,
    issued_at: Instant,
}

pub(super) struct TokenStoreInner {
    capacity: usize,
    ttl: Duration,
    tokens: HashMap<String, LoopbackTokenEntry>,
    pub(super) order: VecDeque<(String, Instant)>,
}

impl TokenStoreInner {
    fn evict_expired(&mut self, now: Instant) {
        while let Some((token, issued_at)) = self.order.front() {
            let stale = self
                .tokens
                .get(token)
                .is_none_or(|entry| entry.issued_at != *issued_at);
            if stale {
                self.order.pop_front();
            } else if now.saturating_duration_since(*issued_at) >= self.ttl {
                if let Some((token, _)) = self.order.pop_front() {
                    self.tokens.remove(&token);
                }
            } else {
                break;
            }
        }
        // Compact out-of-order consumed entries if the queue grows beyond 2x capacity.
        if self.order.len() > self.capacity.saturating_mul(2) {
            self.order.retain(|(token, issued_at)| {
                self.tokens
                    .get(token)
                    .is_some_and(|entry| entry.issued_at == *issued_at)
            });
        }
    }
}

/// Bounded, short-TTL store of single-use tokens binding a kernel-authenticated
/// `local_ipc` caller to a specific loopback `(listener_port, client_ip)`.
pub struct LoopbackTokenStore {
    pub(super) inner: Mutex<TokenStoreInner>,
}

impl Default for LoopbackTokenStore {
    fn default() -> Self {
        Self::new(LOOPBACK_TOKEN_CAPACITY, LOOPBACK_TOKEN_TTL)
    }
}

impl fmt::Debug for LoopbackTokenStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.inner.lock().unwrap();
        f.debug_struct("LoopbackTokenStore")
            .field("capacity", &inner.capacity)
            .field("ttl", &inner.ttl)
            .field("active_tokens", &inner.tokens.len())
            .finish_non_exhaustive()
    }
}

impl LoopbackTokenStore {
    /// Create a token store with explicit capacity and TTL bounds.
    pub fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(TokenStoreInner {
                capacity,
                ttl,
                tokens: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    /// Issue a fresh 256-bit random token bound to `(listener_port, client_ip)`.
    pub fn issue(&self, listener_port: u16, client_ip: IpAddr) -> String {
        self.issue_at(listener_port, client_ip, Instant::now())
    }

    /// Deterministic variant of [`Self::issue`] accepting an explicit timestamp.
    pub fn issue_at(&self, listener_port: u16, client_ip: IpAddr, now: Instant) -> String {
        let mut bytes = [0u8; 32];
        rand::rng().fill(&mut bytes);
        let mut token = String::with_capacity(64);
        for byte in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut token, "{byte:02x}");
        }

        let mut inner = self.inner.lock().unwrap();
        inner.evict_expired(now);
        if inner.capacity > 0 {
            while inner.tokens.len() >= inner.capacity {
                let Some((oldest, oldest_ts)) = inner.order.pop_front() else {
                    break;
                };
                if inner
                    .tokens
                    .get(&oldest)
                    .is_some_and(|entry| entry.issued_at == oldest_ts)
                {
                    inner.tokens.remove(&oldest);
                }
            }
            inner.tokens.insert(
                token.clone(),
                LoopbackTokenEntry {
                    listener_port,
                    client_ip,
                    issued_at: now,
                },
            );
            inner.order.push_back((token.clone(), now));
        }
        token
    }

    /// Verify and atomically consume `token` if it is unexpired and matches
    /// `(listener_port, client_ip)`. Returns `false` for missing, expired,
    /// replayed, or mismatched tokens.
    pub fn verify_and_consume(&self, token: &str, listener_port: u16, client_ip: IpAddr) -> bool {
        self.verify_and_consume_at(token, listener_port, client_ip, Instant::now())
    }

    /// Deterministic variant of [`Self::verify_and_consume`] accepting an explicit timestamp.
    pub fn verify_and_consume_at(
        &self,
        token: &str,
        listener_port: u16,
        client_ip: IpAddr,
        now: Instant,
    ) -> bool {
        let mut inner = self.inner.lock().unwrap();
        inner.evict_expired(now);
        let matches = inner.tokens.get(token).is_some_and(|entry| {
            entry.listener_port == listener_port
                && entry.client_ip == client_ip
                && now.saturating_duration_since(entry.issued_at) < inner.ttl
        });
        if matches {
            inner.tokens.remove(token);
            true
        } else {
            false
        }
    }

    /// Number of currently stored (not yet evicted) tokens.
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().tokens.len()
    }

    /// Whether the store currently holds no tokens.
    pub fn is_empty(&self) -> bool {
        self.inner.lock().unwrap().tokens.is_empty()
    }
}
