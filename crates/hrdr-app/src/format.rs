//! Small display-string formatters shared by hrdr's frontends: compact token
//! counts and human-friendly relative times. Pure string builders — the caller
//! decides where/how to paint them.

pub use hrdr_agent::{
    fmt_cost,
    fmt_cost_maybe_partial,
    fmt_count,
};

/// Human-friendly elapsed time since `then`, with compound units for the larger
/// ranges (`now`, `42s ago`, `5m ago`, `1h30m ago`, `2d3h ago`).
pub fn relative_time(then: jiff::Timestamp) -> String {
    relative_time_since(then, jiff::Timestamp::now())
}

/// [`relative_time`] against a caller-supplied `now`.
///
/// A frame renders many of these, and reading the clock per entry is pure
/// waste: take the reading once and pass it in.
pub fn relative_time_since(then: jiff::Timestamp, now: jiff::Timestamp) -> String {
    let secs = now.duration_since(then).as_secs().max(0);
    if secs < 5 {
        "now".to_string()
    } else if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        let (h, m) = (secs / 3600, (secs % 3600) / 60);
        if m > 0 {
            format!("{h}h{m}m ago")
        } else {
            format!("{h}h ago")
        }
    } else {
        let (d, h) = (secs / 86_400, (secs % 86_400) / 3600);
        if h > 0 {
            format!("{d}d{h}h ago")
        } else {
            format!("{d}d ago")
        }
    }
}

/// The value [`relative_time_since`]'s output is a function of: two instants that
/// share a bucket render the same string, and a changed bucket means the string
/// changed.
///
/// It exists so a renderer can *key a cache* on a relative time without building
/// the string — a formatted timestamp per entry per frame is an allocation (and a
/// clock read) for a label that changes at most once a minute.
/// `bucket_agrees_with_the_string_it_stands_for` holds the two in step.
pub fn relative_time_bucket(then: jiff::Timestamp, now: jiff::Timestamp) -> u64 {
    let secs = now.duration_since(then).as_secs().max(0) as u64;
    // Each arm mirrors a range of `relative_time_since`, reduced to the coarsest
    // value the string is sensitive to, and offset so ranges cannot collide.
    match secs {
        0..=4 => 0,                          // "now"
        5..=59 => 100 + secs,                // seconds
        60..=3599 => 1_000 + secs / 60,      // minutes
        3600..=86_399 => 10_000 + secs / 60, // hours + minutes
        _ => 100_000 + secs / 3600,          // days + hours
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_time_ranges() {
        use jiff::SignedDuration;
        let now = jiff::Timestamp::now();
        assert_eq!(relative_time(now), "now");
        assert_eq!(
            relative_time(now - SignedDuration::from_secs(42)),
            "42s ago"
        );
        assert_eq!(relative_time(now - SignedDuration::from_mins(5)), "5m ago");
        assert_eq!(
            relative_time(now - SignedDuration::from_mins(90)),
            "1h30m ago" // 1h30m
        );
        assert_eq!(
            relative_time(now - SignedDuration::from_hours(2) - SignedDuration::from_mins(1)),
            "2h1m ago"
        );
        assert_eq!(
            relative_time(now - SignedDuration::from_hours(48) - SignedDuration::from_hours(3)),
            "2d3h ago"
        );
        // Future times clamp to "now" (negative elapsed).
        assert_eq!(relative_time(now + SignedDuration::from_hours(1)), "now");
    }

    /// The bucket must be a faithful stand-in for the string: same bucket → same
    /// string, different bucket → different string.
    ///
    /// The renderer keys its per-block cache on the bucket precisely so it never
    /// has to build the string. If the bucket were coarser than the string, a
    /// timestamp would freeze on screen ("5m ago" long after it became "7m ago");
    /// if it were finer, every block would be re-laid-out on a clock tick and the
    /// cache would be worthless. Sweep the ranges and the boundaries between them.
    #[test]
    fn bucket_agrees_with_the_string_it_stands_for() {
        use jiff::SignedDuration;
        let now = jiff::Timestamp::now();
        let secs: Vec<i64> = (0..130)
            .chain([300, 359, 360, 3599, 3600, 3601, 3660, 7199, 7200])
            .chain([86_399, 86_400, 86_401, 90_000, 172_800, 176_400])
            .collect();

        let sample: Vec<(u64, String)> = secs
            .iter()
            .map(|s| {
                let then = now - SignedDuration::from_secs(*s);
                (
                    relative_time_bucket(then, now),
                    relative_time_since(then, now),
                )
            })
            .collect();

        for (i, (bucket_a, string_a)) in sample.iter().enumerate() {
            for (bucket_b, string_b) in &sample[i + 1..] {
                assert_eq!(
                    bucket_a == bucket_b,
                    string_a == string_b,
                    "bucket and string disagree: ({bucket_a}, {string_a}) vs ({bucket_b}, {string_b})"
                );
            }
        }
    }
}

/// A generation window shorter than this reports no rate: it is noise, not a
/// measurement.
const MIN_RATE_WINDOW_SECS: f64 = 0.5;

/// What a finished turn cost and how fast it ran — the inputs to
/// [`turn_stats_line`].
///
/// A struct rather than eight positional arguments, half of them
/// interchangeable `f64`s and `Option<u32>`s: a transposed pair there is a
/// silently wrong number on screen, not a compile error.
#[derive(Debug, Clone, Copy, Default)]
pub struct TurnStatsLine {
    /// The model's working time — the tool calls it waited on excluded.
    pub elapsed_secs: f64,
    /// The narrower slice of that spent actually streaming tokens: the window
    /// `tok_per_sec` is measured over.
    pub gen_secs: f64,
    /// Time-to-first-token: provider latency before the first round streamed.
    pub ttft_secs: Option<f64>,
    /// Output tokens for the whole turn, every round included.
    pub out_tokens: usize,
    /// Throughput, taken rather than derived: [`hrdr_agent::TurnStats::tok_per_sec`]
    /// owns that definition, and this line computing its own from the elapsed
    /// figure was how the live loader and the final line came to disagree.
    pub tok_per_sec: f64,
    /// The last round's `(prompt, completion)` tokens — the live context size.
    pub usage: Option<(u32, u32)>,
    /// Prompt tokens the last round served from cache, when reported.
    pub cached_tokens: Option<u32>,
    /// Completion tokens the last round spent reasoning, when reported.
    pub reasoning_tokens: Option<u32>,
    /// Whether `/verbose` was on when the turn ended: it picks between the
    /// one-line summary and the full statistics line.
    pub verbose: bool,
}

/// The per-turn stats line appended after a completed turn. `None` when the
/// turn produced nothing measurable.
///
/// Without `/verbose` it is the one-line summary (`✓ 4.7s · 240 tokens`) —
/// the full statistics line wrapped to up to three rows on every turn, which
/// is most of what a reader skips. With `/verbose` it is the full line
/// (`✓ N tok · tok/s · elapsed · ttft · ctx`), except that the rate is left
/// out when it was measured over less than `MIN_RATE_WINDOW_SECS` of
/// generation.
pub fn turn_stats_line(stats: TurnStatsLine) -> Option<String> {
    let TurnStatsLine {
        elapsed_secs,
        gen_secs,
        ttft_secs,
        out_tokens,
        tok_per_sec,
        usage,
        cached_tokens,
        reasoning_tokens,
        verbose,
    } = stats;
    if out_tokens == 0 && usage.is_none() {
        return None;
    }
    if !verbose {
        return Some(format!(
            "✓ {elapsed_secs:.1}s · {out_tokens} {}",
            if out_tokens == 1 { "token" } else { "tokens" }
        ));
    }
    let mut s = format!("✓ {out_tokens} tok");
    // Too short a window would report a meaningless figure.
    if gen_secs >= MIN_RATE_WINDOW_SECS {
        s.push_str(&format!(" · {tok_per_sec:.1} tok/s"));
    }
    s.push_str(&format!(" · {elapsed_secs:.1}s"));
    // What the rate was measured over. Shown whenever it differs from the
    // working time, so a turn where the model waited far more than it generated
    // (deep context, many rounds) says so instead of looking like a slow model.
    if gen_secs > 0.0 && (elapsed_secs - gen_secs).abs() >= 0.1 {
        s.push_str(&format!(" ({gen_secs:.1}s generating)"));
    }
    // Time to first token (provider latency before streaming began).
    if let Some(t0) = ttft_secs {
        s.push_str(&format!(" · ttft {t0:.2}s"));
    }
    if let Some((prompt, completion)) = usage {
        let ratio = if completion > 0 {
            prompt as f64 / completion as f64
        } else {
            0.0
        };
        s.push_str(&format!(
            " · ctx {prompt} (in/out {prompt}/{completion}, {ratio:.1}:1)"
        ));
        // Prompt-cache hits + reasoning tokens, when the provider reports them.
        if let Some(c) = cached_tokens.filter(|c| *c > 0) {
            s.push_str(&format!(" · {c} cached"));
        }
        if let Some(r) = reasoning_tokens.filter(|r| *r > 0) {
            s.push_str(&format!(" · {r} reasoning"));
        }
    }
    Some(s)
}

/// Semantic role of one unified-diff line, for `/diff` coloring — the
/// classification the renderer maps onto its theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    /// `+++` file header (the new file): success green.
    FileAdd,
    /// `---` file header (the old file): error red.
    FileRemove,
    /// `@@` hunk headers: user accent.
    Hunk,
    /// Added line: success green.
    Add,
    /// Removed line: error red.
    Remove,
    /// Unclassified context: muted.
    Meta,
}

/// Classify one line of a unified diff (see [`DiffLineKind`]).
pub fn classify_diff_line(line: &str) -> DiffLineKind {
    if line.starts_with("+++") {
        DiffLineKind::FileAdd
    } else if line.starts_with("---") {
        DiffLineKind::FileRemove
    } else if line.starts_with('@') {
        DiffLineKind::Hunk
    } else if line.starts_with('+') {
        DiffLineKind::Add
    } else if line.starts_with('-') {
        DiffLineKind::Remove
    } else {
        DiffLineKind::Meta
    }
}

#[cfg(test)]
mod stats_tests {
    use super::*;

    #[test]
    fn diff_line_classification() {
        use DiffLineKind::*;
        assert_eq!(classify_diff_line("+++ b/x.rs"), FileAdd);
        assert_eq!(classify_diff_line("--- a/x.rs"), FileRemove);
        assert_eq!(classify_diff_line("@@ -1,2 +1,3 @@"), Hunk);
        assert_eq!(classify_diff_line("+added"), Add);
        assert_eq!(classify_diff_line("-removed"), Remove);
        assert_eq!(classify_diff_line(" context"), Meta);
        assert_eq!(classify_diff_line("diff --git a/x b/x"), Meta);
    }

    #[test]
    fn turn_stats_line_shapes() {
        // Nothing measurable → no line, in either mode.
        assert_eq!(
            turn_stats_line(TurnStatsLine {
                elapsed_secs: 1.0,
                verbose: true,
                ..Default::default()
            }),
            None
        );
        assert_eq!(
            turn_stats_line(TurnStatsLine {
                elapsed_secs: 1.0,
                ..Default::default()
            }),
            None
        );
        // Full line: the rate is the caller's, with cache + reasoning.
        let s = turn_stats_line(TurnStatsLine {
            elapsed_secs: 3.0,
            gen_secs: 2.0,
            ttft_secs: Some(1.0),
            out_tokens: 100,
            tok_per_sec: 50.0,
            usage: Some((600, 100)),
            cached_tokens: Some(450),
            reasoning_tokens: Some(30),
            verbose: true,
        })
        .unwrap();
        assert!(s.contains("✓ 100 tok"), "{s}");
        assert!(s.contains("50.0 tok/s"), "{s}");
        assert!(
            s.contains("3.0s (2.0s generating)"),
            "the working time and the window the rate is over: {s}"
        );
        assert!(s.contains("ttft 1.00s"), "{s}");
        assert!(s.contains("ctx 600 (in/out 600/100, 6.0:1)"), "{s}");
        assert!(s.contains("450 cached"), "{s}");
        assert!(s.contains("30 reasoning"), "{s}");
        // Usage-only turn (no streamed tokens) still reports context. Its
        // generation window is zero — below `MIN_RATE_WINDOW_SECS` — so the
        // rate is left out rather than printed as a meaningless `0.0 tok/s`.
        let s = turn_stats_line(TurnStatsLine {
            elapsed_secs: 2.0,
            usage: Some((10, 0)),
            cached_tokens: Some(0),
            verbose: true,
            ..Default::default()
        })
        .unwrap();
        assert!(
            !s.contains("tok/s") && s.contains("ctx 10"),
            "no rate over a window below the minimum: {s}"
        );
        assert!(!s.contains("cached"), "{s}");
        assert!(
            !s.contains("generating"),
            "a turn that generated nothing claims no window: {s}"
        );
        // A turn that spent all its working time generating doesn't say so twice.
        let s = turn_stats_line(TurnStatsLine {
            elapsed_secs: 2.0,
            gen_secs: 2.0,
            ttft_secs: Some(0.1),
            out_tokens: 40,
            tok_per_sec: 20.0,
            verbose: true,
            ..Default::default()
        })
        .unwrap();
        assert!(!s.contains("generating"), "{s}");
        assert!(s.contains("20.0 tok/s"), "{s}");
        // A window just under the minimum is too short to report a rate at all.
        let s = turn_stats_line(TurnStatsLine {
            elapsed_secs: 1.0,
            gen_secs: MIN_RATE_WINDOW_SECS - 0.1,
            out_tokens: 9,
            tok_per_sec: 90.0,
            verbose: true,
            ..Default::default()
        })
        .unwrap();
        assert!(!s.contains("tok/s"), "{s}");
        assert!(s.contains("✓ 9 tok") && s.contains("1.0s"), "{s}");
    }

    /// Without `/verbose` the line is the one-line summary: elapsed and output
    /// tokens, one row, and a singular for a single token.
    #[test]
    fn turn_stats_line_without_verbose_is_one_short_line() {
        let s = turn_stats_line(TurnStatsLine {
            elapsed_secs: 4.7,
            out_tokens: 240,
            tok_per_sec: 51.0,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(s, "✓ 4.7s · 240 tokens");

        let one = turn_stats_line(TurnStatsLine {
            elapsed_secs: 1.2,
            out_tokens: 1,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(one, "✓ 1.2s · 1 token", "one token is singular");
    }
}
