//! OpenCode Go's usage limits, read off the 429 it refuses a call with into a
//! provider-neutral [`QuotaReport`].
//!
//! Go also has a usage route (`GET /zen/go/v1/usage`), which hrdr does not read
//! (see `docs/usage.md`); the refusal is read because it arrives with the call
//! it refuses, whatever else is known. The body it carries is
//!
//! ```json
//! {"type": "error",
//!  "error": {"type": "GoUsageLimitError", "message": "…"},
//!  "metadata": {"workspace": "wrk_…", "limitName": "5 hour"}}
//! ```
//!
//! with the seconds until the limit resets in `Retry-After`. That is what the
//! gateway's handler sent when it was public
//! (`packages/console/app/src/routes/zen/util/handler.ts` in
//! `anomalyco/opencode` at `1573a7b608`, naming the limits `5 hour`, `weekly`
//! and `monthly`), and the same body is pinned by that repo's current client
//! test, `packages/core/test/session-error.test.ts` at `5806817af7`.
//!
//! The named limit becomes one exhausted pool with one meter, at 100% used and
//! `exceeded`, resetting when the `Retry-After` says. Nothing else is read: the
//! refusal names one limit and nothing about the others.

use serde_json::Value;

use crate::quota::{
    QuotaMeter,
    QuotaMeterStatus,
    QuotaPool,
    QuotaPoolState,
    QuotaReport,
    UsageSource,
};

/// The `error.type` OpenCode's gateway sends when a Go usage limit is spent.
const GO_USAGE_LIMIT_ERROR: &str = "GoUsageLimitError";

/// The share used a spent limit reads as.
const EXHAUSTED_PCT: f64 = 100.0;

/// The limit a Go refusal body names, as a report holding it exhausted until
/// `resets_at` (Unix seconds, from the response's `Retry-After`), or `None`
/// when the body is anything but a `GoUsageLimitError` naming its limit.
pub(crate) fn go_quota_from_refusal(
    body: &str,
    resets_at: Option<u64>,
    now: u64,
) -> Option<QuotaReport> {
    let body: Value = serde_json::from_str(body).ok()?;
    if body.pointer("/error/type").and_then(Value::as_str) != Some(GO_USAGE_LIMIT_ERROR) {
        return None;
    }
    let name = body
        .pointer("/metadata/limitName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())?;
    let id = limit_id(name);
    if id.is_empty() {
        return None;
    }
    Some(QuotaReport {
        source: UsageSource::TooManyRequests,
        received_at: now,
        tier: None,
        pools: vec![QuotaPool {
            id: id.clone(),
            label: Some(name.to_string()),
            description: None,
            url: None,
            state: Some(QuotaPoolState::Exhausted),
            meters: vec![QuotaMeter {
                id,
                label: Some(name.to_string()),
                used_pct: Some(EXHAUSTED_PCT),
                resets_at,
                status: Some(QuotaMeterStatus::Exceeded),
                ..QuotaMeter::default()
            }],
        }],
    })
}

/// The turn-ending message for a refusal of `report`'s limit: its name and,
/// when the `Retry-After` gave one, how long until it resets from `now` — the
/// real wait, where the retry delay a 429 normally reports is clamped — then
/// OpenCode's own `error.message` from `body`, which can say what else to do
/// (turn on Extra Usage, switch to a free model).
pub(crate) fn go_limit_message(report: &QuotaReport, body: &str, now: u64) -> String {
    let pool = report.pools.first();
    let name = pool.map_or("usage", QuotaPool::display_label);
    let resets_at = pool
        .and_then(|p| p.meters.first())
        .and_then(|m| m.resets_at);
    let mut message = match resets_at {
        Some(at) => format!(
            "OpenCode Go {name} usage limit spent; resets in {}",
            format_wait(at.saturating_sub(now))
        ),
        None => format!("OpenCode Go {name} usage limit spent"),
    };
    let server = serde_json::from_str::<Value>(body).ok().and_then(|body| {
        body.pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_string)
    });
    if let Some(server) = server {
        message.push_str(" — ");
        message.push_str(&server);
    }
    message
}

/// A wait in its two largest units (`4h 12m`, `3d 2h`, `45s`).
fn format_wait(secs: u64) -> String {
    const UNITS: [(u64, &str); 4] = [(86_400, "d"), (3_600, "h"), (60, "m"), (1, "s")];
    let mut rest = secs;
    let parts: Vec<String> = UNITS
        .iter()
        .filter_map(|&(size, unit)| {
            let n = rest / size;
            rest %= size;
            (n > 0).then(|| format!("{n}{unit}"))
        })
        .take(2)
        .collect();
    if parts.is_empty() {
        "0s".to_string()
    } else {
        parts.join(" ")
    }
}

/// A limit name as an id: lowercased, every run of other characters one `_`
/// (`5 hour` is `5_hour`), so it can key the status line's quota map.
fn limit_id(name: &str) -> String {
    name.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The refusal OpenCode's own tests pin, `limitName` swapped per case.
    fn refusal(limit_name: &str) -> String {
        serde_json::json!({
            "type": "error",
            "error": {"type": "GoUsageLimitError", "message": "Go usage limit exceeded"},
            "metadata": {"workspace": "wrk_go_limit", "limitName": limit_name},
        })
        .to_string()
    }

    #[test]
    fn a_go_usage_limit_refusal_is_the_named_limit_exhausted_until_its_reset() {
        let report = go_quota_from_refusal(&refusal("5 hour"), Some(1_120), 1_000)
            .expect("a Go refusal names its limit");

        assert_eq!(report.source, UsageSource::TooManyRequests);
        assert_eq!(report.received_at, 1_000);
        assert_eq!(report.tier, None);
        assert_eq!(report.pools.len(), 1);
        let pool = &report.pools[0];
        assert_eq!(pool.id, "5_hour");
        assert_eq!(pool.display_label(), "5 hour");
        assert_eq!(pool.state, Some(QuotaPoolState::Exhausted));
        assert_eq!(pool.meters.len(), 1);
        let meter = &pool.meters[0];
        assert_eq!(meter.id, "5_hour");
        assert_eq!(meter.display_label(), "5 hour");
        assert_eq!(meter.percent_used(), Some(100.0));
        assert_eq!(meter.status, Some(QuotaMeterStatus::Exceeded));
        assert_eq!(meter.resets_at, Some(1_120));
    }

    #[test]
    fn the_refusal_message_names_the_limit_and_the_real_wait() {
        let at = |resets_at| go_quota_from_refusal(&refusal("5 hour"), resets_at, 0).unwrap();
        // A body with no message of its own, so only hrdr's words show.
        let bare = r#"{"error": {"type": "GoUsageLimitError"}}"#;
        assert_eq!(
            go_limit_message(&at(Some(4 * 3_600 + 12 * 60 + 5)), bare, 0),
            "OpenCode Go 5 hour usage limit spent; resets in 4h 12m"
        );
        assert_eq!(
            go_limit_message(&at(Some(3 * 86_400 + 7_200)), bare, 0),
            "OpenCode Go 5 hour usage limit spent; resets in 3d 2h"
        );
        assert_eq!(
            go_limit_message(&at(Some(45)), bare, 0),
            "OpenCode Go 5 hour usage limit spent; resets in 45s"
        );
        assert_eq!(
            go_limit_message(&at(None), bare, 0),
            "OpenCode Go 5 hour usage limit spent"
        );
    }

    #[test]
    fn the_refusal_message_ends_with_opencodes_own_words() {
        let body = serde_json::json!({
            "type": "error",
            "error": {
                "type": "GoUsageLimitError",
                "message": "  Turn on Extra Usage on the Go page to keep going.  ",
            },
            "metadata": {"limitName": "weekly"},
        })
        .to_string();
        let report = go_quota_from_refusal(&body, Some(7_200), 0).unwrap();
        assert_eq!(
            go_limit_message(&report, &body, 0),
            "OpenCode Go weekly usage limit spent; resets in 2h — Turn on Extra Usage on \
             the Go page to keep going."
        );
    }

    #[test]
    fn each_limit_opencode_names_is_its_own_pool() {
        for (name, id) in [
            ("5 hour", "5_hour"),
            ("weekly", "weekly"),
            ("monthly", "monthly"),
        ] {
            let report = go_quota_from_refusal(&refusal(name), None, 0)
                .unwrap_or_else(|| panic!("{name} is a Go limit"));
            assert_eq!(report.pools[0].id, id);
            assert_eq!(report.pools[0].meters[0].resets_at, None, "no Retry-After");
        }
    }

    #[test]
    fn any_other_refusal_names_no_limit() {
        for body in [
            // An ordinary rate limit from the same gateway.
            serde_json::json!({
                "type": "error",
                "error": {"type": "RateLimitError", "message": "Rate limit exceeded"},
                "metadata": {},
            })
            .to_string(),
            // OpenCode Zen's own spent caps.
            serde_json::json!({
                "type": "error",
                "error": {"type": "FreeUsageLimitError", "message": "limit"},
                "metadata": {"limitName": "5 hour"},
            })
            .to_string(),
            // A Go refusal that names no limit, or an empty one.
            serde_json::json!({"error": {"type": "GoUsageLimitError"}, "metadata": {}}).to_string(),
            refusal("  "),
            refusal("—"),
            // Not JSON at all.
            "Too Many Requests".to_string(),
        ] {
            assert_eq!(go_quota_from_refusal(&body, Some(1), 0), None, "{body}");
        }
    }
}
