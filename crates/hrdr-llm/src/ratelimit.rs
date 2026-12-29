//! Provider-reported rate limits, read off a successful response's headers.
//!
//! Anthropic is the one backend that reports API rate limits on the response
//! itself: four buckets (`requests`, `tokens`, `input-tokens`, `output-tokens`),
//! each sent as a `-limit` / `-remaining` / `-reset` header triple. The other
//! endpoints hrdr speaks leave [`Client::rate_limits`] at `None`:
//! OpenAI-compatible chat completions report per-call usage only, and the
//! Codex Responses API reports a subscription's plan windows instead, which
//! `codex_quota` reads into [`Client::quota_report`].
//!
//! Nothing here can fail: a header that is missing, partial or malformed drops
//! its bucket (or just its reset time) rather than erroring a response that
//! otherwise succeeded. Quota is a display figure, and must never be the reason
//! a turn fails.
//!
//! [`Client::rate_limits`]: crate::Client::rate_limits
//! [`Client::quota_report`]: crate::Client::quota_report

use reqwest::header::HeaderMap;
use serde::{
    Deserialize,
    Serialize,
};

/// One rate-limit bucket, as the provider reported it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct RateLimitBucket {
    /// Requests or tokens the window allows.
    #[serde(default)]
    pub limit: u64,
    /// What is left of it.
    #[serde(default)]
    pub remaining: u64,
    /// Seconds until the window resets, as the response reported it. `None`
    /// when the provider sent no reset time or sent one that does not parse.
    #[serde(default)]
    pub reset_in_seconds: Option<u64>,
}

/// The rate-limit buckets the provider reported on its last response.
///
/// One field per window Anthropic reports. `None` on a field (and `None` for
/// the whole value) means the provider said nothing about that window — which
/// is not the same as the window being exhausted, and must never render as if
/// it were.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct RateLimits {
    #[serde(default)]
    pub requests: Option<RateLimitBucket>,
    #[serde(default)]
    pub tokens: Option<RateLimitBucket>,
    #[serde(default)]
    pub input_tokens: Option<RateLimitBucket>,
    #[serde(default)]
    pub output_tokens: Option<RateLimitBucket>,
}

impl RateLimits {
    /// Read Anthropic's `anthropic-ratelimit-*` buckets off a response's
    /// headers, with an empty set reported as `None`.
    pub fn from_headers(headers: &HeaderMap) -> Option<Self> {
        Self::from_headers_at(headers, crate::client::now_unix())
    }

    /// Whether the provider reported no bucket at all.
    pub fn is_empty(&self) -> bool {
        self.requests.is_none()
            && self.tokens.is_none()
            && self.input_tokens.is_none()
            && self.output_tokens.is_none()
    }

    /// [`Self::from_headers`] with the clock supplied, so a reset time can be
    /// asserted without one.
    fn from_headers_at(headers: &HeaderMap, now: u64) -> Option<Self> {
        let limits = Self {
            requests: bucket(headers, "requests", now),
            tokens: bucket(headers, "tokens", now),
            input_tokens: bucket(headers, "input-tokens", now),
            output_tokens: bucket(headers, "output-tokens", now),
        };
        (!limits.is_empty()).then_some(limits)
    }
}

/// One bucket from its `anthropic-ratelimit-<name>-{limit,remaining,reset}`
/// header triple.
///
/// `limit` and `remaining` must both parse: a bucket missing either has no
/// fraction to show, so it is absent rather than half-known. An unparseable
/// `reset` costs only the reset time — the fraction is still worth reporting.
fn bucket(headers: &HeaderMap, name: &str, now: u64) -> Option<RateLimitBucket> {
    let header =
        |suffix: &str| header_str(headers, &format!("anthropic-ratelimit-{name}-{suffix}"));
    let limit = header("limit")?.parse().ok()?;
    let remaining = header("remaining")?.parse().ok()?;
    let reset_in_seconds = header("reset").and_then(|raw| reset_in_seconds(raw, now));
    Some(RateLimitBucket {
        limit,
        remaining,
        reset_in_seconds,
    })
}

/// One header's value, trimmed.
///
/// HTTP header names are case-insensitive, and this crate's HTTP stack
/// lowercases them at parse time, so the lowercase names above find Anthropic's
/// headers whatever case a proxy re-sent them in.
fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim)
}

/// A reset header as seconds from `now`: either a bare delta (`120`) or an
/// RFC 3339 timestamp (`2025-12-12T06:00:00Z`), which is what Anthropic sends.
/// An elapsed window, an unparseable value, or no wait at all (`0`) is `None` —
/// there is no reset left to show.
pub(crate) fn reset_in_seconds(raw: &str, now: u64) -> Option<u64> {
    if let Ok(secs) = raw.parse::<u64>() {
        return (secs > 0).then_some(secs);
    }
    rfc3339_unix(raw)?.checked_sub(now).filter(|secs| *secs > 0)
}

/// The Unix time an RFC 3339 timestamp names, truncated to whole seconds.
///
/// Hand-rolled because this crate carries no date library; the civil-date
/// arithmetic is Howard Hinnant's, the same algorithm the `Retry-After` parser
/// in `client/retry_after.rs` uses. Accepts the RFC 3339 variants a provider
/// may send: lowercase `t`/`z`, a fractional second, and a `±HH:MM` offset
/// instead of `Z`.
///
/// The day is not range-checked against the month's length, so `2025-02-31`
/// decodes as if February had 31 days rather than being rejected. The input is
/// provider-only and nothing breaks: at worst a reset countdown is off by a few
/// days, where refusing to parse would drop a real one.
pub(crate) fn rfc3339_unix(raw: &str) -> Option<u64> {
    let (date, rest) = raw.split_once(['T', 't'])?;
    let mut date_parts = date.split('-');
    let year: i32 = date_parts.next()?.parse().ok()?;
    let month: u64 = date_parts.next()?.parse().ok()?;
    let day: u64 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() {
        return None;
    }

    // The zone: `Z`/`z` is UTC, `±HH:MM` is an offset from it.
    let (time, offset_secs) = match rest.rfind(['+', '-']) {
        Some(idx) => {
            let (time, zone) = rest.split_at(idx);
            let (sign, hhmm) = zone.split_at(1);
            let (hours, minutes) = hhmm.split_once(':')?;
            // Bounded before the arithmetic: RFC 3339 caps an offset at `±23:59`,
            // and a hostile `+9223372036854775807:00` would otherwise overflow
            // the multiply — a panic in a debug build, for a header that only
            // costs a countdown.
            let hours = hours.parse::<i64>().ok()?;
            let minutes = minutes.parse::<i64>().ok()?;
            if !(0..=23).contains(&hours) || !(0..=59).contains(&minutes) {
                return None;
            }
            let secs = hours * 3600 + minutes * 60;
            (time, if sign == "-" { -secs } else { secs })
        }
        None => (rest.strip_suffix(['Z', 'z'])?, 0),
    };

    // `HH:MM:SS`, with an optional fractional second that truncates: the figure
    // is a whole number of seconds from now.
    let mut time_parts = time.split(':');
    let hour: u64 = time_parts.next()?.parse().ok()?;
    let minute: u64 = time_parts.next()?.parse().ok()?;
    let second: u64 = time_parts.next()?.split('.').next()?.parse().ok()?;
    if time_parts.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return None;
    }

    let days = u64::try_from(crate::client::days_from_civil(year, month, day)?).ok()?;
    let local = days * 86400 + hour * 3600 + minute * 60 + second;
    // `+HH:MM` means the timestamp's clock reads that far ahead of UTC.
    u64::try_from(i64::try_from(local).ok()? - offset_secs).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{
        HeaderName,
        HeaderValue,
    };

    /// A `now` fixed for every reset assertion: 2025-12-12T05:00:00Z.
    const NOW: u64 = 1_765_515_600;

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

    /// Every bucket Anthropic reports, with its reset converted to seconds from
    /// `now`.
    #[test]
    fn every_reported_bucket_parses() {
        let limits = RateLimits::from_headers_at(
            &headers(&[
                ("anthropic-ratelimit-requests-limit", "50"),
                ("anthropic-ratelimit-requests-remaining", "49"),
                ("anthropic-ratelimit-requests-reset", "2025-12-12T05:00:30Z"),
                ("anthropic-ratelimit-tokens-limit", "30000"),
                ("anthropic-ratelimit-tokens-remaining", "12000"),
                ("anthropic-ratelimit-tokens-reset", "2025-12-12T06:00:00Z"),
                ("anthropic-ratelimit-input-tokens-limit", "20000"),
                ("anthropic-ratelimit-input-tokens-remaining", "0"),
                (
                    "anthropic-ratelimit-input-tokens-reset",
                    "2025-12-12T05:01:00Z",
                ),
                ("anthropic-ratelimit-output-tokens-limit", "8000"),
                ("anthropic-ratelimit-output-tokens-remaining", "8000"),
            ]),
            NOW,
        )
        .expect("four buckets were reported");

        assert_eq!(
            limits.requests,
            Some(RateLimitBucket {
                limit: 50,
                remaining: 49,
                reset_in_seconds: Some(30),
            })
        );
        assert_eq!(
            limits.tokens,
            Some(RateLimitBucket {
                limit: 30_000,
                remaining: 12_000,
                reset_in_seconds: Some(3_600),
            })
        );
        assert_eq!(
            limits.input_tokens,
            Some(RateLimitBucket {
                limit: 20_000,
                remaining: 0,
                reset_in_seconds: Some(60),
            })
        );
        // No reset header: the bucket is still known, the wait is not.
        assert_eq!(
            limits.output_tokens,
            Some(RateLimitBucket {
                limit: 8_000,
                remaining: 8_000,
                reset_in_seconds: None,
            })
        );
        assert!(!limits.is_empty());
    }

    /// A provider that reports one window must not invent the other three.
    #[test]
    fn a_partial_report_leaves_the_missing_buckets_absent() {
        let limits = RateLimits::from_headers_at(
            &headers(&[
                ("anthropic-ratelimit-input-tokens-limit", "20000"),
                ("anthropic-ratelimit-input-tokens-remaining", "15000"),
            ]),
            NOW,
        )
        .expect("one bucket was reported");

        assert_eq!(
            limits.input_tokens,
            Some(RateLimitBucket {
                limit: 20_000,
                remaining: 15_000,
                reset_in_seconds: None,
            })
        );
        assert_eq!(limits.requests, None);
        assert_eq!(limits.tokens, None);
        assert_eq!(limits.output_tokens, None);
    }

    /// A bucket needs both halves: a limit with no remaining, a remaining with
    /// no limit, or a value that is not a number leaves the bucket absent
    /// rather than half-known.
    #[test]
    fn an_incomplete_or_malformed_bucket_is_absent() {
        let limits = RateLimits::from_headers_at(
            &headers(&[
                ("anthropic-ratelimit-requests-limit", "50"),
                ("anthropic-ratelimit-tokens-limit", "30000"),
                ("anthropic-ratelimit-tokens-remaining", "lots"),
                ("anthropic-ratelimit-input-tokens-remaining", "10"),
                ("anthropic-ratelimit-output-tokens-limit", "8000"),
                ("anthropic-ratelimit-output-tokens-remaining", "8000"),
            ]),
            NOW,
        )
        .expect("output-tokens was reported in full");

        assert_eq!(limits.requests, None, "a limit alone is not a bucket");
        assert_eq!(limits.tokens, None, "an unparseable remaining is skipped");
        assert_eq!(limits.input_tokens, None, "a remaining alone is not one");
        assert!(limits.output_tokens.is_some());
    }

    /// A reset header that does not parse costs the reset time and nothing
    /// else: the fraction is the figure the status line exists to show.
    #[test]
    fn a_malformed_reset_keeps_the_bucket() {
        let limits = RateLimits::from_headers_at(
            &headers(&[
                ("anthropic-ratelimit-requests-limit", "50"),
                ("anthropic-ratelimit-requests-remaining", "25"),
                ("anthropic-ratelimit-requests-reset", "soon"),
                ("anthropic-ratelimit-tokens-limit", "30000"),
                ("anthropic-ratelimit-tokens-remaining", "30000"),
                ("anthropic-ratelimit-tokens-reset", "2025-12-12T04:00:00Z"),
            ]),
            NOW,
        )
        .expect("two buckets were reported");

        assert_eq!(
            limits.requests,
            Some(RateLimitBucket {
                limit: 50,
                remaining: 25,
                reset_in_seconds: None,
            })
        );
        assert_eq!(
            limits.tokens.and_then(|bucket| bucket.reset_in_seconds),
            None,
            "a window that already reset has no wait left to show"
        );
    }

    /// No headers at all means the provider reported no quota — `None`, not an
    /// empty set of exhausted buckets.
    #[test]
    fn no_headers_reports_no_limits() {
        assert_eq!(RateLimits::from_headers_at(&headers(&[]), NOW), None);
        // Unrelated headers are not a report either.
        assert_eq!(
            RateLimits::from_headers_at(
                &headers(&[
                    ("retry-after", "30"),
                    ("anthropic-ratelimit-requests-limit", "50"),
                ]),
                NOW
            ),
            None,
            "a limit with no remaining is not a bucket, so this is no report"
        );
    }

    /// The reset conversion, against timestamps whose Unix time is known.
    #[test]
    fn a_reset_header_becomes_seconds_from_now() {
        assert_eq!(rfc3339_unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(rfc3339_unix("2025-12-12T05:00:00Z"), Some(NOW));
        assert_eq!(reset_in_seconds("2025-12-12T06:00:00Z", NOW), Some(3_600));
        assert_eq!(
            reset_in_seconds("2025-12-12T06:00:00.500Z", NOW),
            Some(3_600),
            "fractional seconds truncate"
        );
        assert_eq!(
            reset_in_seconds("2025-12-12t06:00:00z", NOW),
            Some(3_600),
            "RFC 3339 allows lowercase t and z"
        );
        assert_eq!(
            reset_in_seconds("2025-12-12T07:00:00+01:00", NOW),
            Some(3_600),
            "an offset names the same instant"
        );
        assert_eq!(
            reset_in_seconds("2025-12-12T04:30:00-01:00", NOW),
            Some(1_800),
            "a negative offset shifts the instant the other way"
        );
    }

    /// A malformed or elapsed reset is `None`, never a bogus wait.
    #[test]
    fn a_reset_that_does_not_parse_or_has_passed_is_none() {
        for raw in [
            "soon",
            "2025-12-12T05:00:00Z",
            "2025-12-12T01:00:00Z",
            "2025-12-12",
            "2025-13-12T06:00:00Z",
            "2025-12-12T24:00:00Z",
            "2025-12-12T06:00:00",
            "",
            // An offset past RFC 3339's `±23:59` cap: the hours multiply would
            // overflow an `i64` before they were bounded.
            "2025-12-12T06:00:00+9223372036854775807:00",
            "2025-12-12T06:00:00-9223372036854775807:00",
            "2025-12-12T06:00:00+99:00",
        ] {
            assert_eq!(reset_in_seconds(raw, NOW), None, "{raw:?}");
        }
        // A bare number is tolerated as delta-seconds, but zero is no wait.
        assert_eq!(reset_in_seconds("120", NOW), Some(120));
        assert_eq!(reset_in_seconds("0", NOW), None);
    }
}
