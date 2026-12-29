//! ACP quota wire types (the Quotas and Limits RFD, `unstable_quota` in the
//! schema) and their mapping onto hrdr's own [`QuotaPool`] / [`QuotaMeter`].
//!
//! The wire keeps ACP's names (`poolId`, `meterId`, `usedPercent`, `window`,
//! `resetsAt`); [`AcpQuotaSnapshot::into_pools`] turns them into hrdr's, the
//! ISO 8601 `window` into seconds and the RFC 3339 `resetsAt` into Unix
//! seconds. A value that does not parse is dropped, never guessed.

use std::collections::BTreeMap;
use std::sync::{
    Arc,
    Mutex,
};
use std::time::Duration;

use jiff::fmt::temporal::SpanParser;
use jiff::tz::TimeZone;
use jiff::{
    Timestamp,
    ZonedDateTime,
};
use serde::{
    Deserialize,
    Serialize,
};

use super::{
    AcpClient,
    JsonRpcError,
};
use crate::provider_usage::{
    AcpLiveQuota,
    ProviderUsageSnapshot,
    QuotaMeter,
    QuotaMeterStatus,
    QuotaPool,
    QuotaPoolState,
};

/// The `-32003` (Quota exceeded) JSON-RPC error code.
pub const ACP_QUOTA_EXCEEDED_CODE: i64 = -32003;

/// How long a `quota/status` request may take before the caller gives up on it.
pub const ACP_QUOTA_STATUS_TIMEOUT: Duration = Duration::from_secs(10);

/// `quota/status` result and `quota/status_update` params: every pool the agent
/// knows about, in display order.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AcpQuotaSnapshot {
    /// Required, though it can be empty: a payload without it is not a
    /// snapshot.
    pub pools: Vec<AcpQuotaPool>,
}

/// One `QuotaPool` on the wire.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpQuotaPool {
    pub pool_id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    /// Absent when the agent does not know.
    #[serde(default)]
    pub state: Option<QuotaPoolState>,
    /// Required, though it can be empty.
    pub meters: Vec<AcpQuotaMeter>,
}

/// One `QuotaMeter` on the wire.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpQuotaMeter {
    pub meter_id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub used_percent: Option<f64>,
    #[serde(default)]
    pub used: Option<f64>,
    #[serde(default)]
    pub limit: Option<f64>,
    #[serde(default)]
    pub remaining: Option<f64>,
    #[serde(default)]
    pub unit: Option<String>,
    /// ISO 8601 duration (`PT5H`, `P7D`, `P1M`).
    #[serde(default)]
    pub window: Option<String>,
    /// RFC 3339 timestamp.
    #[serde(default)]
    pub resets_at: Option<String>,
    #[serde(default)]
    pub status: Option<QuotaMeterStatus>,
}

/// `QuotaExceededErrorData`, the `data` of a `-32003` error. Every field is
/// optional: an agent that never advertised `quota` omits the ids.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaExceededErrorData {
    #[serde(default)]
    pub pool_id: Option<String>,
    #[serde(default)]
    pub meter_id: Option<String>,
    /// RFC 3339 timestamp.
    #[serde(default)]
    pub resets_at: Option<String>,
}

/// The quota snapshot one ACP connection holds: the pools of the last
/// `quota/status` reply or `quota/status_update` it received, which replaced
/// whatever it held before.
#[derive(Debug, Clone, PartialEq)]
pub struct AcpQuotaStatus {
    pub pools: Vec<QuotaPool>,
    /// Unix seconds when the snapshot arrived (the RFD's snapshot carries no
    /// timestamp of its own).
    pub received_at: u64,
}

impl AcpQuotaStatus {
    /// Read a snapshot payload received now; `None` when it is not one.
    pub(crate) fn received(payload: serde_json::Value) -> Option<Self> {
        let snapshot: AcpQuotaSnapshot = serde_json::from_value(payload).ok()?;
        let received_at = u64::try_from(Timestamp::now().as_second()).unwrap_or(0);
        Some(Self {
            pools: snapshot.into_pools(received_at),
            received_at,
        })
    }
}

/// A live ACP session's usage source, from [`crate::Agent::acp_quota`]: its
/// tier and its connection, which holds the quota snapshot and can be asked
/// for a fresh one without the agent's lock.
#[derive(Clone)]
pub struct AcpQuota {
    tier: Option<String>,
    client: Arc<AcpClient>,
    billing: super::AcpBilling,
    billing_configured: bool,
    cost: Arc<Mutex<super::cost::AcpCostTracker>>,
}

impl AcpQuota {
    pub(crate) fn new(
        tier: Option<String>,
        client: Arc<AcpClient>,
        billing: super::AcpBilling,
        billing_configured: bool,
        cost: Arc<Mutex<super::cost::AcpCostTracker>>,
    ) -> Self {
        Self {
            tier,
            client,
            billing,
            billing_configured,
            cost,
        }
    }

    /// What the connection holds now: the tier, the last snapshot, if any,
    /// and the session's billing (with where it came from) and reported cost.
    pub fn cached(&self) -> AcpLiveQuota {
        let status = self.client.quota_snapshot();
        let (billing, billing_source) = super::AcpBilling::resolve(
            self.billing_configured.then_some(self.billing),
            self.billing,
            self.client.detected_billing(),
        );
        AcpLiveQuota {
            tier: self.tier.clone(),
            received_at: status.as_ref().map(|s| s.received_at),
            pools: status.map(|s| s.pools),
            error: None,
            billing: Some(billing),
            billing_source: Some(billing_source),
            session_cost: self
                .cost
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .totals()
                .clone(),
        }
    }

    /// Ask the agent for a fresh snapshot (`quota/status`, only when it
    /// advertised `quota`) and report it. A failure is the card's error, next
    /// to whatever the connection still holds: nothing after an error reply
    /// (quota is unknown then), the last snapshot after a timeout.
    pub async fn refresh(&self) -> AcpLiveQuota {
        let error = self.client.quota_status().await.err();
        AcpLiveQuota {
            error: error.map(|err| err.to_string()),
            ..self.cached()
        }
    }
}

/// The live ACP session's usage source, kept on the agent beside its turn lock
/// and shared with its [`crate::AgentHandle`], so `/usage` and the status bar
/// read and refresh it without waiting on a running turn.
#[derive(Clone, Default)]
pub(crate) struct AcpQuotaSlot(Arc<Mutex<Option<AcpQuota>>>);

impl AcpQuotaSlot {
    pub(crate) fn get(&self) -> Option<AcpQuota> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub(crate) fn set(&self, quota: Option<AcpQuota>) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = quota;
    }

    pub(crate) fn clear(&self) {
        self.set(None);
    }
}

/// Ask every live ACP session for a fresh snapshot ([`AcpQuota::refresh`]),
/// all at once, so the whole refresh takes one `quota/status` timeout however
/// many agents there are. Keyed as `sources` is.
pub async fn refresh_acp_quota(
    sources: BTreeMap<String, AcpQuota>,
) -> BTreeMap<String, AcpLiveQuota> {
    futures_util::future::join_all(
        sources
            .into_iter()
            .map(|(provider, source)| async move { (provider, source.refresh().await) }),
    )
    .await
    .into_iter()
    .collect()
}

/// Fill each ACP card in `snapshots` from its fresh answer in `refreshed`,
/// matched by provider name ([`ProviderUsageSnapshot::apply_acp_live`]). An
/// answer with no card is dropped.
pub fn apply_acp_refresh(
    snapshots: &mut [ProviderUsageSnapshot],
    refreshed: BTreeMap<String, AcpLiveQuota>,
) {
    for (provider, live) in refreshed {
        if let Some(snap) = snapshots.iter_mut().find(|s| s.provider == provider) {
            snap.apply_acp_live(live);
        }
    }
}

impl AcpQuotaSnapshot {
    /// hrdr's pools for this snapshot. `received_at` (Unix seconds) anchors a
    /// meter's calendar `window` when it reports no `resetsAt`.
    ///
    /// A pool whose `state` is absent keeps it absent: the agent does not know.
    pub fn into_pools(self, received_at: u64) -> Vec<QuotaPool> {
        self.pools
            .into_iter()
            .map(|pool| QuotaPool {
                id: pool.pool_id,
                label: pool.label,
                description: pool.description,
                url: pool.url,
                state: pool.state,
                meters: pool
                    .meters
                    .into_iter()
                    .map(|meter| meter.into_meter(received_at))
                    .collect(),
            })
            .collect()
    }
}

impl AcpQuotaMeter {
    fn into_meter(self, received_at: u64) -> QuotaMeter {
        let resets_at = self.resets_at.as_deref().and_then(rfc3339_unix_secs);
        let window_secs = self
            .window
            .as_deref()
            .and_then(|w| iso8601_window_secs(w, resets_at.unwrap_or(received_at)));
        QuotaMeter {
            id: self.meter_id,
            label: self.label,
            used_pct: self.used_percent,
            used: self.used,
            limit: self.limit,
            remaining: self.remaining,
            unit: self.unit,
            window_secs,
            resets_at,
            status: self.status,
        }
    }
}

/// An RFC 3339 timestamp as Unix seconds; `None` when it does not parse or is
/// before the epoch.
fn rfc3339_unix_secs(stamp: &str) -> Option<u64> {
    let ts: Timestamp = stamp.trim().parse().ok()?;
    u64::try_from(ts.as_second()).ok()
}

/// The length in seconds of an ISO 8601 duration window that ends at
/// `end_unix_secs` (UTC). Anchoring at the window's end makes a calendar
/// period exact: `P1M` ending on 1 November is October's 31 days. `None` for a
/// duration that does not parse, is shorter than a second, or leaves the time
/// range.
fn iso8601_window_secs(window: &str, end_unix_secs: u64) -> Option<u64> {
    static PARSER: SpanParser = SpanParser::new();
    let span = PARSER.parse_span(window.trim()).ok()?;
    if !span.is_positive() {
        return None;
    }
    let end = Timestamp::from_second(i64::try_from(end_unix_secs).ok()?).ok()?;
    let end = end.to_zoned_datetime(TimeZone::UTC);
    let start: ZonedDateTime = end.checked_sub(span).ok()?;
    let secs = end.timestamp().duration_since(start.timestamp()).as_secs();
    u64::try_from(secs).ok().filter(|&s| s > 0)
}

/// The `QuotaExceededErrorData` of a `-32003` error, or `None` for any other
/// error. A `-32003` with no (or unreadable) `data` still reads as quota
/// exceeded, with nothing named.
pub fn quota_exceeded(err: &JsonRpcError) -> Option<QuotaExceededErrorData> {
    if err.code != ACP_QUOTA_EXCEEDED_CODE {
        return None;
    }
    Some(
        err.data
            .clone()
            .and_then(|data| serde_json::from_value(data).ok())
            .unwrap_or_default(),
    )
}

/// The turn error for a `-32003` reply: the agent's message, then the pool and
/// meter it names (with their labels from `pools`, the connection's last
/// snapshot, when it has them) and when the limit resets.
pub fn describe_quota_exceeded(
    message: &str,
    data: &QuotaExceededErrorData,
    pools: &[QuotaPool],
) -> String {
    let pool = data
        .pool_id
        .as_deref()
        .and_then(|id| pools.iter().find(|p| p.id == id));
    let mut parts = Vec::new();
    if let Some(id) = data.pool_id.as_deref() {
        parts.push(named("pool", id, pool.and_then(|p| p.label.as_deref())));
    }
    if let Some(id) = data.meter_id.as_deref() {
        let label = pool
            .and_then(|p| p.meters.iter().find(|m| m.id == id))
            .and_then(|m| m.label.as_deref());
        parts.push(named("meter", id, label));
    }
    parts.push(match data.resets_at.as_deref() {
        Some(at) => format!("resets {at}"),
        None => "reset time not reported".to_string(),
    });
    let message = message.trim();
    let message = if message.is_empty() {
        "limit reached"
    } else {
        message
    };
    format!("ACP quota exceeded: {message} ({})", parts.join(", "))
}

fn named(kind: &str, id: &str, label: Option<&str>) -> String {
    match label.map(str::trim).filter(|l| !l.is_empty()) {
        Some(label) => format!("{kind} {label} (`{id}`)"),
        None => format!("{kind} `{id}`"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The RFD's "Example": a subscription whose 5-hour window is used up.
    fn rfd_example_params() -> serde_json::Value {
        json!({
            "pools": [
                {
                    "poolId": "plan",
                    "label": "Plan usage",
                    "state": "exhausted",
                    "meters": [
                        {
                            "meterId": "five_hour",
                            "label": "5-hour limit",
                            "usedPercent": 100,
                            "window": "PT5H",
                            "resetsAt": "2026-10-06T18:00:00Z",
                            "status": "exceeded"
                        },
                        {
                            "meterId": "seven_day",
                            "label": "Weekly limit",
                            "usedPercent": 64,
                            "window": "P7D",
                            "resetsAt": "2026-10-09T09:00:00Z",
                            "status": "ok"
                        }
                    ]
                },
                {
                    "poolId": "extra_usage",
                    "label": "Extra usage",
                    "state": "available",
                    "meters": [
                        {
                            "meterId": "monthly_cap",
                            "label": "Monthly spend limit",
                            "used": 12.4,
                            "limit": 50,
                            "unit": "USD",
                            "usedPercent": 24.8,
                            "resetsAt": "2026-11-01T00:00:00Z",
                            "status": "ok"
                        }
                    ]
                }
            ]
        })
    }

    #[test]
    fn the_rfd_example_snapshot_maps_onto_hrdrs_pools_and_meters() {
        let snapshot: AcpQuotaSnapshot =
            serde_json::from_value(rfd_example_params()).expect("RFD example parses");
        let pools = snapshot.into_pools(0);
        assert_eq!(pools.len(), 2);

        let plan = &pools[0];
        assert_eq!(plan.id, "plan");
        assert_eq!(plan.display_label(), "Plan usage");
        assert_eq!(plan.state, Some(QuotaPoolState::Exhausted));
        let five_hour = &plan.meters[0];
        assert_eq!(five_hour.id, "five_hour");
        assert_eq!(five_hour.display_label(), "5-hour limit");
        assert_eq!(five_hour.used_pct, Some(100.0));
        assert_eq!(five_hour.window_secs, Some(5 * 3600));
        // 2026-10-06T18:00:00Z
        assert_eq!(five_hour.resets_at, Some(1_791_309_600));
        assert_eq!(five_hour.status, Some(QuotaMeterStatus::Exceeded));
        let seven_day = &plan.meters[1];
        assert_eq!(seven_day.window_secs, Some(7 * 86_400));
        assert_eq!(seven_day.status, Some(QuotaMeterStatus::Ok));

        let extra = &pools[1];
        assert_eq!(extra.state, Some(QuotaPoolState::Available));
        let cap = &extra.meters[0];
        assert_eq!(cap.used, Some(12.4));
        assert_eq!(cap.limit, Some(50.0));
        assert_eq!(cap.unit.as_deref(), Some("USD"));
        assert_eq!(cap.window_secs, None, "the example reports no window");
        // 2026-11-01T00:00:00Z
        assert_eq!(cap.resets_at, Some(1_793_491_200));
    }

    /// The RFD's Gemini CLI mapping: no `state` (unknown, not available), no
    /// `window`.
    #[test]
    fn a_pool_without_a_state_has_none_and_a_meter_without_a_window_has_none() {
        let snapshot: AcpQuotaSnapshot = serde_json::from_value(json!({
            "pools": [{
                "poolId": "gemini-2.5-pro",
                "label": "Gemini 2.5 Pro",
                "meters": [{
                    "meterId": "quota",
                    "usedPercent": 70,
                    "resetsAt": "2026-10-07T07:00:00Z"
                }]
            }]
        }))
        .expect("Gemini example parses");
        let pools = snapshot.into_pools(0);
        assert_eq!(pools[0].state, None, "absent means the agent does not know");
        assert_eq!(pools[0].meters[0].window_secs, None);
        assert_eq!(pools[0].meters[0].used_pct, Some(70.0));
    }

    #[test]
    fn unknown_states_and_statuses_and_null_fields_follow_the_rfd() {
        let snapshot: AcpQuotaSnapshot = serde_json::from_value(json!({
            "pools": [{
                "poolId": "p",
                "state": "_vendor_paused",
                "url": null,
                "meters": [{
                    "meterId": "m",
                    "status": "_vendor_soft",
                    "usedPercent": null,
                    "resetsAt": "not a time",
                    "window": "five hours"
                }]
            }]
        }))
        .expect("parses");
        let pools = snapshot.into_pools(0);
        assert_eq!(pools[0].state, Some(QuotaPoolState::Unavailable));
        assert_eq!(pools[0].url, None);
        let meter = &pools[0].meters[0];
        assert_eq!(meter.status, Some(QuotaMeterStatus::Unknown));
        assert_eq!(meter.used_pct, None);
        assert_eq!(meter.resets_at, None, "an unreadable time is dropped");
        assert_eq!(meter.window_secs, None, "a non-ISO window is dropped");
    }

    /// `pools` and `meters` are required: a payload without them is not a
    /// snapshot, so it leaves quota unknown instead of empty.
    #[test]
    fn a_payload_without_pools_or_meters_is_not_a_snapshot() {
        assert_eq!(AcpQuotaStatus::received(json!({})), None);
        assert_eq!(
            AcpQuotaStatus::received(json!({ "pools": [{ "poolId": "plan" }] })),
            None
        );
        let empty = AcpQuotaStatus::received(json!({ "pools": [] })).expect("empty is a snapshot");
        assert!(empty.pools.is_empty());
    }

    /// Spec examples from the RFD (`PT1M`, `PT5H`, `P7D`, `P1M`) and ISO 8601's
    /// combined form; a calendar month is measured back from its end.
    #[test]
    fn iso8601_windows_convert_to_seconds_ending_at_their_anchor() {
        let nov_1 = rfc3339_unix_secs("2026-11-01T00:00:00Z").unwrap();
        let mar_1 = rfc3339_unix_secs("2026-03-01T00:00:00Z").unwrap();
        assert_eq!(iso8601_window_secs("PT1M", nov_1), Some(60));
        assert_eq!(iso8601_window_secs("PT5H", nov_1), Some(18_000));
        assert_eq!(iso8601_window_secs("P7D", nov_1), Some(604_800));
        assert_eq!(iso8601_window_secs("P1W", nov_1), Some(604_800));
        assert_eq!(iso8601_window_secs("P1DT12H", nov_1), Some(129_600));
        assert_eq!(iso8601_window_secs("P1M", nov_1), Some(31 * 86_400));
        assert_eq!(iso8601_window_secs("P1M", mar_1), Some(28 * 86_400));
        assert_eq!(iso8601_window_secs("P0D", nov_1), None);
        assert_eq!(iso8601_window_secs("PT0.5S", nov_1), None, "under a second");
        assert_eq!(iso8601_window_secs("-P1D", nov_1), None);
        assert_eq!(iso8601_window_secs("5h", nov_1), None, "not ISO 8601");
        assert_eq!(iso8601_window_secs("", nov_1), None);
    }

    /// A meter's calendar window ends at its own `resetsAt`, not when the
    /// snapshot arrived.
    #[test]
    fn a_monthly_window_is_measured_back_from_the_meters_reset() {
        let snapshot: AcpQuotaSnapshot = serde_json::from_value(json!({
            "pools": [{
                "poolId": "premium_interactions",
                "meters": [{
                    "meterId": "monthly",
                    "window": "P1M",
                    "resetsAt": "2026-03-01T00:00:00Z"
                }]
            }]
        }))
        .expect("parses");
        let received_in_november = rfc3339_unix_secs("2026-11-15T00:00:00Z").unwrap();
        let pools = snapshot.into_pools(received_in_november);
        assert_eq!(
            pools[0].meters[0].window_secs,
            Some(28 * 86_400),
            "February"
        );
    }

    #[test]
    fn rfc3339_times_convert_to_unix_seconds() {
        assert_eq!(rfc3339_unix_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            rfc3339_unix_secs("2026-10-06T20:00:00+02:00"),
            Some(1_791_309_600)
        );
        assert_eq!(rfc3339_unix_secs("1969-12-31T23:59:59Z"), None);
        assert_eq!(rfc3339_unix_secs("2026-10-06"), None, "no time, no offset");
    }

    /// The RFD's v1 `-32003` reply.
    #[test]
    fn a_quota_exceeded_error_names_its_pool_meter_and_reset() {
        let err: JsonRpcError = serde_json::from_value(json!({
            "code": -32003,
            "message": "5-hour limit reached",
            "data": {
                "poolId": "plan",
                "meterId": "five_hour",
                "resetsAt": "2026-10-06T18:00:00Z"
            }
        }))
        .unwrap();
        let data = quota_exceeded(&err).expect("-32003 is quota exceeded");
        assert_eq!(data.pool_id.as_deref(), Some("plan"));

        let bare = describe_quota_exceeded(&err.message, &data, &[]);
        assert_eq!(
            bare,
            "ACP quota exceeded: 5-hour limit reached (pool `plan`, meter `five_hour`, \
             resets 2026-10-06T18:00:00Z)"
        );

        let snapshot: AcpQuotaSnapshot = serde_json::from_value(rfd_example_params()).unwrap();
        let labelled = describe_quota_exceeded(&err.message, &data, &snapshot.into_pools(0));
        assert_eq!(
            labelled,
            "ACP quota exceeded: 5-hour limit reached (pool Plan usage (`plan`), \
             meter 5-hour limit (`five_hour`), resets 2026-10-06T18:00:00Z)"
        );
    }

    #[test]
    fn only_minus_32003_is_quota_exceeded_and_its_data_is_optional() {
        let other = JsonRpcError {
            code: -32000,
            message: "auth".to_string(),
            data: None,
        };
        assert_eq!(quota_exceeded(&other), None);
        let bare = JsonRpcError {
            code: ACP_QUOTA_EXCEEDED_CODE,
            message: String::new(),
            data: None,
        };
        let data = quota_exceeded(&bare).expect("quota exceeded without data");
        assert_eq!(
            describe_quota_exceeded(&bare.message, &data, &[]),
            "ACP quota exceeded: limit reached (reset time not reported)"
        );
    }
}
