//! The ChatGPT/Codex backend's plan windows and credits, read off its responses
//! into a provider-neutral [`QuotaReport`].
//!
//! OpenAI does not document these; the names and the parsing rules follow the
//! Codex CLI's own reader, `codex-rs/codex-api/src/rate_limits.rs` in
//! `openai/codex` (`parse_all_rate_limits`, `parse_rate_limit_event`):
//!
//! - **Headers**, one family per metered limit: the default `x-codex-*`, and
//!   `x-<limit-id>-*` for every other limit, discovered from its
//!   `-primary-used-percent` header. A family has a `primary` and a `secondary`
//!   window (`-used-percent`, `-window-minutes`, `-reset-at` in Unix seconds)
//!   and an optional `-limit-name`. Credits are the account-wide
//!   `x-codex-credits-{has-credits,unlimited,balance}`.
//! - **Stream event** `{"type": "codex.rate_limits", …}`: `plan_type`,
//!   `rate_limits.{primary,secondary}` windows (`used_percent`,
//!   `window_minutes`, `reset_at`), `credits` and the limit's id in
//!   `metered_limit_name` or `limit_name`.
//!
//! Each limit becomes a pool named by its id (`codex`, `codex_other`), each
//! window a meter (`primary`, `secondary`), and the credits a `credits` pool.
//! Like [`crate::RateLimits`], nothing here can fail a response: a malformed
//! figure drops that figure.

use reqwest::header::HeaderMap;
use serde_json::Value;

use crate::quota::{
    QuotaMeter,
    QuotaPool,
    QuotaPoolState,
    QuotaReport,
    UsageSource,
};

/// The default limit family's id, and its header prefix's name.
const DEFAULT_LIMIT_ID: &str = "codex";

/// The id of the pool the account's credits become.
const CREDITS_POOL_ID: &str = "credits";

/// A share used at or past which a window's pool reads as exhausted.
const EXHAUSTED_PCT: f64 = 100.0;

/// One window as either source reports it, before it becomes a meter.
struct Window {
    used_percent: f64,
    window_minutes: Option<i64>,
    reset_at: Option<i64>,
}

/// Every limit family and the credits on a Codex response's headers, or `None`
/// when they carry no window and no credits.
pub(crate) fn codex_quota_from_headers(headers: &HeaderMap, now: u64) -> Option<QuotaReport> {
    let mut limit_ids: std::collections::BTreeSet<String> = headers
        .keys()
        .filter_map(|name| {
            let family = name
                .as_str()
                .strip_prefix("x-")?
                .strip_suffix("-primary-used-percent")?;
            Some(limit_id(family))
        })
        .collect();
    limit_ids.remove(DEFAULT_LIMIT_ID);

    let mut pools: Vec<QuotaPool> = std::iter::once(DEFAULT_LIMIT_ID.to_string())
        .chain(limit_ids)
        .filter_map(|id| {
            let prefix = format!("x-{}", id.replace('_', "-"));
            let window = |which: &str| header_window(headers, &prefix, which);
            let label = header_str(headers, &format!("{prefix}-limit-name"))
                .filter(|name| !name.is_empty())
                .map(str::to_string);
            limit_pool(id, label, window("primary"), window("secondary"))
        })
        .collect();
    pools.extend(header_credits(headers));
    report(UsageSource::ResponseHeaders, now, None, pools)
}

/// The pools and plan a `codex.rate_limits` stream event reports, or `None` for
/// any other event or one that reports nothing.
pub(crate) fn codex_quota_from_event(ev: &Value, now: u64) -> Option<QuotaReport> {
    if ev.get("type").and_then(Value::as_str) != Some("codex.rate_limits") {
        return None;
    }
    let windows = ev.get("rate_limits");
    let window = |which: &str| event_window(windows?.get(which)?);
    let id = ["metered_limit_name", "limit_name"]
        .into_iter()
        .find_map(|key| ev.get(key).and_then(Value::as_str))
        .map(limit_id)
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| DEFAULT_LIMIT_ID.to_string());

    let mut pools: Vec<QuotaPool> = limit_pool(id, None, window("primary"), window("secondary"))
        .into_iter()
        .collect();
    pools.extend(ev.get("credits").and_then(|c| {
        credits_pool(
            c.get("has_credits")?.as_bool()?,
            c.get("unlimited")?.as_bool()?,
            c.get("balance").and_then(Value::as_str),
        )
    }));
    let tier = ev
        .get("plan_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|plan| !plan.is_empty())
        .map(str::to_string);
    report(UsageSource::StreamEvent, now, tier, pools)
}

/// The report, or `None` when it would say nothing at all.
fn report(
    source: UsageSource,
    now: u64,
    tier: Option<String>,
    pools: Vec<QuotaPool>,
) -> Option<QuotaReport> {
    (!pools.is_empty() || tier.is_some()).then_some(QuotaReport {
        source,
        received_at: now,
        tier,
        pools,
    })
}

/// A limit's id as Codex normalizes it: trimmed, lowercase, `-` as `_`.
fn limit_id(name: &str) -> String {
    name.trim().to_ascii_lowercase().replace('-', "_")
}

/// One limit as a pool of its windows, or `None` when it reported neither.
fn limit_pool(
    id: String,
    label: Option<String>,
    primary: Option<Window>,
    secondary: Option<Window>,
) -> Option<QuotaPool> {
    let meters: Vec<QuotaMeter> = [("primary", primary), ("secondary", secondary)]
        .into_iter()
        .filter_map(|(meter_id, window)| window.map(|w| window_meter(meter_id, w)))
        .collect();
    if meters.is_empty() {
        return None;
    }
    let exhausted = meters
        .iter()
        .any(|m| m.used_pct.is_some_and(|pct| pct >= EXHAUSTED_PCT));
    Some(QuotaPool {
        id,
        label,
        description: None,
        url: None,
        state: Some(if exhausted {
            QuotaPoolState::Exhausted
        } else {
            QuotaPoolState::Available
        }),
        meters,
    })
}

/// A window as a meter: its share used, its length in seconds (labelled by it,
/// `5h` or `7d`), and its reset time. A zero or negative length or reset time
/// is no figure.
fn window_meter(id: &str, window: Window) -> QuotaMeter {
    let window_minutes = window
        .window_minutes
        .and_then(|m| u64::try_from(m).ok())
        .filter(|m| *m > 0);
    QuotaMeter {
        id: id.to_string(),
        label: window_minutes.map(window_label),
        used_pct: Some(window.used_percent),
        window_secs: window_minutes.and_then(|m| m.checked_mul(60)),
        resets_at: window
            .reset_at
            .and_then(|r| u64::try_from(r).ok())
            .filter(|r| *r > 0),
        ..QuotaMeter::default()
    }
}

/// A window's length as a short label: whole days as `7d`, whole hours as
/// `5h`, anything else in minutes.
fn window_label(minutes: u64) -> String {
    const MINUTES_PER_HOUR: u64 = 60;
    const MINUTES_PER_DAY: u64 = 24 * MINUTES_PER_HOUR;
    if minutes.is_multiple_of(MINUTES_PER_DAY) {
        format!("{}d", minutes / MINUTES_PER_DAY)
    } else if minutes.is_multiple_of(MINUTES_PER_HOUR) {
        format!("{}h", minutes / MINUTES_PER_HOUR)
    } else {
        format!("{minutes}m")
    }
}

/// The account's credits as a pool: available while it has credits or they are
/// unlimited, unavailable otherwise (a plan without credits is not one that
/// ran out of them), with the balance as a meter when one was sent.
fn credits_pool(has_credits: bool, unlimited: bool, balance: Option<&str>) -> Option<QuotaPool> {
    let meters = balance
        .and_then(|b| b.trim().parse::<f64>().ok())
        .filter(|b| b.is_finite())
        .map(|remaining| QuotaMeter {
            id: "balance".to_string(),
            remaining: Some(remaining),
            unit: Some("credits".to_string()),
            ..QuotaMeter::default()
        })
        .into_iter()
        .collect();
    Some(QuotaPool {
        id: CREDITS_POOL_ID.to_string(),
        label: None,
        description: unlimited.then(|| "unlimited".to_string()),
        url: None,
        state: Some(if has_credits || unlimited {
            QuotaPoolState::Available
        } else {
            QuotaPoolState::Unavailable
        }),
        meters,
    })
}

/// One family's window from its headers. As in Codex, a window needs its
/// `-used-percent`, and one at `0` with no length and no reset time is no
/// window at all (the server's placeholder for a limit it does not apply).
fn header_window(headers: &HeaderMap, prefix: &str, which: &str) -> Option<Window> {
    let header = |field: &str| header_str(headers, &format!("{prefix}-{which}-{field}"));
    let used_percent = header("used-percent")?
        .parse::<f64>()
        .ok()
        .filter(|p| p.is_finite())?;
    let window_minutes = header("window-minutes").and_then(|v| v.parse::<i64>().ok());
    let reset_at = header("reset-at").and_then(|v| v.parse::<i64>().ok());
    let has_data =
        used_percent != 0.0 || window_minutes.is_some_and(|m| m != 0) || reset_at.is_some();
    has_data.then_some(Window {
        used_percent,
        window_minutes,
        reset_at,
    })
}

/// One window of a stream event; `used_percent` is required, as in Codex.
fn event_window(window: &Value) -> Option<Window> {
    Some(Window {
        used_percent: window
            .get("used_percent")?
            .as_f64()
            .filter(|p| p.is_finite())?,
        window_minutes: window.get("window_minutes").and_then(Value::as_i64),
        reset_at: window.get("reset_at").and_then(Value::as_i64),
    })
}

/// The credits headers, which need both flags to say anything.
fn header_credits(headers: &HeaderMap) -> Option<QuotaPool> {
    let flag = |name: &str| match header_str(headers, name)? {
        v if v.eq_ignore_ascii_case("true") || v == "1" => Some(true),
        v if v.eq_ignore_ascii_case("false") || v == "0" => Some(false),
        _ => None,
    };
    credits_pool(
        flag("x-codex-credits-has-credits")?,
        flag("x-codex-credits-unlimited")?,
        header_str(headers, "x-codex-credits-balance"),
    )
}

/// One header's value, trimmed. The HTTP stack lowercases header names, so the
/// lowercase names here match whatever case the server sent.
fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: u64 = 1_800_000_000;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, value.parse().expect("a valid header value"));
        }
        map
    }

    #[test]
    fn the_default_family_becomes_one_pool_with_a_meter_per_window() {
        let report = codex_quota_from_headers(
            &headers(&[
                ("x-codex-primary-used-percent", "12.5"),
                ("x-codex-primary-window-minutes", "300"),
                ("x-codex-primary-reset-at", "1800003600"),
                ("x-codex-secondary-used-percent", "40"),
                ("x-codex-secondary-window-minutes", "10080"),
                ("x-codex-secondary-reset-at", "1800500000"),
                ("x-codex-limit-name", "GPT-5.5"),
            ]),
            NOW,
        )
        .expect("the headers report a limit");

        assert_eq!(report.source, UsageSource::ResponseHeaders);
        assert_eq!(report.received_at, NOW);
        assert_eq!(report.tier, None, "headers name no plan");
        assert_eq!(report.pools.len(), 1);
        let pool = &report.pools[0];
        assert_eq!(pool.id, "codex");
        assert_eq!(pool.label.as_deref(), Some("GPT-5.5"));
        assert_eq!(pool.state, Some(QuotaPoolState::Available));
        assert_eq!(
            pool.meters,
            [
                QuotaMeter {
                    id: "primary".into(),
                    label: Some("5h".into()),
                    used_pct: Some(12.5),
                    window_secs: Some(18_000),
                    resets_at: Some(1_800_003_600),
                    ..QuotaMeter::default()
                },
                QuotaMeter {
                    id: "secondary".into(),
                    label: Some("7d".into()),
                    used_pct: Some(40.0),
                    window_secs: Some(604_800),
                    resets_at: Some(1_800_500_000),
                    ..QuotaMeter::default()
                },
            ]
        );
    }

    #[test]
    fn every_limit_family_on_the_headers_becomes_its_own_pool() {
        let report = codex_quota_from_headers(
            &headers(&[
                ("x-codex-primary-used-percent", "10"),
                ("x-codex-bengalfox-primary-used-percent", "80"),
                ("x-codex-bengalfox-primary-window-minutes", "45"),
                ("x-codex-bengalfox-limit-name", "gpt-5.2-codex-sonic"),
                ("x-codex-other-primary-used-percent", "100"),
            ]),
            NOW,
        )
        .expect("the headers report limits");

        let ids: Vec<&str> = report.pools.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            ["codex", "codex_bengalfox", "codex_other"],
            "the default family first, then the rest by id"
        );
        let sonic = &report.pools[1];
        assert_eq!(sonic.label.as_deref(), Some("gpt-5.2-codex-sonic"));
        assert_eq!(sonic.meters[0].used_pct, Some(80.0));
        assert_eq!(sonic.meters[0].label.as_deref(), Some("45m"));
        assert_eq!(sonic.meters[0].window_secs, Some(2_700));
        assert_eq!(
            report.pools[2].state,
            Some(QuotaPoolState::Exhausted),
            "a window used up exhausts its pool"
        );
    }

    #[test]
    fn a_zero_or_absent_window_is_no_meter_and_a_family_without_one_is_no_pool() {
        let report = codex_quota_from_headers(
            &headers(&[
                // A placeholder window: nothing used, no length, no reset.
                ("x-codex-primary-used-percent", "0"),
                ("x-codex-primary-window-minutes", "0"),
                // Zero used but a real window: kept.
                ("x-codex-secondary-used-percent", "0"),
                ("x-codex-secondary-window-minutes", "10080"),
                // A family whose only window is a placeholder.
                ("x-codex-idle-primary-used-percent", "0"),
                // A malformed share: no window.
                ("x-codex-broken-primary-used-percent", "lots"),
                ("x-codex-broken-primary-window-minutes", "300"),
            ]),
            NOW,
        )
        .expect("the secondary window is reported");

        assert_eq!(report.pools.len(), 1, "{:?}", report.pools);
        let meters = &report.pools[0].meters;
        assert_eq!(meters.len(), 1);
        assert_eq!(meters[0].id, "secondary");
        assert_eq!(meters[0].used_pct, Some(0.0));
        assert_eq!(meters[0].resets_at, None, "absent reset is no figure");

        assert_eq!(
            codex_quota_from_headers(&headers(&[("content-type", "text/event-stream")]), NOW),
            None,
            "a response with no quota headers reports nothing"
        );
    }

    #[test]
    fn credits_become_a_balance_meter_and_a_plan_without_them_is_unavailable() {
        let report = codex_quota_from_headers(
            &headers(&[
                ("x-codex-credits-has-credits", "true"),
                ("x-codex-credits-unlimited", "false"),
                ("x-codex-credits-balance", " 42.5 "),
            ]),
            NOW,
        )
        .expect("credits alone are a report");
        assert_eq!(
            report.pools,
            [QuotaPool {
                id: "credits".into(),
                label: None,
                description: None,
                url: None,
                state: Some(QuotaPoolState::Available),
                meters: vec![QuotaMeter {
                    id: "balance".into(),
                    remaining: Some(42.5),
                    unit: Some("credits".into()),
                    ..QuotaMeter::default()
                }],
            }]
        );

        let none = codex_quota_from_headers(
            &headers(&[
                ("x-codex-credits-has-credits", "0"),
                ("x-codex-credits-unlimited", "0"),
            ]),
            NOW,
        )
        .expect("the flags are a report");
        assert_eq!(none.pools[0].state, Some(QuotaPoolState::Unavailable));
        assert!(none.pools[0].meters.is_empty(), "no balance was sent");

        let unlimited = codex_quota_from_headers(
            &headers(&[
                ("x-codex-credits-has-credits", "false"),
                ("x-codex-credits-unlimited", "true"),
            ]),
            NOW,
        )
        .expect("the flags are a report");
        assert_eq!(unlimited.pools[0].state, Some(QuotaPoolState::Available));
        assert_eq!(unlimited.pools[0].description.as_deref(), Some("unlimited"));

        assert_eq!(
            codex_quota_from_headers(&headers(&[("x-codex-credits-balance", "5")]), NOW),
            None,
            "a balance without both flags is not a credits report"
        );
    }

    #[test]
    fn the_rate_limits_event_reports_its_limit_its_credits_and_the_plan() {
        let report = codex_quota_from_event(
            &json!({
                "type": "codex.rate_limits",
                "plan_type": "plus",
                "metered_limit_name": "codex-other",
                "rate_limits": {
                    "primary": {"used_percent": 55.0, "window_minutes": 300, "reset_at": 1_800_001_000},
                    "secondary": null
                },
                "credits": {"has_credits": true, "unlimited": false, "balance": "3"}
            }),
            NOW,
        )
        .expect("a rate-limits event");

        assert_eq!(report.source, UsageSource::StreamEvent);
        assert_eq!(report.tier.as_deref(), Some("plus"));
        let ids: Vec<&str> = report.pools.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["codex_other", "credits"]);
        assert_eq!(report.pools[0].meters.len(), 1, "a null window is absent");
        assert_eq!(report.pools[0].meters[0].used_pct, Some(55.0));
        assert_eq!(report.pools[0].meters[0].resets_at, Some(1_800_001_000));
        assert_eq!(report.pools[1].meters[0].remaining, Some(3.0));

        let unnamed = codex_quota_from_event(
            &json!({"type": "codex.rate_limits", "rate_limits": {"primary": {"used_percent": 1.0}}}),
            NOW,
        )
        .expect("a rate-limits event");
        assert_eq!(
            unnamed.pools[0].id, "codex",
            "an unnamed limit is the default"
        );

        assert_eq!(
            codex_quota_from_event(&json!({"type": "response.completed"}), NOW),
            None
        );
    }
}
