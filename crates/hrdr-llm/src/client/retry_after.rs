//! `Retry-After` parsing, and the clock and calendar arithmetic behind it.

#[cfg(doc)]
use std::time::Duration;

/// Parse a `Retry-After` header into a [`Duration`], clamped to
/// [`MAX_BACKOFF`](crate::MAX_BACKOFF) — the same ceiling the computed backoff
/// obeys, so no server can park a turn for longer than our own worst wait.
/// Accepts both delta-seconds (RFC 7231 §7.1.3) and IMF-fixdate formats.
pub(crate) fn retry_after_from_headers(
    headers: &reqwest::header::HeaderMap,
) -> Option<std::time::Duration> {
    let now = now_unix();
    let at = retry_after_unix(headers, now)?;
    Some(std::time::Duration::from_secs(
        (at - now).min(crate::MAX_BACKOFF.as_secs()),
    ))
}

/// The Unix second a `Retry-After` header names, unclamped: `now` plus its
/// delta-seconds, or its IMF-fixdate. `None` when it is absent, unparsable, or
/// not after `now` — the same cases [`retry_after_from_headers`] reads as no
/// delay. Where a refusal's reset time is shown rather than waited for (OpenCode
/// Go's spent limit, which resets hours away), the clamp would be a lie.
pub(crate) fn retry_after_unix(headers: &reqwest::header::HeaderMap, now: u64) -> Option<u64> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())?;
    let trimmed = raw.trim();
    // Delta-seconds: a bare integer.
    if let Ok(secs) = trimmed.parse::<u64>() {
        return (secs > 0).then(|| now.saturating_add(secs));
    }
    // IMF-fixdate: `Sun, 06 Nov 1994 08:49:37 GMT`
    imf_fixdate_unix(trimmed).filter(|&at| at > now)
}

/// Parse an IMF-fixdate per RFC 7231 §7.1.1.1 into a duration-from-now,
/// clamped to 60 s. Returns `None` on parse failure or past dates.
#[cfg(any(test, feature = "fuzzing"))]
pub(super) fn parse_imf_fixdate(raw: &str) -> Option<std::time::Duration> {
    let delay = imf_fixdate_unix(raw)?.saturating_sub(now_unix());
    (delay > 0).then(|| std::time::Duration::from_secs(delay.min(crate::MAX_BACKOFF.as_secs())))
}

/// Parse an IMF-fixdate per RFC 7231 §7.1.1.1 into Unix seconds. Returns
/// `None` on parse failure and for a date before the epoch.
pub(crate) fn imf_fixdate_unix(raw: &str) -> Option<u64> {
    // Format: `wkday "," SP date SP time SP "GMT"`
    // date = day SP month SP year, e.g. `06 Nov 1994`
    // time = hour ":" minute ":" second, e.g. `08:49:37`
    let raw = raw.strip_suffix(" GMT")?;
    // Strip the leading `wkday, ` prefix. The weekday is discarded without
    // validation — `Xyz, 06 Nov …` parses fine. Laxer than RFC 7231 and
    // harmless (the weekday is redundant with the date), but deliberate: know
    // it before "fixing" a test that relies on the laxness.
    let date_time = raw.split_once(", ").map(|(_, rest)| rest).unwrap_or(raw);
    let (date_str, time_str) = date_time.rsplit_once(' ')?;

    let mut date_parts = date_str.split(' ');
    let day: u64 = date_parts.next()?.parse().ok()?;
    let month = parse_month(date_parts.next()?)?;
    let year: i32 = date_parts.next()?.parse().ok()?;

    let mut parts = time_str.split(':');
    let hour: u64 = parts.next()?.parse().ok()?;
    let min: u64 = parts.next()?.parse().ok()?;
    let sec: u64 = parts.next()?.parse().ok()?;

    // RFC 7231 §7.1.1.1 bounds: year is 4 digits (0000-9999), hour 00-23,
    // minute and second 00-59. Enforcing them keeps the arithmetic below
    // overflow-free: a hostile `Retry-After` — a pre-1970 date, a `year` that
    // is `i32::MIN` (where `days_from_civil` would overflow on `year - 1`), an
    // absurd hour — must parse as a failure, never panic a debug build.
    if !(0..=9999).contains(&year) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }

    let days = days_from_civil(year, month, day)?;
    // `days` is negative for pre-1970 dates. Cast to `u64` would wrap to
    // ~2^64 and overflow the ×86400 below — a debug panic on a server-supplied
    // header, or a 2^64-saturated wait otherwise. A pre-epoch date is `None`
    // per the contract above, so refuse it before the multiply.
    let days = u64::try_from(days).ok()?;
    Some(days * 86400 + hour * 3600 + min * 60 + sec)
}

/// The current Unix time in whole seconds, `0` on a clock before the epoch.
///
/// Shared with the rate-limit reset parser (`ratelimit.rs`), so a provider's
/// reset timestamp and a `Retry-After` are both measured against the same clock.
pub(crate) fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Days since Unix epoch (1970-01-01) from a Gregorian year/month/day.
///
/// Shared with the rate-limit reset parser (`ratelimit.rs`), which decodes RFC
/// 3339 timestamps rather than the IMF-fixdate `Retry-After` sends.
pub(crate) fn days_from_civil(year: i32, month: u64, day: u64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Howard Hinnant's algorithm: shift so March is month 1, compute eras.
    let y = if month <= 2 { year - 1 } else { year };
    let m = if month <= 2 { month + 12 } else { month };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = (y - era * 400) as u32;
    let doy = (153 * (m as u32 - 3) + 2) / 5 + day as u32 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let epoch_days = era as i64 * 146097 + doe as i64 - 719468;
    Some(epoch_days)
}

fn parse_month(s: &str) -> Option<u64> {
    match s.to_lowercase().as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

/// Format a retry-after duration as ` (retry-after: Ns)` for embedding in
/// error messages (preserves the text format hrdr-agent's fallback scanner
/// used to rely on).
pub(crate) fn retry_after_suffix_from(d: Option<std::time::Duration>) -> String {
    d.map(|d| format!(" (retry-after: {}s)", d.as_secs()))
        .unwrap_or_default()
}
