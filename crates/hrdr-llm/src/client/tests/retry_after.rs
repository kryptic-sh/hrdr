//! `Retry-After` parsing and the date arithmetic under it.

use super::*;

// ── days_from_civil ──────────────────────────────────────────────────

#[test]
fn days_from_civil_known_dates() {
    // 1970-01-01 = Unix epoch day 0.
    assert_eq!(days_from_civil(1970, 1, 1), Some(0));
    // 1994-11-06 = day 9075 (verified by manual epoch-days arithmetic).
    assert_eq!(days_from_civil(1994, 11, 6), Some(9075));
    // 2023-01-01.
    assert_eq!(days_from_civil(2023, 1, 1), Some(19358));
    // 1969-12-31 = day -1 (before epoch).
    assert_eq!(days_from_civil(1969, 12, 31), Some(-1));
}

#[test]
fn days_from_civil_out_of_range() {
    assert_eq!(days_from_civil(1970, 0, 1), None);
    assert_eq!(days_from_civil(1970, 13, 1), None);
    assert_eq!(days_from_civil(1970, 1, 0), None);
    assert_eq!(days_from_civil(1970, 1, 32), None);
}

// ── Retry-After parsing ──────────────────────────────────────────────

/// A `HeaderMap` carrying one `Retry-After` value — the only input
/// [`retry_after_from_headers`] reads.
fn retry_after_header(value: &str) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::RETRY_AFTER,
        reqwest::header::HeaderValue::from_str(value).expect("valid header value"),
    );
    headers
}

/// Format `epoch_secs` as an RFC 7231 IMF-fixdate, so the date cases below
/// can be stated relative to *now* rather than as a literal that goes stale.
///
/// This is Hinnant's `civil_from_days`, the inverse of [`days_from_civil`]
/// above — which is why `imf_fixdate_helper_is_correct` pins it against the
/// RFC's own worked example first. A wrong helper would hand every case
/// below a date that only *looks* like the one it asked for.
fn imf_fixdate(epoch_secs: u64) -> String {
    const WKDAY: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTH: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];

    let days = (epoch_secs / 86400) as i64;
    let tod = epoch_secs % 86400;

    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!(
        "{wkday}, {d:02} {mon} {year:04} {h:02}:{mi:02}:{s:02} GMT",
        // Day 0 (1970-01-01) was a Thursday, index 4.
        wkday = WKDAY[(days + 4).rem_euclid(7) as usize],
        mon = MONTH[(m - 1) as usize],
        h = tod / 3600,
        mi = (tod % 3600) / 60,
        s = tod % 60,
    )
}

#[test]
fn imf_fixdate_helper_is_correct() {
    assert_eq!(imf_fixdate(0), "Thu, 01 Jan 1970 00:00:00 GMT");
    // RFC 7231 §7.1.1.1's own example date, built from the epoch-day count
    // `days_from_civil_known_dates` already pins.
    assert_eq!(days_from_civil(1994, 11, 6), Some(9075));
    let rfc_example = 9075 * 86400 + 8 * 3600 + 49 * 60 + 37;
    assert_eq!(imf_fixdate(rfc_example), "Sun, 06 Nov 1994 08:49:37 GMT");
    // A leap day, where an off-by-one in the era arithmetic would show.
    let leap = days_from_civil(2024, 2, 29).unwrap() as u64 * 86400 + 23 * 3600 + 59 * 60 + 59;
    assert_eq!(imf_fixdate(leap), "Thu, 29 Feb 2024 23:59:59 GMT");
}

/// The unclamped reading a shown reset time needs: both forms, as the Unix
/// second they name, past the ceiling the retry delay is held to.
#[test]
fn retry_after_unix_names_the_reset_second_unclamped() {
    let now = 1_700_000_000;
    assert_eq!(
        retry_after_unix(&retry_after_header("7200"), now),
        Some(now + 7_200)
    );
    assert_eq!(
        retry_after_unix(&retry_after_header(&imf_fixdate(now + 7_200)), now),
        Some(now + 7_200)
    );
    assert_eq!(retry_after_unix(&retry_after_header("0"), now), None);
    assert_eq!(
        retry_after_unix(&retry_after_header(&imf_fixdate(now)), now),
        None,
        "a date that is not after now names no reset"
    );
    assert_eq!(retry_after_unix(&retry_after_header("soon"), now), None);
    assert_eq!(
        retry_after_unix(&reqwest::header::HeaderMap::new(), now),
        None
    );
}

/// The `Retry-After` parse, over a real `HeaderMap`.
///
/// Nothing else reaches this function: hrdr-agent's mock responses set no
/// response headers, and retry.rs's `retry_after_hint_parses_and_clamps`
/// parses the ` (retry-after: Ns)` suffix back *out* of a message string —
/// this function's output, not this function. Untested, a 429 that named its
/// own delay would be answered with hrdr's jittered backoff instead, i.e.
/// hammering a provider that just said when to come back.
#[test]
fn retry_after_from_headers_parses_seconds_dates_and_clamps() {
    let max = crate::MAX_BACKOFF;

    // Delta-seconds (RFC 7231 §7.1.3) — the form providers actually send.
    assert_eq!(
        retry_after_from_headers(&retry_after_header("30")),
        Some(Duration::from_secs(30))
    );
    // Surrounding whitespace is trimmed before the parse.
    assert_eq!(
        retry_after_from_headers(&retry_after_header(" 30 ")),
        Some(Duration::from_secs(30))
    );
    // Zero is "come back now": no hint, so the jittered backoff applies.
    assert_eq!(retry_after_from_headers(&retry_after_header("0")), None);
    // No header at all — the overwhelmingly common case.
    assert_eq!(
        retry_after_from_headers(&reqwest::header::HeaderMap::new()),
        None
    );

    // The clamp, which is what stops a hostile or absurd value parking the
    // turn. Asserted against the constant by name: hard-coding 60 here would
    // let a raised `MAX_BACKOFF` turn this into a check of nothing.
    assert!(
        max < Duration::from_secs(86_400),
        "the clamp cases below only mean something while 86400 is over the ceiling"
    );
    assert_eq!(
        retry_after_from_headers(&retry_after_header("86400")),
        Some(max)
    );

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock is after the epoch")
        .as_secs();

    // An IMF-fixdate inside the ceiling comes back as the remaining wait.
    // A range rather than an equality: the clock moves between formatting
    // the date and parsing it.
    let soon = retry_after_from_headers(&retry_after_header(&imf_fixdate(now + 45)))
        .expect("a future IMF-fixdate is a wait");
    assert!(
        soon <= Duration::from_secs(45) && soon >= Duration::from_secs(40),
        "expected ~45s from a date 45s out, got {soon:?}"
    );
    // The date form obeys the same ceiling as the integer form — a separate
    // `.min()` call site, so it needs its own case.
    assert_eq!(
        retry_after_from_headers(&retry_after_header(&imf_fixdate(now + 3600))),
        Some(max)
    );
    // A date already past is not a wait at all.
    assert_eq!(
        retry_after_from_headers(&retry_after_header(&imf_fixdate(now - 60))),
        None
    );

    // Garbage in each shape the parser can meet: not a number, empty, a
    // negative delta, a date missing its zone, a date with a bad month.
    for junk in [
        "soon",
        "",
        "-5",
        "Sun, 06 Nov 2999 08:49:37",
        "Xyz, 09 Zzz 2999 08:49:37 GMT",
    ] {
        assert_eq!(
            retry_after_from_headers(&retry_after_header(junk)),
            None,
            "{junk:?} must not parse as a delay"
        );
    }

    // A hostile server's date-shaped values must be parse failures, not
    // arithmetic panics: a pre-1970 date (negative `days` — casting to u64
    // wraps to ~2^64 and the ×86400 overflows), a year at `i32::MIN` (where
    // `days_from_civil`'s `year - 1` overflows), and a field past its RFC
    // bound (`hour * 3600` would overflow a debug build).
    for hostile in [
        "Wed, 01 Jan 1958 00:00:00 GMT",
        "Tue, 31 Dec 1969 23:59:59 GMT",
        "Xyz, 01 Jan -2147483648 00:00:00 GMT",
        "Xyz, 01 Jan 9999 24:00:00 GMT",
    ] {
        assert_eq!(
            retry_after_from_headers(&retry_after_header(hostile)),
            None,
            "{hostile:?} must not parse as a delay (and must not panic)"
        );
    }
}
