//! One admission gate per provider, shared by every request in this process.
//!
//! A burst of parallel agents used to send every request straight at the
//! provider and let each request retry a 429 on its own ([`RetryBudget`] is
//! per request), so agents that spawned together each discovered the same rate
//! limit and re-collided on the retry. This module is the single seam every
//! model request passes through — the main agent, its sub-agents, compaction
//! and the hub clients — owned here so its state is shared rather than copied
//! per request.
//!
//! **Per provider, never one global limit.** State and policy are keyed by
//! [`ProviderKey`] (provider name, endpoint, key fingerprint). Only some
//! providers rate-limit at all: a local llama.cpp / infr endpoint, Ollama or a
//! self-hosted gateway has no limit and must not be throttled, so a key whose
//! policy is unlimited and whose responses carry no rate-limit headers never
//! waits. A hosted provider gets a concurrency cap by default
//! ([`DEFAULT_MAX_CONCURRENT_REQUESTS`]) and can be given a spacing or
//! requests-per-minute ceiling too ([`GatePolicy`]).
//!
//! What a gate enforces, all shared by the provider's requests:
//!
//! - a **concurrency cap** — at most `max_concurrent_requests` requests in
//!   flight at once;
//! - **proactive pacing** from the provider's own rate-limit headers
//!   (`x-ratelimit-remaining-requests` / `-tokens` and their reset headers,
//!   Anthropic's `anthropic-ratelimit-*` equivalents): an exhausted requests
//!   or tokens window blocks until its reset, and a partly spent **requests**
//!   window spaces the requests left over the time it has, so the burst queues
//!   instead of collecting 429s;
//! - a **shared cool-down**: when any request gets a 429, the gate records
//!   "blocked until T" and every other request to that provider waits on it
//!   instead of each failing on its own. Waiters released together are spread
//!   by a small jitter so they do not retry in the same instant;
//! - a **spawn stagger** ([`ProviderGate::spawn_stagger`]): several sub-agents
//!   spawned in one tick take rising stagger slots so their first requests are
//!   not simultaneous — and a provider with no limit returns zero.
//!
//! Timing uses [`tokio::time::Instant`], so a test can drive the real gate
//! under a paused clock (`tokio::time::pause`).
//!
//! [`RetryBudget`]: crate::RetryBudget

use std::collections::HashMap;
use std::sync::{
    Arc,
    LazyLock,
    Mutex,
    MutexGuard,
};
use std::time::Duration;

use reqwest::header::HeaderMap;
use tokio::sync::Notify;
use tokio::time::{
    Instant,
    sleep_until,
};

/// How long a 429 blocks its provider when the response named no `Retry-After`.
pub const DEFAULT_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(5);

/// Default concurrency cap for a hosted provider whose provider table names
/// none. A local provider gets no default cap.
pub const DEFAULT_MAX_CONCURRENT_REQUESTS: usize = 8;

/// Spacing between two requests of a fan-out's rising stagger slots.
const SPAWN_STAGGER_STEP: Duration = Duration::from_millis(500);

/// The last stagger slot's multiple: four slots of [`SPAWN_STAGGER_STEP`] cap
/// the stagger at about two seconds.
const SPAWN_STAGGER_MAX_SLOT: u32 = 4;

/// How long after the last spawn the stagger sequence starts over, so a spawn
/// much later is not delayed for a batch that is long gone.
const SPAWN_STAGGER_RESET: Duration = Duration::from_secs(3);

/// Most jitter added to a stagger slot.
const SPAWN_STAGGER_JITTER_MAX_MS: u64 = 100;

/// Window over which waiters released from a cool-down are spread.
const RELEASE_SPREAD: Duration = Duration::from_millis(400);

/// Number of release-jitter slots inside [`RELEASE_SPREAD`].
const RELEASE_SLOTS: u64 = 8;

/// Ceiling on any wait or spacing derived from a provider's rate-limit
/// **headers**: the same ceiling [`crate::MAX_BACKOFF`] puts on a
/// server-requested `Retry-After`, so a reset header far in the future (a date
/// years off, or a provider that lies) can delay a request by at most that
/// long, never wedge the provider for the process lifetime.
pub const HEADER_MAX_WAIT: Duration = crate::MAX_BACKOFF;

/// The identity a gate is keyed by: the provider's name, its endpoint, and a
/// digest of the credential it is called with.
///
/// All three matter. Two providers at different endpoints are two limits; two
/// accounts (keys) at one endpoint are two limits as well, and a key's digest
/// rather than its text is stored so no credential sits in a map key.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ProviderKey {
    provider: String,
    endpoint: String,
    key_fingerprint: String,
}

/// Redacted: the credential's digest is a fingerprint of a secret, so it never
/// appears in a log line or a panic message — only whether a key is present.
impl std::fmt::Debug for ProviderKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let key = if self.key_fingerprint.is_empty() {
            "none"
        } else {
            "redacted"
        };
        f.debug_struct("ProviderKey")
            .field("provider", &self.provider)
            .field("endpoint", &self.endpoint)
            .field("key", &key)
            .finish()
    }
}

impl ProviderKey {
    /// The gate key for `provider` at `endpoint`, authenticated with `api_key`
    /// (whose digest is kept, never the key itself).
    pub fn new(provider: &str, endpoint: &str, api_key: Option<&str>) -> Self {
        Self {
            provider: provider.to_string(),
            endpoint: endpoint.trim_end_matches('/').to_string(),
            key_fingerprint: api_key
                .filter(|key| !key.is_empty())
                .map(|key| crate::media::sha256_hex(key.as_bytes()))
                .unwrap_or_default(),
        }
    }
}

/// The admission policy of one provider: a concurrency cap, a minimum spacing
/// between request starts, and a requests-per-minute ceiling, any of which may
/// be off. All off is [`GatePolicy::UNLIMITED`] — the local provider that must
/// never be throttled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GatePolicy {
    /// Most requests to this provider in flight at once. `None` (or `0`) is no
    /// cap.
    pub max_concurrent_requests: Option<usize>,
    /// Minimum gap between two request starts. `None` (or zero) is no minimum.
    pub min_request_interval: Option<Duration>,
    /// Requests-per-minute ceiling. `None` (or `0`) is no ceiling.
    pub requests_per_minute: Option<u32>,
}

impl GatePolicy {
    /// No limit at all: what a provider that rate-limits nothing gets.
    pub const UNLIMITED: Self = Self {
        max_concurrent_requests: None,
        min_request_interval: None,
        requests_per_minute: None,
    };

    /// Whether this policy puts no limit on the provider. A zero cap, zero
    /// requests-per-minute or a zero minimum interval is no limit, not one that
    /// admits nothing. A provider that has reported rate-limit headers is still
    /// paced by them (see [`ProviderGate::has_limit`]).
    pub fn is_unlimited(&self) -> bool {
        self.max_concurrent_requests.is_none_or(|cap| cap == 0)
            && self
                .min_request_interval
                .is_none_or(|interval| interval.is_zero())
            && self.requests_per_minute.is_none_or(|rpm| rpm == 0)
    }

    /// The gap between two admitted requests the policy asks for: the larger
    /// of the explicit spacing and the one a requests-per-minute ceiling
    /// implies.
    fn spacing(&self) -> Option<Duration> {
        let from_rpm = self
            .requests_per_minute
            .filter(|&rpm| rpm > 0)
            .map(|rpm| Duration::from_secs_f64(60.0 / f64::from(rpm)));
        let explicit = self
            .min_request_interval
            .filter(|interval| !interval.is_zero());
        match (explicit, from_rpm) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }
}

/// The shared admission state of one provider. Every request to that provider
/// — whichever agent it belongs to — takes its turn through its [`ProviderGate`].
#[derive(Debug)]
pub struct ProviderGate {
    state: Mutex<GateState>,
    /// Wakes every waiter: a slot freed, a cool-down recorded or a policy set
    /// can change what each of them is waiting for, and only they can tell
    /// which.
    notify: Notify,
}

#[derive(Debug)]
struct GateState {
    policy: GatePolicy,
    /// Requests admitted and not yet released.
    in_flight: usize,
    /// Instant no request may start before: a 429 cool-down or a window the
    /// provider reported exhausted.
    blocked_until: Option<Instant>,
    /// When the last request was admitted. Spacing is measured from here, so
    /// a window that resets (or a cool-down that invalidates one) shrinks the
    /// wait to the policy's spacing or none at all on its own — there is no
    /// separate reservation that can outlive what asked for it.
    last_start: Option<Instant>,
    /// Window-reset instant the header-derived spacing runs until.
    pacing_reset_at: Option<Instant>,
    /// Gap between request starts derived from the provider's remaining/reset
    /// headers while that window lasts.
    header_spacing: Option<Duration>,
    /// Whether a response has ever carried a rate-limit header.
    headers_seen: bool,
    /// Sequence for the release-jitter slots.
    release_seq: u64,
    /// Next spawn-stagger slot and when the last spawn took one.
    spawn_seq: u32,
    last_spawn: Option<Instant>,
}

impl GateState {
    /// Block the gate until `until`, keeping a later block already recorded.
    /// Returns whether the block moved (so only then must waiters be woken).
    fn block_until(&mut self, until: Instant) -> bool {
        match self.blocked_until {
            Some(held) if held >= until => false,
            _ => {
                self.blocked_until = Some(until);
                // The provider just said the window is blown: any pacing
                // derived from an earlier remaining figure is stale, and the
                // explicit block now governs the wait.
                self.header_spacing = None;
                self.pacing_reset_at = None;
                true
            }
        }
    }

    /// Drop what has expired as of `now`: a cool-down that has run out (so a
    /// provider that was blocked is not treated as limited for the rest of the
    /// process), and a header-derived pacing window that has reset.
    fn expire(&mut self, now: Instant) {
        if self.blocked_until.is_some_and(|until| until <= now) {
            self.blocked_until = None;
        }
        if self.pacing_reset_at.is_some_and(|reset| reset <= now) {
            self.header_spacing = None;
            self.pacing_reset_at = None;
        }
    }

    /// The spacing between request starts currently in force: the policy's,
    /// or the header-derived one while its window lasts, whichever is longer.
    fn effective_spacing(&mut self, now: Instant) -> Option<Duration> {
        self.expire(now);
        match (self.policy.spacing(), self.header_spacing) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    /// The earliest instant the spacing currently in force lets the next
    /// request start, or `None` when nothing is spaced.
    fn spaced_until(&mut self, now: Instant) -> Option<Instant> {
        let spacing = self.effective_spacing(now)?;
        let last = self.last_start?;
        Some(last + spacing).filter(|at| *at > now)
    }
}

impl ProviderGate {
    /// A fresh gate with `policy` and no recorded provider state.
    pub fn new(policy: GatePolicy) -> Self {
        Self {
            state: Mutex::new(GateState {
                policy,
                in_flight: 0,
                blocked_until: None,
                last_start: None,
                pacing_reset_at: None,
                header_spacing: None,
                headers_seen: false,
                release_seq: 0,
                spawn_seq: 0,
                last_spawn: None,
            }),
            notify: Notify::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The policy currently in force.
    pub fn policy(&self) -> GatePolicy {
        self.lock().policy
    }

    /// Replace the policy. Safe to call on a live gate — requests already
    /// admitted finish, and waiters are re-checked against the new limits.
    pub fn set_policy(&self, policy: GatePolicy) {
        let changed = {
            let mut state = self.lock();
            let changed = state.policy != policy;
            state.policy = policy;
            changed
        };
        if changed {
            self.notify.notify_waiters();
        }
    }

    /// Whether this provider has any kind of limit — a policy limit or
    /// rate-limit headers it has reported. `false` is the local service that
    /// must not be throttled or staggered.
    pub fn has_limit(&self) -> bool {
        let mut state = self.lock();
        state.expire(Instant::now());
        !state.policy.is_unlimited() || state.headers_seen || state.blocked_until.is_some()
    }

    /// Wait for a turn and take it. The returned guard releases the in-flight
    /// slot when it drops, so a cancelled or failed request can never leak one.
    ///
    /// The wait covers, in order: a shared cool-down (or a window the provider
    /// reported exhausted), the spacing from the previous admission, and the
    /// concurrency cap. When a cool-down ends, the waiter is delayed by its own
    /// release-jitter slot so the whole queue does not retry in one instant.
    pub async fn acquire(self: &Arc<Self>) -> AdmissionGuard {
        // The jitter slot picked for the cool-down this waiter is on, kept for
        // as long as the recorded block does not move.
        let mut release_jitter: Option<(Instant, Duration)> = None;
        loop {
            // Registered before the state is read: a wake-up that lands
            // between the check and the wait would otherwise be lost.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let now = Instant::now();
            let wait_until = {
                let mut state = self.lock();
                let blocked_until = state.blocked_until;
                let blocked_wait = match blocked_until {
                    Some(until) if until > now => {
                        // Waiting on the block: take one release slot for it,
                        // once per waiter, so the queue wakes spread.
                        let jitter = match release_jitter {
                            Some((at, jitter)) if at == until => jitter,
                            _ => {
                                let slot = state.release_seq;
                                state.release_seq = state.release_seq.wrapping_add(1);
                                let jitter = RELEASE_SPREAD
                                    .mul_f64((slot % RELEASE_SLOTS) as f64 / RELEASE_SLOTS as f64);
                                release_jitter = Some((until, jitter));
                                jitter
                            }
                        };
                        Some(until + jitter)
                    }
                    // The block just ended (or was expired and cleared). A
                    // waiter that was already on it keeps its own release
                    // deadline; one arriving after it never had a slot, so it
                    // is not delayed.
                    _ => match release_jitter {
                        Some((at, jitter)) => {
                            let deadline = at + jitter;
                            (deadline > now).then_some(deadline)
                        }
                        None => None,
                    },
                };
                if blocked_wait.is_some() {
                    blocked_wait
                } else {
                    match state.spaced_until(now) {
                        Some(at) => Some(at),
                        None => {
                            let at_capacity = state
                                .policy
                                .max_concurrent_requests
                                .is_some_and(|cap| cap > 0 && state.in_flight >= cap);
                            if at_capacity {
                                // Nothing to sleep on: a release wakes us.
                                None
                            } else {
                                state.in_flight += 1;
                                state.last_start = Some(now);
                                return AdmissionGuard {
                                    gate: Arc::clone(self),
                                };
                            }
                        }
                    }
                }
            };
            match wait_until {
                Some(deadline) => {
                    tokio::select! {
                        _ = notified => {}
                        _ = sleep_until(deadline) => {}
                    }
                }
                None => notified.await,
            }
        }
    }

    /// Record the provider's own rate-limit headers from a response. Only this
    /// gate — the one for the provider whose response carried them — is paced.
    ///
    /// - An exhausted requests or tokens window blocks until its reset.
    /// - A partly spent **requests** window spaces the requests that remain
    ///   across the time left, so the burst queues rather than walks into a 429.
    ///
    /// Both waits are bounded by [`HEADER_MAX_WAIT`]: a reset header far in the
    /// future (a date years off, or a provider that lies) delays a request by
    /// at most that long, never wedges the provider for the process lifetime.
    pub fn record_response_headers(&self, headers: &HeaderMap) {
        let remaining_requests = header_u64(headers, "x-ratelimit-remaining-requests")
            .or_else(|| header_u64(headers, "anthropic-ratelimit-requests-remaining"));
        let reset_requests = header_delay(headers, "x-ratelimit-reset-requests")
            .or_else(|| header_delay(headers, "anthropic-ratelimit-requests-reset"));
        let remaining_tokens = header_u64(headers, "x-ratelimit-remaining-tokens")
            .or_else(|| header_u64(headers, "anthropic-ratelimit-tokens-remaining"));
        let reset_tokens = header_delay(headers, "x-ratelimit-reset-tokens")
            .or_else(|| header_delay(headers, "anthropic-ratelimit-tokens-reset"));
        if remaining_requests.is_none()
            && reset_requests.is_none()
            && remaining_tokens.is_none()
            && reset_tokens.is_none()
        {
            return;
        }
        let now = Instant::now();
        let mut wake = false;
        {
            let mut state = self.lock();
            state.headers_seen = true;
            if let Some(remaining) = remaining_requests {
                if remaining == 0 {
                    let wait = reset_requests
                        .unwrap_or(DEFAULT_RATE_LIMIT_COOLDOWN)
                        .min(HEADER_MAX_WAIT);
                    wake |= state.block_until(now + wait);
                } else if let Some(reset) = reset_requests {
                    let reset = reset.min(HEADER_MAX_WAIT);
                    let spacing = reset / u32::try_from(remaining).unwrap_or(u32::MAX);
                    state.header_spacing = Some(spacing);
                    state.pacing_reset_at = Some(now + reset);
                }
            }
            if remaining_tokens == Some(0) {
                let wait = reset_tokens
                    .unwrap_or(DEFAULT_RATE_LIMIT_COOLDOWN)
                    .min(HEADER_MAX_WAIT);
                wake |= state.block_until(now + wait);
            }
        }
        if wake {
            self.notify.notify_waiters();
        }
    }

    /// Record a 429 from this provider: every request to it waits until the
    /// cool-down `retry_after` names (clamped to [`crate::MAX_BACKOFF`]) or
    /// [`DEFAULT_RATE_LIMIT_COOLDOWN`] when the response named none.
    pub fn record_rate_limit(&self, retry_after: Option<Duration>) {
        let wait = retry_after
            .unwrap_or(DEFAULT_RATE_LIMIT_COOLDOWN)
            .min(crate::MAX_BACKOFF);
        if wait.is_zero() {
            return;
        }
        let wake = self.lock().block_until(Instant::now() + wait);
        if wake {
            self.notify.notify_waiters();
        }
    }

    /// Record the cool-down a failing request implies: a 429 (a rate limit,
    /// not a spent account) blocks the provider for the delay it named, and
    /// every other error leaves the gate alone.
    pub fn record_error(&self, err: &anyhow::Error) {
        if let Some(delay) = rate_limit_cooldown(err) {
            self.record_rate_limit(Some(delay));
        }
    }

    /// How much of a recorded cool-down is left, or `None` when the gate is
    /// open. An expired cool-down is cleared here, so a provider is not left
    /// looking blocked after it has come back.
    pub fn blocked_for(&self) -> Option<Duration> {
        let now = Instant::now();
        let mut state = self.lock();
        state.expire(now);
        state.blocked_until.map(|until| until - now)
    }

    /// Requests currently in flight through this gate.
    pub fn in_flight(&self) -> usize {
        self.lock().in_flight
    }

    /// The delay this spawn should wait before its first request, so a batch
    /// of sub-agents spawned in one tick does not send every first request at
    /// once.
    ///
    /// Rising slots half a second apart, capped at about two seconds, with a
    /// little jitter on each; zero when the provider has no limit (a batch of
    /// local-model sub-agents needs no stagger) or this is the first spawn of a
    /// fresh batch.
    pub fn spawn_stagger(&self) -> Duration {
        let now = Instant::now();
        let mut state = self.lock();
        state.expire(now);
        if state.policy.is_unlimited() && !state.headers_seen && state.blocked_until.is_none() {
            return Duration::ZERO;
        }
        let slot = match state.last_spawn {
            Some(last) if now.saturating_duration_since(last) < SPAWN_STAGGER_RESET => state
                .spawn_seq
                .saturating_add(1)
                .min(SPAWN_STAGGER_MAX_SLOT),
            // A fresh batch starts at slot zero, and gets no jitter: the
            // batch's spread is what the rising slots are for.
            _ => {
                state.spawn_seq = 0;
                state.last_spawn = Some(now);
                return Duration::ZERO;
            }
        };
        state.spawn_seq = slot;
        state.last_spawn = Some(now);
        let seq = state.release_seq;
        state.release_seq = state.release_seq.wrapping_add(1);
        let jitter = Duration::from_millis(seq % (SPAWN_STAGGER_JITTER_MAX_MS + 1));
        SPAWN_STAGGER_STEP * slot + jitter
    }
}

/// A held in-flight slot; releases on drop, so a failed or cancelled request
/// can never leak one.
#[derive(Debug)]
pub struct AdmissionGuard {
    gate: Arc<ProviderGate>,
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        {
            let mut state = self.gate.lock();
            state.in_flight = state.in_flight.saturating_sub(1);
        }
        // Woken waiters only need the notifier, not this thread's lock.
        self.gate.notify.notify_waiters();
    }
}

/// The gate for `key`: the one already registered if any request of this
/// provider has passed through yet, else a new one. `policy` is applied to it
/// either way.
pub fn gate_for(key: ProviderKey, policy: GatePolicy) -> Arc<ProviderGate> {
    let gate = {
        let mut gates = GATES.lock().unwrap_or_else(|p| p.into_inner());
        Arc::clone(
            gates
                .entry(key)
                .or_insert_with(|| Arc::new(ProviderGate::new(GatePolicy::UNLIMITED))),
        )
    };
    gate.set_policy(policy);
    gate
}

/// The process-wide gate table, keyed per provider.
static GATES: LazyLock<Mutex<HashMap<ProviderKey, Arc<ProviderGate>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The cool-down a failing request implies: `Some(delay)` for a 429 rate limit
/// (the delay it named, or [`DEFAULT_RATE_LIMIT_COOLDOWN`]), `None` for
/// anything else — a spent account, a 500 or a network failure is not a
/// provider-wide block.
fn rate_limit_cooldown(err: &anyhow::Error) -> Option<Duration> {
    if !crate::is_transient(err) {
        return None;
    }
    let status = err
        .downcast_ref::<crate::ChatError>()
        .and_then(|chat| chat.status);
    let message = err.to_string().to_ascii_lowercase();
    let rate_limited = status == Some(429)
        || message.contains("rate limit")
        || message.contains("rate_limit")
        || message.contains("too many requests")
        || message.contains("returned 429");
    rate_limited.then(|| crate::retry_after_hint(err).unwrap_or(DEFAULT_RATE_LIMIT_COOLDOWN))
}

/// One header's value parsed as a whole number.
fn header_u64(headers: &HeaderMap, name: &str) -> Option<u64> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

/// One header's value as a delay: delta-seconds, a duration (`30s`, `6m0s`) or
/// an absolute time.
fn header_delay(headers: &HeaderMap, name: &str) -> Option<Duration> {
    crate::retry::header_delay(headers.get(name)?.to_str().ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ChatError,
        ChatErrorKind,
    };
    use reqwest::header::{
        HeaderName,
        HeaderValue,
    };

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                HeaderName::from_bytes(name.as_bytes()).expect("a valid header name"),
                HeaderValue::from_str(value).expect("a valid header value"),
            );
        }
        map
    }

    fn capped(n: usize) -> GatePolicy {
        GatePolicy {
            max_concurrent_requests: Some(n),
            ..GatePolicy::UNLIMITED
        }
    }

    /// The concurrency cap holds the request past it until one in flight
    /// finishes, and the slot it took is released on drop.
    #[tokio::test(start_paused = true)]
    async fn the_concurrency_cap_holds_the_extra_request_until_one_finishes() {
        let gate = Arc::new(ProviderGate::new(capped(2)));
        let first = gate.acquire().await;
        let second = gate.acquire().await;
        assert_eq!(gate.in_flight(), 2);

        let mut third = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.acquire().await }
        });
        tokio::task::yield_now().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut third)
                .await
                .is_err(),
            "a third request must wait while two are in flight"
        );
        assert_eq!(gate.in_flight(), 2);

        drop(first);
        let third = tokio::time::timeout(Duration::from_millis(10), &mut third)
            .await
            .expect("the freed slot admits the waiter")
            .expect("the waiter task joins");
        assert_eq!(gate.in_flight(), 2);
        drop((second, third));
        assert_eq!(gate.in_flight(), 0);
    }

    /// A provider with no policy limit and no rate-limit headers is never
    /// throttled: a whole burst is admitted without the clock moving.
    #[tokio::test(start_paused = true)]
    async fn an_unlimited_provider_admits_a_burst_without_waiting() {
        let gate = Arc::new(ProviderGate::new(GatePolicy::UNLIMITED));
        let start = Instant::now();
        let mut guards = Vec::new();
        for _ in 0..50 {
            guards.push(gate.acquire().await);
        }
        assert_eq!(gate.in_flight(), 50);
        assert_eq!(
            Instant::now(),
            start,
            "an unlimited gate must not delay a single request"
        );
    }

    /// One 429 blocks every request to that provider — shared state, not one
    /// cool-down per request — and another provider's requests are untouched
    /// and admitted at once.
    #[tokio::test(start_paused = true)]
    async fn a_429_holds_every_waiter_of_that_provider_and_leaves_another_provider_alone() {
        let gate = Arc::new(ProviderGate::new(capped(4)));
        let other = Arc::new(ProviderGate::new(capped(4)));
        let start = Instant::now();
        gate.record_rate_limit(Some(Duration::from_secs(2)));

        let mut waiters = Vec::new();
        for _ in 0..2 {
            let gate = Arc::clone(&gate);
            waiters.push(tokio::spawn(async move {
                let _guard = gate.acquire().await;
                Instant::now()
            }));
        }
        let mut other_task = tokio::spawn({
            let other = Arc::clone(&other);
            async move {
                let _guard = other.acquire().await;
                Instant::now()
            }
        });
        tokio::task::yield_now().await;

        let admitted_other = (&mut other_task)
            .await
            .expect("the other provider's request joins");
        assert_eq!(
            admitted_other, start,
            "another provider's request must not wait on this provider's 429"
        );

        tokio::time::advance(Duration::from_millis(1_999)).await;
        for waiter in &waiters {
            assert!(
                !waiter.is_finished(),
                "a waiter was admitted before the cool-down expired"
            );
        }
        tokio::time::advance(Duration::from_millis(1) + RELEASE_SPREAD).await;
        for waiter in waiters {
            let admitted = waiter.await.expect("a waiter joins");
            assert!(
                admitted >= start + Duration::from_secs(2),
                "a waiter was admitted {admitted:?} after the 429, before the cool-down"
            );
            assert!(
                admitted <= start + Duration::from_secs(2) + RELEASE_SPREAD,
                "a waiter was admitted at {admitted:?}, past the release spread"
            );
        }
    }

    /// Waiters released together after a cool-down are spread over the release
    /// window instead of all retrying in the same instant: each owns one slot
    /// of [`RELEASE_SPREAD`] / [`RELEASE_SLOTS`], so four waiters wake one
    /// slot apart. The paused clock advances to each timer in turn, so what a
    /// waiter reads when it wakes is its own deadline.
    #[tokio::test(start_paused = true)]
    async fn waiters_released_from_a_cool_down_are_spread_apart() {
        let gate = Arc::new(ProviderGate::new(capped(8)));
        let start = Instant::now();
        gate.record_rate_limit(Some(Duration::from_secs(1)));
        let mut waiters = Vec::new();
        for _ in 0..4 {
            let gate = Arc::clone(&gate);
            waiters.push(tokio::spawn(async move {
                let _guard = gate.acquire().await;
                Instant::now()
            }));
        }
        let mut instants = Vec::new();
        for waiter in waiters {
            instants.push(waiter.await.expect("a waiter joins"));
        }
        instants.sort();
        let window_start = start + Duration::from_secs(1);
        assert!(instants[0] >= window_start, "{instants:?}");
        assert!(
            instants[instants.len() - 1] <= window_start + RELEASE_SPREAD,
            "{instants:?}"
        );
        let mut distinct = instants.clone();
        distinct.dedup();
        assert_eq!(
            distinct.len(),
            4,
            "four waiters must each wake on their own slot, not together: {instants:?}"
        );
    }

    /// A provider that reports its requests window exhausted blocks further
    /// requests until the reset header names — the queue that replaces a 429.
    #[tokio::test(start_paused = true)]
    async fn an_exhausted_window_blocks_until_its_reset() {
        let gate = Arc::new(ProviderGate::new(GatePolicy::UNLIMITED));
        gate.record_response_headers(&headers(&[
            ("x-ratelimit-remaining-requests", "0"),
            ("x-ratelimit-reset-requests", "30s"),
        ]));
        assert!(gate.has_limit(), "a provider reporting headers has a limit");
        assert_eq!(gate.blocked_for(), Some(Duration::from_secs(30)));
        let start = Instant::now();
        let waiter = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move {
                let _guard = gate.acquire().await;
                Instant::now()
            }
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(29_999)).await;
        assert!(
            !waiter.is_finished(),
            "the request must wait out the window the provider reported"
        );
        tokio::time::advance(Duration::from_millis(1)).await;
        let admitted = waiter.await.expect("the waiter joins");
        assert_eq!(admitted, start + Duration::from_secs(30));
    }

    /// A partly spent window spaces out the requests that remain across the
    /// time left, so the burst queues rather than draining into a 429.
    #[tokio::test(start_paused = true)]
    async fn a_partly_spent_window_spaces_the_requests_it_has_left() {
        let gate = Arc::new(ProviderGate::new(GatePolicy::UNLIMITED));
        gate.record_response_headers(&headers(&[
            ("x-ratelimit-remaining-requests", "5"),
            ("x-ratelimit-reset-requests", "5s"),
        ]));
        let start = Instant::now();
        let mut instants = Vec::new();
        for _ in 0..3 {
            let guard = gate.acquire().await;
            instants.push(Instant::now() - start);
            drop(guard);
        }
        assert_eq!(
            instants,
            vec![
                Duration::ZERO,
                Duration::from_secs(1),
                Duration::from_secs(2)
            ],
            "five requests left in a five-second window are one second apart"
        );
    }

    /// The headers pace only the provider whose response carried them: a local
    /// provider beside a limited one is never delayed.
    #[tokio::test(start_paused = true)]
    async fn a_local_provider_is_never_throttled_by_another_providers_headers() {
        let limited = Arc::new(ProviderGate::new(GatePolicy::UNLIMITED));
        let local = Arc::new(ProviderGate::new(GatePolicy::UNLIMITED));
        limited.record_response_headers(&headers(&[
            ("x-ratelimit-remaining-requests", "0"),
            ("x-ratelimit-reset-requests", "60s"),
        ]));
        assert!(limited.blocked_for().is_some());
        let start = Instant::now();
        for _ in 0..5 {
            let _guard = local.acquire().await;
            assert_eq!(
                Instant::now(),
                start,
                "a headerless local provider must not be delayed"
            );
        }
        assert!(!local.has_limit());
        assert!(local.blocked_for().is_none());
    }

    /// Only a 429 rate limit records a cool-down: a spent account, a server
    /// error and a network failure leave the gate open, and a second 429 never
    /// shortens a live cool-down.
    #[tokio::test]
    async fn a_429_records_the_cool_down_and_other_errors_do_not() {
        let gate = Arc::new(ProviderGate::new(GatePolicy::UNLIMITED));
        let chat_error = |status, kind, retry_after, message: &str| {
            anyhow::Error::new(ChatError {
                status,
                kind,
                retry_after,
                message: message.to_string(),
            })
        };

        gate.record_error(&chat_error(
            Some(429),
            ChatErrorKind::UsageLimit,
            Some(Duration::from_secs(30)),
            "quota exceeded",
        ));
        assert!(
            gate.blocked_for().is_none(),
            "a spent account is not a rate limit to wait out"
        );
        gate.record_error(&chat_error(
            Some(500),
            ChatErrorKind::Transient,
            None,
            "boom",
        ));
        assert!(gate.blocked_for().is_none());

        gate.record_error(&chat_error(
            Some(429),
            ChatErrorKind::Transient,
            Some(Duration::from_secs(7)),
            "slow down",
        ));
        // The paused clock still moves a few nanoseconds between the record
        // and the read, so compare with a tolerance rather than exactly.
        let nearly = |expected: Duration| {
            move |left: Option<Duration>| {
                left.is_some_and(|got| got <= expected && expected - got < Duration::from_millis(1))
            }
        };
        let held = gate.blocked_for().expect("a 429 blocks the provider");
        assert!(nearly(Duration::from_secs(7))(Some(held)), "{held:?}");

        // A racing 429 with a shorter Retry-After must not shorten the block.
        gate.record_error(&chat_error(
            Some(429),
            ChatErrorKind::Transient,
            Some(Duration::from_secs(1)),
            "slow down",
        ));
        let held = gate.blocked_for().expect("the block is still held");
        assert!(nearly(Duration::from_secs(7))(Some(held)), "{held:?}");

        // A 429 with no Retry-After falls back to the default cool-down.
        let fresh = Arc::new(ProviderGate::new(GatePolicy::UNLIMITED));
        fresh.record_error(&chat_error(
            Some(429),
            ChatErrorKind::Transient,
            None,
            "rate limited",
        ));
        let held = fresh.blocked_for().expect("a 429 blocks the provider");
        assert!(nearly(DEFAULT_RATE_LIMIT_COOLDOWN)(Some(held)), "{held:?}");
    }

    /// A far-future reset header with requests left — the shape Anthropic's
    /// real headers can take, e.g. a reset in 2100 — is bounded by
    /// [`HEADER_MAX_WAIT`]: the requests the gate paces keep going, instead of
    /// the third one sleeping for years.
    #[tokio::test(start_paused = true)]
    async fn a_far_future_reset_header_with_requests_left_is_bounded() {
        let gate = Arc::new(ProviderGate::new(GatePolicy::UNLIMITED));
        gate.record_response_headers(&headers(&[
            ("anthropic-ratelimit-requests-remaining", "49"),
            ("anthropic-ratelimit-requests-reset", "2100-01-01T00:00:00Z"),
        ]));
        let start = Instant::now();
        let mut instants = Vec::new();
        for _ in 0..3 {
            let guard = gate.acquire().await;
            instants.push(Instant::now() - start);
            drop(guard);
        }
        assert!(
            instants.iter().all(|at| *at <= HEADER_MAX_WAIT),
            "the far-future reset must be capped at {HEADER_MAX_WAIT:?}, got {instants:?}"
        );
        assert!(
            instants[1] >= Duration::from_millis(1),
            "the window still spaces the requests it has left: {instants:?}"
        );
    }

    /// An exhausted window whose reset lies far in the future blocks for at
    /// most [`HEADER_MAX_WAIT`], never for the process lifetime.
    #[tokio::test(start_paused = true)]
    async fn an_exhausted_window_with_a_far_future_reset_is_bounded() {
        let gate = Arc::new(ProviderGate::new(GatePolicy::UNLIMITED));
        gate.record_response_headers(&headers(&[
            ("x-ratelimit-remaining-requests", "0"),
            ("x-ratelimit-reset-requests", "999999999"),
        ]));
        let held = gate.blocked_for().expect("an exhausted window blocks");
        assert!(
            held <= HEADER_MAX_WAIT,
            "the block must be capped at {HEADER_MAX_WAIT:?}, got {held:?}"
        );
        let start = Instant::now();
        let guard = gate.acquire().await;
        let waited = start.elapsed();
        assert!(
            waited <= HEADER_MAX_WAIT + RELEASE_SPREAD,
            "the request must be admitted at the cap, waited {waited:?}"
        );
        drop(guard);
    }

    /// A header window that resets leaves none of its spacing behind: the next
    /// request is admitted on the policy's spacing alone.
    #[tokio::test(start_paused = true)]
    async fn an_expired_header_window_does_not_leave_its_reservation_behind() {
        let gate = Arc::new(ProviderGate::new(GatePolicy {
            max_concurrent_requests: None,
            min_request_interval: Some(Duration::from_millis(100)),
            requests_per_minute: None,
        }));
        // One request in a ten-second window: the admission spaces the next
        // one ten seconds out.
        gate.record_response_headers(&headers(&[
            ("x-ratelimit-remaining-requests", "1"),
            ("x-ratelimit-reset-requests", "10s"),
        ]));
        let first = gate.acquire().await;
        drop(first);
        // The provider then reports a fresh window that resets in one second.
        gate.record_response_headers(&headers(&[
            ("x-ratelimit-remaining-requests", "10"),
            ("x-ratelimit-reset-requests", "1s"),
        ]));
        tokio::time::advance(Duration::from_secs(1) + Duration::from_millis(1)).await;
        let start = Instant::now();
        let guard = gate.acquire().await;
        let waited = start.elapsed();
        assert!(
            waited <= Duration::from_millis(100),
            "the stale 10s spacing still held the gate for {waited:?}"
        );
        drop(guard);
    }

    /// A 429 invalidates the window whose spacing it interrupted: once the
    /// shared cool-down ends, the next request is admitted on the policy's
    /// spacing, not on the dead window's far-away reservation.
    #[tokio::test(start_paused = true)]
    async fn a_429_after_a_header_window_drops_the_windows_spacing() {
        let gate = Arc::new(ProviderGate::new(GatePolicy {
            max_concurrent_requests: None,
            min_request_interval: Some(Duration::from_millis(100)),
            requests_per_minute: None,
        }));
        gate.record_response_headers(&headers(&[
            ("x-ratelimit-remaining-requests", "1"),
            ("x-ratelimit-reset-requests", "30s"),
        ]));
        let start = Instant::now();
        let first = gate.acquire().await;
        drop(first);
        assert!(Instant::now() == start, "the first request starts at once");
        // That request got a 429: the 30 s window spacing is gone with it.
        let cooldown = Duration::from_secs(5);
        gate.record_rate_limit(Some(cooldown));
        let second = gate.acquire().await;
        let admitted = Instant::now() - start;
        drop(second);
        assert!(
            admitted >= cooldown,
            "the request waits out the cool-down: admitted {admitted:?} after the first"
        );
        assert!(
            admitted <= cooldown + Duration::from_millis(100) + RELEASE_SPREAD,
            "the 429 invalidated the window's spacing, but the gate held the \
             request past the cool-down: admitted {admitted:?} after the first"
        );
    }

    /// A window reset keeps the policy's spacing: the next request is admitted
    /// one policy interval after the previous one, not one window-reset after
    /// it.
    #[tokio::test(start_paused = true)]
    async fn a_window_reset_keeps_the_policy_spacing() {
        let gate = Arc::new(ProviderGate::new(GatePolicy {
            max_concurrent_requests: None,
            min_request_interval: Some(Duration::from_secs(5)),
            requests_per_minute: None,
        }));
        gate.record_response_headers(&headers(&[
            ("x-ratelimit-remaining-requests", "1"),
            ("x-ratelimit-reset-requests", "10s"),
        ]));
        let start = Instant::now();
        let first = gate.acquire().await;
        drop(first);
        // A fresh window that resets in one second replaces the ten-second one.
        gate.record_response_headers(&headers(&[
            ("x-ratelimit-remaining-requests", "10"),
            ("x-ratelimit-reset-requests", "1s"),
        ]));
        // The request arrives after that window has reset.
        tokio::time::advance(Duration::from_secs(1) + Duration::from_millis(1)).await;
        let second = gate.acquire().await;
        let admitted = Instant::now() - start;
        drop(second);
        assert!(
            admitted >= Duration::from_secs(5),
            "the policy's 5s spacing still applies after the window reset: \
             admitted {admitted:?} after the previous request"
        );
    }

    /// A zero cap, zero requests-per-minute or a zero interval is no limit: it
    /// must not read as a limit and must not hold every request forever.
    #[tokio::test(start_paused = true)]
    async fn a_zero_cap_or_zero_rpm_is_no_limit() {
        let policy = GatePolicy {
            max_concurrent_requests: Some(0),
            min_request_interval: Some(Duration::ZERO),
            requests_per_minute: Some(0),
        };
        assert!(policy.is_unlimited(), "{policy:?}");
        let gate = Arc::new(ProviderGate::new(policy));
        assert!(!gate.has_limit());
        let start = Instant::now();
        let mut guards = Vec::new();
        for i in 0..10 {
            let guard = tokio::time::timeout(Duration::from_millis(10), gate.acquire())
                .await
                .unwrap_or_else(|_| panic!("a zero limit must not hold request {i}"));
            guards.push(guard);
        }
        assert_eq!(gate.in_flight(), 10);
        assert_eq!(Instant::now(), start);
        drop(guards);
    }

    /// A cool-down that has expired is cleared: a provider that was once
    /// blocked is not treated as limited — or staggered — for the rest of the
    /// process.
    #[tokio::test(start_paused = true)]
    async fn an_expired_cool_down_leaves_the_gate_unlimited() {
        let gate = Arc::new(ProviderGate::new(GatePolicy::UNLIMITED));
        gate.record_rate_limit(Some(Duration::from_secs(1)));
        assert!(gate.has_limit());
        tokio::time::advance(Duration::from_millis(1_001)).await;
        assert_eq!(gate.blocked_for(), None);
        assert!(
            !gate.has_limit(),
            "an expired cool-down must not keep the provider limited"
        );
        for _ in 0..3 {
            assert_eq!(
                gate.spawn_stagger(),
                Duration::ZERO,
                "a provider with no limit gets no fan-out stagger"
            );
        }
    }

    /// The spawn stagger rises across a batch of spawns, is capped at about
    /// two seconds, resets after the batch is long gone, and is zero for a
    /// provider with no limit at all.
    #[tokio::test(start_paused = true)]
    async fn the_spawn_stagger_spreads_a_batch_only_for_a_limited_provider() {
        let limited = Arc::new(ProviderGate::new(capped(8)));
        let delays: Vec<Duration> = (0..6).map(|_| limited.spawn_stagger()).collect();
        assert_eq!(
            delays[0],
            Duration::ZERO,
            "the first spawn of a batch starts immediately"
        );
        let jitter = Duration::from_millis(SPAWN_STAGGER_JITTER_MAX_MS);
        for (slot, delay) in delays.iter().enumerate().skip(1) {
            let base = SPAWN_STAGGER_STEP * (slot as u32).min(SPAWN_STAGGER_MAX_SLOT);
            assert!(
                *delay >= base && *delay <= base + jitter,
                "spawn {slot}: {delay:?} is not one {base:?} slot plus its jitter: {delays:?}"
            );
        }
        // Spelled out: 0, then one step, two steps, three, and the cap.
        assert!(delays[1] >= SPAWN_STAGGER_STEP && delays[1] <= SPAWN_STAGGER_STEP + jitter);
        assert!(
            delays[2] >= SPAWN_STAGGER_STEP * 2 && delays[2] <= SPAWN_STAGGER_STEP * 2 + jitter
        );
        assert!(
            delays[3] >= SPAWN_STAGGER_STEP * 3 && delays[3] <= SPAWN_STAGGER_STEP * 3 + jitter
        );
        let ceiling = SPAWN_STAGGER_STEP * SPAWN_STAGGER_MAX_SLOT + jitter;
        assert!(
            delays[4] >= SPAWN_STAGGER_STEP * SPAWN_STAGGER_MAX_SLOT && delays[4] <= ceiling,
            "{delays:?}"
        );
        assert!(delays[5] <= ceiling, "the stagger is capped: {delays:?}");

        let unlimited = Arc::new(ProviderGate::new(GatePolicy::UNLIMITED));
        for _ in 0..5 {
            assert_eq!(
                unlimited.spawn_stagger(),
                Duration::ZERO,
                "a provider with no limit needs no stagger"
            );
        }

        tokio::time::advance(SPAWN_STAGGER_RESET + Duration::from_millis(1)).await;
        assert_eq!(
            limited.spawn_stagger(),
            Duration::ZERO,
            "a spawn much later starts a fresh batch"
        );
    }

    /// One gate per provider identity: the same name, endpoint and key share
    /// one gate (trailing slash and all), a different key is a different
    /// provider's limit, and neither the key's own text nor its digest ever
    /// appears in its debug output.
    #[tokio::test]
    async fn one_gate_is_shared_by_every_request_of_a_provider() {
        let secret = "sk-very-secret-value";
        let key = ProviderKey::new("rate-gate-shared", "https://example.test/v1", Some(secret));
        let digest = crate::media::sha256_hex(secret.as_bytes());
        let debug = format!("{key:?}");
        assert!(
            !debug.contains(secret) && !debug.contains(&digest),
            "the key holds a digest, never the credential, and prints neither: {debug}"
        );
        assert!(debug.contains("redacted"), "{debug}");
        assert!(
            format!(
                "{:?}",
                ProviderKey::new("rate-gate-shared", "https://example.test/v1", None)
            )
            .contains("none"),
            "a keyless provider prints none, not an empty digest"
        );
        let a = gate_for(key.clone(), capped(3));
        let b = gate_for(
            ProviderKey::new("rate-gate-shared", "https://example.test/v1/", Some(secret)),
            capped(3),
        );
        assert!(Arc::ptr_eq(&a, &b), "one endpoint is one gate");
        let _first = a.acquire().await;
        let _second = b.acquire().await;
        assert_eq!(a.in_flight(), 2);
        assert_eq!(b.in_flight(), 2);

        let other = gate_for(
            ProviderKey::new("rate-gate-shared", "https://example.test/v1", Some("k2")),
            GatePolicy::UNLIMITED,
        );
        assert!(
            !Arc::ptr_eq(&a, &other),
            "another credential at the same endpoint is its own limit"
        );
        assert_eq!(other.in_flight(), 0);
    }
}
