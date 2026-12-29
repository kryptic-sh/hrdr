//! Which local sibling session owns each forwarded attachment transfer.

use std::collections::{
    HashMap,
    VecDeque,
};
use std::time::{
    Duration,
    Instant,
};

use ed25519_dalek::PUBLIC_KEY_LENGTH;
use hrdr_tools::local_ipc::SessionDescriptor;

use crate::messaging::attachments::{
    ATTACHMENT_TRANSFERS_CAPACITY,
    DEFAULT_ATTACHMENT_TRANSFER_TTL,
};

struct ForwardedTransferEntry {
    target: SessionDescriptor,
    recorded_at: Instant,
}

type ForwardedTransferKey = ([u8; PUBLIC_KEY_LENGTH], String);

/// Bounded TTL map remembering which local sibling session owns an in-flight
/// forwarded attachment transfer, keyed by `(sender_install_key, request_id)`
/// so one peer can never collide with or evict another peer's transfer.
pub(super) struct ForwardedTransferMap {
    capacity: usize,
    ttl: Duration,
    entries: HashMap<ForwardedTransferKey, ForwardedTransferEntry>,
    order: VecDeque<(ForwardedTransferKey, Instant)>,
}

impl Default for ForwardedTransferMap {
    fn default() -> Self {
        Self::new(
            ATTACHMENT_TRANSFERS_CAPACITY,
            DEFAULT_ATTACHMENT_TRANSFER_TTL,
        )
    }
}

impl ForwardedTransferMap {
    pub(super) fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            capacity,
            ttl,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn evict_expired(&mut self, now: Instant) {
        while let Some((key, recorded_at)) = self.order.front() {
            let stale = self
                .entries
                .get(key)
                .is_none_or(|entry| entry.recorded_at != *recorded_at);
            if stale {
                self.order.pop_front();
            } else if now.saturating_duration_since(*recorded_at) >= self.ttl {
                if let Some((key, _)) = self.order.pop_front() {
                    self.entries.remove(&key);
                }
            } else {
                break;
            }
        }
        if self.order.len() > self.capacity.saturating_mul(2) {
            self.order.retain(|(key, recorded_at)| {
                self.entries
                    .get(key)
                    .is_some_and(|entry| entry.recorded_at == *recorded_at)
            });
        }
    }

    pub(super) fn insert(
        &mut self,
        request_id: String,
        sender_install_key: [u8; PUBLIC_KEY_LENGTH],
        target: SessionDescriptor,
        now: Instant,
    ) {
        self.evict_expired(now);
        if self.capacity == 0 {
            return;
        }
        let key = (sender_install_key, request_id);
        if !self.entries.contains_key(&key) {
            while self.entries.len() >= self.capacity {
                let Some((oldest, oldest_ts)) = self.order.pop_front() else {
                    break;
                };
                if self
                    .entries
                    .get(&oldest)
                    .is_some_and(|entry| entry.recorded_at == oldest_ts)
                {
                    self.entries.remove(&oldest);
                }
            }
        }
        self.entries.insert(
            key.clone(),
            ForwardedTransferEntry {
                target,
                recorded_at: now,
            },
        );
        self.order.push_back((key, now));
    }

    pub(super) fn get(
        &mut self,
        request_id: &str,
        sender_install_key: &[u8; PUBLIC_KEY_LENGTH],
        now: Instant,
    ) -> Option<SessionDescriptor> {
        self.evict_expired(now);
        let key = (*sender_install_key, request_id.to_string());
        self.entries
            .get(&key)
            .filter(|entry| now.saturating_duration_since(entry.recorded_at) < self.ttl)
            .map(|entry| entry.target.clone())
    }

    pub(super) fn remove(
        &mut self,
        request_id: &str,
        sender_install_key: &[u8; PUBLIC_KEY_LENGTH],
    ) {
        let key = (*sender_install_key, request_id.to_string());
        self.entries.remove(&key);
    }
}
