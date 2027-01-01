//! The embedded hudr status bar: the status-line payload as hudr's typed input,
//! rendered by hudr's own renderer into styled spans.
//!
//! This is the in-process half of the native path in plan 05: no JSON round trip
//! and no child process. The configuration is hudr's own
//! (`~/.config/hudr/config.toml`), layered with hrdr's `[hudr]` table supplied by
//! the caller; hudr owns the schema and the merge, so a partial table changes
//! only the keys it names. Nothing is cached here — the caller decides when a
//! rendered line is stale.

use std::path::Path;
use std::sync::Arc;

use hrdr_app::{
    ColorDepth,
    Glyphs,
    StatusLinePayload,
    UsageExtras,
};
use hrdr_tools::SandboxMode;
use hudr::config::SegmentId;
use hudr::state::{
    HarnessKind,
    HudInput,
    HudState,
    RawContextWindow,
    RawCost,
    RawEffort,
    RawModel,
    RawQuotaEntry,
    RawSandbox,
    RawSubagentCounts,
    RawSubagents,
    RawVim,
};
use hudr::theme::ColorMode;
use ratatui::text::Span;

/// The status-line payload as hudr's typed input.
///
/// The fields [`StatusLinePayload`] serialises for a custom `statusline_command`,
/// typed instead of encoded: [`HudState::from_input`] then derives the same state
/// hudr's JSON ingester would from that document, without the round trip — the
/// payload's `ttft` and `branch` included: hudr shows the TTFT where its segment
/// is on, and resolves Git from the cwd first, falling back to the payload's
/// branch where that finds no repository. A figure the payload does not carry
/// stays `None` rather than becoming zero, so hudr shows "unknown" instead of
/// "free"; the sub-agent counts are always known, so they reach hudr as counts
/// rather than a list made up to carry them.
pub(crate) fn input(payload: &StatusLinePayload<'_>, extras: &UsageExtras) -> HudInput {
    let mut input = HudInput::default();
    input.product = Some(payload.product.to_string());
    // `extras.cwd` is the absolute path; the payload's `dir` is built from it.
    input.cwd = non_empty(&extras.cwd);
    input.dir = non_empty(payload.dir);
    input.provider = payload.provider.map(str::to_string);
    input.model = Some(RawModel::Name(payload.model.to_string()));
    input.effort = payload
        .effort
        .map(|effort| RawEffort::Level(effort.to_string()));
    input.sandbox = payload
        .sandbox
        .map(|sandbox| RawSandbox::String(sandbox.to_string()));
    input.session = payload.session.map(str::to_string);
    input.tokens_in = Some(payload.tokens_in as u64);
    input.tokens_out = Some(payload.tokens_out as u64);
    input.ctx_used = Some(payload.ctx_used as u64);
    input.context_window = payload
        .context_window
        .map(|window| RawContextWindow::SizeOnly(u64::from(window)));
    input.auto_compact_enabled = Some(payload.auto_compact_enabled);
    input.compaction_reserved = Some(u64::from(payload.compaction_reserved));
    input.auto_compact_at = payload.auto_compact_at.map(u64::from);
    input.task_count = Some(payload.task_count);
    input.agent_state = payload.agent_state.map(str::to_string);
    input.terminal_width = payload.terminal_width;
    input.vim = payload.vim_mode.map(|mode| RawVim {
        mode: Some(mode.to_string()),
    });
    // A zero says "nothing priced yet", not "free", exactly as the payload's own
    // `cost` shape is omitted.
    if payload.cost_usd.is_finite() && payload.cost_usd > 0.0 {
        input.cost = Some(RawCost {
            total_usd: Some(payload.cost_usd),
            total_cost_usd: None,
        });
    }
    // hudr reads an absent count as zero, so a zero is left unset.
    input.background_running =
        (payload.background_running > 0).then_some(payload.background_running as u64);
    input.subagents = Some(RawSubagents::Counts(RawSubagentCounts {
        running: Some(payload.subagents_running),
        total: Some(payload.subagents_total),
    }));
    input.quota = payload.quota.as_ref().map(|quota| {
        quota
            .iter()
            .map(|(bucket, entry)| {
                (
                    bucket.clone(),
                    RawQuotaEntry {
                        remaining_fraction: Some(entry.remaining_fraction),
                        reset_in_seconds: entry.reset_in_seconds,
                        disabled: Some(entry.disabled),
                    },
                )
            })
            .collect()
    });
    input.ttft = payload.ttft;
    // hudr resolves Git from the cwd first and uses this only as the fallback.
    input.branch = payload.branch.map(str::to_string);
    input
}

/// What a rendered row is a function of besides the payload and the width:
/// hrdr's `[hudr]` table layered over hudr's config, the frame's glyph and
/// colour decisions, and the sandbox mode the pane is running in.
///
/// [`render`] applies the frame's decisions to the loaded config last — after
/// the table is merged — so hrdr's `[hudr]` table wins over hudr's own file
/// for every key it sets, while `icons = "none"` in that file stays none on
/// an ASCII terminal too (`limit_to_ascii` lowers everything else to ASCII
/// and leaves `none` alone).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Facts {
    /// hrdr's `[hudr]` table, as the user wrote it — an `Arc` so a frame's
    /// clone of the facts does not deep-copy it.
    pub(crate) overrides: Option<Arc<toml::Value>>,
    /// An ASCII frame limits the loaded config to ASCII, last of all.
    pub(crate) glyphs: Glyphs,
    /// The frame's colour depth, mapped onto hudr's `color` last of all.
    pub(crate) depth: ColorDepth,
    /// The sandbox mode the pane being shown runs in: hudr's own sandbox
    /// segment is off in its config, and hrdr turns it on for every mode but
    /// the default `Write` so a session that is not plainly confined says so.
    pub(crate) sandbox: SandboxMode,
}

/// Render `input` through hudr, in the user's config layered with `overrides`
/// (hrdr's own `[hudr]` table), and hand back the row as spans.
///
/// The second half of the result is one message per file or table hudr
/// refused, for the caller to show beside the bar; the bar itself still
/// renders from what loaded — [`hudr::config::Config::load_best_effort`] never
/// fails, and [`hudr::config::Config::apply_value`] only assigns after the
/// whole table merged and validated, so a bad table leaves the config
/// untouched. hudr's renderer returns styled runs with their colours already
/// reduced to what the terminal can show, so no escape sequences are parsed
/// here.
///
/// The status row is one row: hudr can lay the bar out over several lines (a
/// `wrap` layout, `preset = "two-line"`), and only the first is drawn.
pub(crate) fn render(
    input: &HudInput,
    width: u16,
    facts: &Facts,
) -> (Vec<Span<'static>>, Vec<String>) {
    render_with(
        input,
        width,
        facts,
        hudr::paths::hudr_config_path(None).as_deref(),
    )
}

/// [`render`] against an explicit hudr config path, so a test can drive a config
/// file of its own instead of moving `$HUDR_CONFIG`/`$HOME` for every test in
/// the process.
fn render_with(
    input: &HudInput,
    width: u16,
    facts: &Facts,
    path: Option<&Path>,
) -> (Vec<Span<'static>>, Vec<String>) {
    let (mut config, mut problems) = hudr::config::Config::load_best_effort(path);
    if let Some(overrides) = facts.overrides.as_ref()
        && let Err(err) = config.apply_value(overrides)
    {
        problems.push(err.to_string());
    }
    // The default split layout puts the segments where hrdr draws them, so
    // hrdr sets the right side's order itself: the context gauge rightmost,
    // after the quota bars, so a sandbox badge whose label changes width
    // cannot shift the gauge — the badge goes in left of the bars, between
    // the token counts and the quota. A config that moved the segments placed
    // them itself; padding, mode or width alone moves nothing.
    if segments_at_hudrs_default(&config.layout) {
        reorder_telemetry_right(&mut config.layout.right);
        // Jail and every other mode but the default `Write` get hudr's own
        // sandbox segment — an unconfined `--yolo` session must not look like
        // a confined one. hudr ships the segment off, so hrdr switches it on
        // with the layout entry.
        if facts.sandbox != SandboxMode::Write {
            let right = &mut config.layout.right;
            let before = right
                .iter()
                .position(|id| *id == SegmentId::Quota)
                .or_else(|| right.iter().position(|id| *id == SegmentId::Context))
                .unwrap_or(right.len());
            right.insert(before, SegmentId::Sandbox);
            config.segments.sandbox.common.enabled = true;
            // `--yolo` is the one badge that warns: hudr's named `yellow` is
            // the theme's warn colour rather than a pinned index, and a colour
            // the reader picked for the segment themselves stays.
            if facts.sandbox == SandboxMode::None && config.palette.sandbox_fg.is_none() {
                config.palette.sandbox_fg =
                    Some(hudr::theme::ColorSpec::Text("yellow".to_string()));
            }
        }
    }
    // The frame's decisions come last: neither the table nor hudr's own file
    // can put back a glyph or a colour the frame would have to strip.
    config.color = frame_color(facts.depth, config.color);
    if facts.glyphs.is_ascii() {
        config.limit_to_ascii();
    }
    let options = config.ingest_options(Some(HarnessKind::Hrdr));
    let state = HudState::from_input(input, &options);
    let lines = hudr::render::render_lines(&state, &config, Some(width));
    // One row stays one row: a layout hudr lays out over several lines gives
    // its first line here; growing the status row is the next step.
    let spans = lines
        .into_iter()
        .next()
        .unwrap_or_default()
        .into_iter()
        .map(run_span)
        .collect();
    (spans, problems)
}

/// hrdr's order for the default split layout's right side: the token counts,
/// the quota bars, and the context gauge last, rightmost.
///
/// The gauge stays rightmost because the segments left of it keep their
/// width: the sandbox badge's label changes with the session's mode, and a
/// gauge reading that shifts when the badge changes width is a gauge nobody
/// can compare across sessions. hudr 0.8's own default puts the gauge before
/// the quota, so hrdr reorders it until hudr's default matches.
const TELEMETRY_RIGHT: [SegmentId; 4] = [
    SegmentId::TokensIn,
    SegmentId::TokensOut,
    SegmentId::Quota,
    SegmentId::Context,
];

/// Put the segments of [`TELEMETRY_RIGHT`] that `right` holds into that order,
/// keeping any other segment where it was.
///
/// The rewrite is by segment, not by position, so a side already in this order
/// — hudr's own default once upstream makes the same swap — comes out
/// unchanged.
fn reorder_telemetry_right(right: &mut [SegmentId]) {
    let ordered: Vec<SegmentId> = TELEMETRY_RIGHT
        .iter()
        .copied()
        .filter(|id| right.contains(id))
        .collect();
    let mut ordered = ordered.into_iter();
    for slot in right.iter_mut() {
        if !TELEMETRY_RIGHT.contains(slot) {
            continue;
        }
        let Some(id) = ordered.next() else { break };
        *slot = id;
    }
}

/// Whether `layout` places its segments as hudr's default does — the four
/// keys that say where they go, whatever padding, mode or fallback width the
/// config set around them.
fn segments_at_hudrs_default(layout: &hudr::config::LayoutConfig) -> bool {
    let default = hudr::config::LayoutConfig::default();
    layout.preset == default.preset
        && layout.left == default.left
        && layout.right == default.right
        && layout.lines == default.lines
}

/// hudr's `color` as the frame's depth leaves it. hudr's `auto` asks the
/// environment itself, which may say less than the frame resolved — hrdr's
/// `color = "always"` under `$NO_COLOR` — so `auto` takes the frame's depth;
/// a mode hudr's file or `[hudr]` named stays, except at depth `None`, where
/// the frame strips colour whatever anything asked for.
fn frame_color(depth: ColorDepth, mode: ColorMode) -> ColorMode {
    match (depth, mode) {
        (ColorDepth::None, _) => ColorMode::Never,
        (ColorDepth::TrueColor, ColorMode::Auto) => ColorMode::Always,
        (ColorDepth::Ansi256 | ColorDepth::Ansi16, ColorMode::Auto) => ColorMode::Ansi256,
        (_, mode) => mode,
    }
}

/// A hudr run as a span: hudr has already reduced the colours to what the
/// terminal can show, so this only carries them across.
fn run_span(run: hudr::segments::StyledRun) -> Span<'static> {
    use ratatui::style::{
        Color as RatColor,
        Modifier,
        Style as RatStyle,
    };
    let color = |color: hudr::theme::Color| match color {
        hudr::theme::Color::Rgb(r, g, b) => RatColor::Rgb(r, g, b),
        hudr::theme::Color::Ansi256(idx) => RatColor::Indexed(idx),
        // render_lines reduces it away before a run reaches here; a missing
        // colour is the terminal's default, which is what `Reset` is too.
        hudr::theme::Color::Reset => RatColor::Reset,
    };
    let mut style = RatStyle::default();
    if let Some(fg) = run.style.fg {
        style.fg = Some(color(fg));
    }
    if let Some(bg) = run.style.bg {
        style.bg = Some(color(bg));
    }
    if run.style.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    Span::styled(run.text, style)
}

/// `value` as a non-empty owned string, or `None` when it is blank: hudr treats
/// a blank directory like an absent one, so sending `Some("")` would mean the
/// same and read as known.
fn non_empty(value: &str) -> Option<String> {
    (!value.trim().is_empty()).then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use hrdr_agent::{
        RateLimitBucket,
        RateLimits,
    };
    use hrdr_app::StatusInputs;
    use hudr::state::IngestOptions;

    use super::*;

    /// The render facts a test asks for unless it says otherwise: hrdr's table
    /// as given, Unicode glyphs and no colour (so the output does not depend
    /// on the terminal the tests run on), and the default `Write` sandbox mode.
    fn facts(overrides: Option<&toml::Value>) -> Facts {
        facts_in(SandboxMode::Write, overrides)
    }

    /// The same facts for a pane running in `mode`.
    fn facts_in(mode: SandboxMode, overrides: Option<&toml::Value>) -> Facts {
        Facts {
            overrides: overrides.cloned().map(Arc::new),
            glyphs: Glyphs::Unicode,
            depth: ColorDepth::None,
            sandbox: mode,
        }
    }

    fn inputs<'a>() -> StatusInputs<'a> {
        StatusInputs {
            dir: "~/Projects/hrdr",
            branch: Some("main"),
            tokens_in: 1200,
            tokens_out: 90,
            ctx_used: 900,
            context_window: Some(1000),
            auto_compact_enabled: true,
            compaction_reserved: 150,
            auto_compact_at: Some(850),
            provider: Some("anthropic"),
            model: "claude-sonnet-4-6",
            session: Some("hrdr"),
            sandbox: Some("Write"),
            background_running: 0,
            effort: Some("high"),
            ttft: Some(1.5),
            nerd_icons: false,
        }
    }

    fn extras() -> UsageExtras {
        UsageExtras {
            cwd: "/nonexistent/hudr-status/proj".to_string(),
            session: Some("hrdr".to_string()),
            cost_usd: 0.42,
            cost_partial: false,
            cache_read_tokens: 800,
            cache_write_tokens: 120,
            subagents_running: 1,
            subagents_total: 2,
            task_count: 3,
            vim_mode: Some("normal".to_string()),
            agent_state: Some("working".to_string()),
            terminal_width: Some(120),
            quota: hrdr_app::quota_from_rate_limits(&RateLimits {
                requests: Some(RateLimitBucket {
                    limit: 50,
                    remaining: 41,
                    reset_in_seconds: Some(340),
                }),
                ..Default::default()
            }),
        }
    }

    /// A payload built the way the app builds it, plus the typed input from it.
    fn typed() -> (StatusLinePayload<'static>, HudInput) {
        // Leaked so the payload's borrows outlive the call: the fixtures are
        // per-test and tiny.
        let inputs: &'static StatusInputs<'static> = Box::leak(Box::new(inputs()));
        let extras: &'static UsageExtras = Box::leak(Box::new(extras()));
        let payload = hrdr_app::statusline_payload(inputs, extras);
        let input = input(&payload, extras);
        (payload, input)
    }

    /// The typed input for a payload built from `inputs` and `extras`.
    fn typed_from(inputs: &StatusInputs<'_>, extras: &UsageExtras) -> HudInput {
        let payload = hrdr_app::statusline_payload(inputs, extras);
        input(&payload, extras)
    }

    fn table(source: &str) -> toml::Value {
        toml::from_str(source).expect("a valid TOML override table")
    }

    fn text(spans: &[Span<'static>]) -> String {
        spans.iter().map(|span| span.content.as_ref()).collect()
    }

    /// hudr's colour as the span carries it, so a test can name the colour it
    /// expects from hudr's own palette instead of pinning a number.
    fn rat_color(color: hudr::theme::Color) -> ratatui::style::Color {
        match color {
            hudr::theme::Color::Rgb(r, g, b) => ratatui::style::Color::Rgb(r, g, b),
            hudr::theme::Color::Ansi256(idx) => ratatui::style::Color::Indexed(idx),
            hudr::theme::Color::Reset => ratatui::style::Color::Reset,
        }
    }

    fn width(text: &str) -> usize {
        unicode_width::UnicodeWidthStr::width(text)
    }

    fn line(overrides: Option<&toml::Value>, at: u16) -> (String, Vec<String>) {
        let (_, input) = typed();
        let (spans, problems) = render(&input, at, &facts(overrides));
        (text(&spans), problems)
    }

    /// Fill in the payload's fields and check hudr derives the payload's figures:
    /// this is the mapping `input` exists for, `ttft` and the branch fallback
    /// included.
    #[test]
    fn the_typed_input_derives_the_payloads_figures() {
        let (_, input) = typed();
        let options = IngestOptions {
            harness_override: Some(HarnessKind::Hrdr),
            ..IngestOptions::default()
        };
        let state = HudState::from_input(&input, &options);

        assert_eq!(state.harness, HarnessKind::Hrdr);
        assert_eq!(state.cwd.as_deref(), Some("/nonexistent/hudr-status/proj"));
        assert_eq!(state.provider.as_deref(), Some("anthropic"));
        assert_eq!(state.model_name.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(state.effort.as_deref(), Some("high"));
        assert_eq!(state.sandbox.as_deref(), Some("Write"));
        assert_eq!(state.session_name.as_deref(), Some("hrdr"));
        assert_eq!(state.tokens_in, Some(1200));
        assert_eq!(state.tokens_out, Some(90));
        assert_eq!(state.ctx_used_tokens, Some(900));
        assert_eq!(state.ctx_window_tokens, Some(1000));
        assert_eq!(state.used_pct, Some(90.0));
        assert_eq!(
            state.compaction,
            Some(hudr::state::CompactionThreshold {
                enabled: true,
                trigger_tokens: 850,
            })
        );
        assert_eq!(
            state.subagents,
            Some(hudr::state::SubagentCounts {
                running: 1,
                total: Some(2),
            })
        );
        assert_eq!(state.task_count, 3);
        assert_eq!(state.agent_state.as_deref(), Some("working"));
        assert_eq!(state.vim_mode.as_deref(), Some("normal"));
        assert_eq!(state.cost_usd, Some(0.42));
        assert_eq!(state.terminal_width, Some(120));
        // The payload's TTFT and branch reach hudr: the TTFT segment can show
        // the figure, and the branch is the fallback where Git finds no
        // repository — the cwd does not exist here, so it is the payload's
        // "main" that survives.
        assert_eq!(state.ttft_secs, Some(1.5));
        assert_eq!(
            state.git.as_ref().map(|git| &git.head),
            Some(&hudr::git::GitHead::Branch("main".to_string()))
        );

        let [quota] = state.quotas.as_slice() else {
            panic!("expected one quota bucket, got {:?}", state.quotas);
        };
        assert_eq!(quota.bucket, "requests");
        assert_eq!(quota.remaining_fraction, 0.82);
        assert_eq!(quota.reset_in_seconds, Some(340));
    }

    /// The payload's background count and its sub-agent counts reach hudr's
    /// state. A zero sub-agent count is still reported: the counts are known
    /// and zero, not missing.
    #[test]
    fn the_background_count_and_a_zero_subagent_count_are_reported() {
        let inputs = StatusInputs {
            background_running: 2,
            ..inputs()
        };
        let extras = UsageExtras {
            subagents_running: 0,
            subagents_total: 0,
            ..extras()
        };
        let input = typed_from(&inputs, &extras);
        let state = HudState::from_input(
            &input,
            &IngestOptions {
                harness_override: Some(HarnessKind::Hrdr),
                ..IngestOptions::default()
            },
        );

        assert_eq!(input.background_running, Some(2));
        assert_eq!(state.background_running, 2);
        assert_eq!(
            state.subagents,
            Some(hudr::state::SubagentCounts {
                running: 0,
                total: Some(0),
            })
        );
    }

    /// A disabled bucket — a meter of a quota pool reported as unavailable —
    /// reaches hudr marked disabled, so hudr leaves it off the bar.
    #[test]
    fn a_disabled_quota_bucket_is_left_off_hudrs_bar() {
        let mut quota = std::collections::BTreeMap::new();
        for (name, disabled) in [("five_hour", false), ("beta", true)] {
            quota.insert(
                name.to_string(),
                hrdr_app::QuotaBucket {
                    remaining_fraction: 0.5,
                    reset_in_seconds: None,
                    disabled,
                },
            );
        }
        let extras = UsageExtras {
            quota: Some(quota),
            ..extras()
        };
        let input = typed_from(&inputs(), &extras);
        let state = HudState::from_input(
            &input,
            &IngestOptions {
                harness_override: Some(HarnessKind::Hrdr),
                ..IngestOptions::default()
            },
        );
        let buckets: Vec<&str> = state.quotas.iter().map(|q| q.bucket.as_str()).collect();
        assert_eq!(buckets, ["five_hour"]);
    }

    /// Nothing known means nothing set: hudr shows no cost or quota segment
    /// instead of a free session or an exhausted window. The sub-agent count is
    /// not one of them — it is always reported, so the robot draws a zero.
    #[test]
    fn an_unset_payload_leaves_hudrs_optional_fields_unset() {
        let inputs = StatusInputs {
            provider: None,
            effort: None,
            sandbox: None,
            context_window: None,
            auto_compact_at: None,
            ..inputs()
        };
        let extras = UsageExtras::default();
        let payload = hrdr_app::statusline_payload(&inputs, &extras);
        let input = input(&payload, &extras);
        let state = HudState::from_input(
            &input,
            &IngestOptions {
                harness_override: Some(HarnessKind::Hrdr),
                ..IngestOptions::default()
            },
        );

        assert_eq!(state.provider, None);
        assert_eq!(state.effort, None);
        assert_eq!(state.sandbox, None);
        assert_eq!(state.cost_usd, None);
        assert_eq!(state.vim_mode, None);
        assert_eq!(state.terminal_width, None);
        assert!(state.quotas.is_empty());
        assert_eq!(
            input.background_running, None,
            "a zero count is left unset; hudr reads it as zero"
        );
        assert_eq!(
            state.subagents,
            Some(hudr::state::SubagentCounts {
                running: 0,
                total: Some(0),
            }),
            "the sub-agent counts are always known, zero included"
        );
        assert_eq!(state.task_count, 0);
    }

    /// Every sandbox mode but the plainly confined default gets hudr's own
    /// sandbox segment on the bar, carrying the mode's label — an unconfined
    /// `--yolo` session must not look like a confined one, and jail stays said
    /// out loud — but only where the segments are where hudr puts them: a
    /// config that moved them placed them itself.
    #[test]
    fn a_bar_outside_the_write_mode_carries_the_sandbox_segment() {
        let base = table("color = \"never\"\nicons = \"unicode\"");
        let padded = table("color = \"never\"\nicons = \"unicode\"\nlayout.padding_cols = 4");
        let own = table("color = \"never\"\nicons = \"unicode\"\nlayout.left = [\"model\"]");

        for (mode, label) in [
            (SandboxMode::None, "Yolo"),
            (SandboxMode::Read, "Read Only"),
            (SandboxMode::Jail, "Jail"),
        ] {
            assert_eq!(
                hrdr_app::sandbox_label(mode),
                label,
                "the label the payload carries for {mode:?}"
            );
            let inputs = StatusInputs {
                sandbox: Some(label),
                ..inputs()
            };
            let input = typed_from(&inputs, &extras());
            let badge = format!("◈ {label}");

            let (spans, _) = render(&input, 120, &facts_in(mode, Some(&base)));
            let rendered = text(&spans);
            assert!(
                rendered.contains(&badge),
                "{mode:?} draws hudr's sandbox segment with its label: {rendered}"
            );

            // Padding moves the row's width, not the segments: the badge still goes in.
            let (padded_spans, _) = render(&input, 120, &facts_in(mode, Some(&padded)));
            let padded_line = text(&padded_spans);
            assert!(
                padded_line.contains(&badge),
                "padding alone does not move the segments: {padded_line}"
            );

            // A config that places the segments itself keeps its own layout.
            let (own_spans, _) = render(&input, 120, &facts_in(mode, Some(&own)));
            let own_line = text(&own_spans);
            assert!(
                !own_line.contains(&badge),
                "an own left places the segments: {own_line}"
            );
        }
    }

    /// The offset `needle` sits at in the rendered row: a test asserting the
    /// order segments are drawn in compares these.
    fn at(row: &str, needle: &str) -> usize {
        row.find(needle)
            .unwrap_or_else(|| panic!("{needle:?} is drawn on the row: {row:?}"))
    }

    /// The default split layout's right side keeps hrdr's order in every
    /// sandbox mode: the token counts, the sandbox badge where the mode has
    /// one, the quota bars, and the context gauge rightmost — the gauge last
    /// so a badge whose label changes width cannot shift it.
    #[test]
    fn the_right_side_keeps_the_context_gauge_rightmost_in_every_sandbox_mode() {
        let overrides = table("color = \"never\"\nicons = \"none\"");

        for (mode, label, badge) in [
            (SandboxMode::Write, "Write", None),
            (SandboxMode::None, "Yolo", Some("Yolo")),
            (SandboxMode::Read, "Read Only", Some("Read Only")),
            (SandboxMode::Jail, "Jail", Some("Jail")),
        ] {
            // Distinct figures, so each segment's text names that segment
            // alone on the row: "1.2k" in, "345" out, "requests 82%" quota,
            // "(90%)" context.
            let inputs = StatusInputs {
                tokens_in: 1200,
                tokens_out: 345,
                sandbox: Some(label),
                ..inputs()
            };
            let input = typed_from(&inputs, &extras());
            let (spans, problems) = render(&input, 160, &facts_in(mode, Some(&overrides)));
            assert!(
                problems.is_empty(),
                "{mode:?}: a good table is not an error: {problems:?}"
            );
            let row = text(&spans);

            let mut order = vec![at(&row, "1.2k"), at(&row, "345")];
            if let Some(badge) = badge {
                order.push(at(&row, badge));
            }
            order.push(at(&row, "requests 82%"));
            order.push(at(&row, "(90%)"));
            assert!(
                order.windows(2).all(|pair| pair[0] < pair[1]),
                "{mode:?}: the right side reads tokens in, tokens out, badge, quota, context — \
                 offsets {order:?} on the row: {row:?}"
            );
        }
    }

    /// A right side the reader laid out themselves is left alone: hrdr neither
    /// reorders it nor adds the sandbox badge to it.
    #[test]
    fn a_custom_right_side_keeps_the_readers_order_and_no_badge() {
        let overrides = table(
            "color = \"never\"\nicons = \"none\"\n\
             layout.right = [\"context\", \"quota\", \"tokens_in\", \"tokens_out\"]",
        );
        let inputs = StatusInputs {
            tokens_in: 1200,
            tokens_out: 345,
            sandbox: Some("Yolo"),
            ..inputs()
        };
        let input = typed_from(&inputs, &extras());
        let (spans, problems) = render(&input, 160, &facts_in(SandboxMode::None, Some(&overrides)));
        assert!(
            problems.is_empty(),
            "a good table is not an error: {problems:?}"
        );
        let row = text(&spans);

        assert!(
            at(&row, "(90%)") < at(&row, "requests 82%"),
            "the reader put the context gauge before the quota: {row:?}"
        );
        assert!(
            !row.contains("Yolo"),
            "no badge where the reader placed the segments: {row:?}"
        );
    }

    /// The reorder is by segment, so it is idempotent: hrdr's order stays on a
    /// second pass, and a side upstream already reordered comes out unchanged.
    #[test]
    fn reordering_the_right_side_is_idempotent() {
        let mut right = hudr::config::LayoutConfig::default().right;
        reorder_telemetry_right(&mut right);
        assert_eq!(
            right, TELEMETRY_RIGHT,
            "hudr's default is put in hrdr's order"
        );

        let once = right.clone();
        reorder_telemetry_right(&mut right);
        assert_eq!(right, once, "a second pass changes nothing");

        // A segment hudr might add to that side keeps the place it had.
        let mut with_extra = vec![
            SegmentId::TokensIn,
            SegmentId::TokensOut,
            SegmentId::Cost,
            SegmentId::Context,
            SegmentId::Quota,
        ];
        reorder_telemetry_right(&mut with_extra);
        assert_eq!(
            with_extra,
            vec![
                SegmentId::TokensIn,
                SegmentId::TokensOut,
                SegmentId::Cost,
                SegmentId::Quota,
                SegmentId::Context,
            ]
        );
    }

    /// The default `Write` mode has nothing to say, so hudr's sandbox segment
    /// stays off the row: neither its label nor its icon is drawn.
    #[test]
    fn a_plain_write_bar_carries_no_sandbox_segment() {
        let (spans, _) = render(
            &typed_from(&inputs(), &extras()),
            120,
            &facts(Some(&table("color = \"never\"\nicons = \"unicode\""))),
        );
        let rendered = text(&spans);

        assert!(
            !rendered.contains("Write"),
            "the write bar names no mode: {rendered}"
        );
        assert!(
            !rendered.contains('◈'),
            "and draws no sandbox icon: {rendered}"
        );
    }

    /// `--yolo` is the badge that warns: hudr's named `yellow` is the theme's
    /// warn colour, so the `Yolo` segment draws in it while `Jail` keeps the
    /// theme's sandbox colour — and a `palette.sandbox_fg` the reader set for
    /// the segment themselves wins over the warning.
    #[test]
    fn the_yolo_badge_warns_where_jail_keeps_the_sandbox_colour() {
        let theme = hudr::theme::Palette::for_preset(hudr::config::Config::default().theme);
        let badge_span = |mode: SandboxMode, label: &str, overrides: &toml::Value| {
            let inputs = StatusInputs {
                sandbox: Some(label),
                ..inputs()
            };
            let mut coloured = facts_in(mode, Some(overrides));
            coloured.depth = ColorDepth::TrueColor;
            let (spans, problems) = render(&typed_from(&inputs, &extras()), 120, &coloured);
            assert!(
                problems.is_empty(),
                "a good table is not an error: {problems:?}"
            );
            let badge = spans
                .iter()
                .find(|span| span.content.contains(label))
                .unwrap_or_else(|| panic!("the {label} badge is drawn: {spans:?}"));
            badge.style.fg
        };

        assert_eq!(
            badge_span(SandboxMode::None, "Yolo", &table("color = \"always\"")),
            Some(rat_color(theme.tasks)),
            "the unconfined badge warns"
        );
        assert_eq!(
            badge_span(SandboxMode::Jail, "Jail", &table("color = \"always\"")),
            Some(rat_color(theme.sandbox)),
            "jail keeps the theme's sandbox colour"
        );
        assert_eq!(
            badge_span(
                SandboxMode::None,
                "Yolo",
                &table("color = \"always\"\npalette.sandbox_fg = \"#123456\"")
            ),
            Some(ratatui::style::Color::Rgb(0x12, 0x34, 0x56)),
            "a colour the reader chose for the segment stays"
        );
    }

    /// A priced session with tokens and context renders its provider, model and
    /// context percentage, plus the quota and sub-agent counts it reported.
    /// Wide enough that hudr's truncation keeps every segment of the default
    /// layout: at 120 columns the git branch the payload now carries pushes
    /// the quota (its highest drop priority) off the row.
    #[test]
    fn the_bar_shows_the_model_provider_and_context_percentage() {
        let (text, problems) = line(Some(&table("color = \"never\"")), 160);

        assert!(
            problems.is_empty(),
            "a good table is not an error: {problems:?}"
        );
        assert!(text.contains("anthropic://"), "{text}");
        assert!(text.contains("claude-sonnet-4-6"), "{text}");
        assert!(text.contains("(90%)"), "context gauge: {text}");
        assert!(text.contains("requests 82%"), "quota window: {text}");
    }

    /// A reported zero sub-agent count draws hudr's robot with that zero; the
    /// count is known, so the segment does not disappear.
    #[test]
    fn a_reported_zero_draws_the_subagent_segment() {
        let extras = UsageExtras {
            subagents_running: 0,
            subagents_total: 0,
            ..extras()
        };
        let input = typed_from(&inputs(), &extras);
        let (spans, _) = render(&input, 120, &facts(Some(&table("color = \"never\""))));
        let rendered = text(&spans);

        assert!(rendered.contains("🤖 0"), "zero sub-agents: {rendered}");
        assert!(
            !rendered.contains("0/0"),
            "the default active_only label is the running count: {rendered}"
        );
    }

    /// A running background command draws hudr's background segment with its
    /// count; at zero the segment is gone.
    #[test]
    fn the_background_segment_follows_the_running_count() {
        let overrides = table("color = \"never\"");

        let running = typed_from(
            &StatusInputs {
                background_running: 2,
                ..inputs()
            },
            &extras(),
        );
        let (spans, _) = render(&running, 120, &facts(Some(&overrides)));
        let rendered = text(&spans);
        assert!(
            rendered.contains("\u{f085} 2"),
            "two background commands: {rendered}"
        );

        let idle = typed_from(&inputs(), &extras());
        let (spans, _) = render(&idle, 120, &facts(Some(&overrides)));
        let rendered = text(&spans);
        assert!(
            !rendered.contains('\u{f085}'),
            "nothing background is running: {rendered}"
        );
    }

    /// Cost is a segment of its own, off by default: it appears when the session
    /// has priced a call, and nothing says "$0.00" when it has not.
    #[test]
    fn cost_appears_only_when_priced() {
        let overrides = table(
            "color = \"never\"\n\
             layout.left = [\"model\", \"cost\"]\n\
             [segments.cost]\n\
             enabled = true\n",
        );
        let (priced, _) = line(Some(&overrides), 120);
        assert!(priced.contains("$0.42"), "{priced}");

        let inputs = inputs();
        let extras = UsageExtras {
            cost_usd: 0.0,
            ..extras()
        };
        let payload = hrdr_app::statusline_payload(&inputs, &extras);
        let input = input(&payload, &extras);
        let (unpriced, _) = render(&input, 120, &facts(Some(&overrides)));
        let unpriced = text(&unpriced);
        assert!(!unpriced.contains('$'), "{unpriced}");
    }

    /// The override table is layered over the loaded config, and a partial one
    /// replaces only the keys it names.
    #[test]
    fn an_override_table_changes_the_rendered_line() {
        let (whole, _) = line(Some(&table("color = \"never\"")), 120);
        assert!(
            whole.contains("proj"),
            "the default layout shows the dir: {whole}"
        );

        let (model_only, _) = line(
            Some(&table("color = \"never\"\nlayout.left = [\"model\"]")),
            120,
        );
        assert!(model_only.contains("claude-sonnet-4-6"), "{model_only}");
        assert!(
            !model_only.contains("proj"),
            "layout.left was replaced, not merged: {model_only}"
        );
        assert_ne!(whole, model_only);
    }

    /// hudr 0.8 renamed three config keys; hrdr passes `[hudr]` straight
    /// through, so an old name is refused with a message that names it and the
    /// new one — reported, with the bar still rendering from the config that
    /// loaded. There is no alias for the old names.
    #[test]
    fn an_old_hudr_config_key_is_refused_with_a_message_naming_it() {
        let (_, input) = typed();
        for (old, new) in [
            ("padding", "padding_cols"),
            ("fallback_width", "fallback_width_cols"),
        ] {
            let overrides = table(&format!("[layout]\n{old} = 4\n"));
            let (rendered, problems) = render(&input, 120, &facts(Some(&overrides)));
            let [problem] = problems.as_slice() else {
                panic!("{old} is refused once: {problems:?}");
            };
            assert!(problem.contains(old), "the message names {old}: {problem}");
            assert!(
                problem.contains(new),
                "the message gives the new name {new}: {problem}"
            );
            assert!(!rendered.is_empty(), "the bar still renders");
        }

        let overrides = table("[segments.dir]\nmax_width = 6\n");
        let (rendered, problems) = render(&input, 120, &facts(Some(&overrides)));
        let [problem] = problems.as_slice() else {
            panic!("max_width is refused once: {problems:?}");
        };
        assert!(problem.contains("max_width"), "{problem}");
        assert!(problem.contains("max_width_cols"), "{problem}");
        assert!(!rendered.is_empty(), "the bar still renders");
    }

    /// An ASCII frame limits the loaded config to ASCII, last of all: hudr's
    /// own file keeps `icons = "none"` (none is not switched back on), while a
    /// `[hudr]` table asking for nerd icons gives way to the frame's limit.
    #[test]
    fn an_ascii_frame_limits_the_loaded_config_to_ascii_last() {
        let dir = tempfile::tempdir().unwrap();
        let nerd = dir.path().join("nerd.toml");
        std::fs::write(&nerd, "color = \"never\"\n").unwrap();
        let none = dir.path().join("none.toml");
        std::fs::write(&none, "icons = \"none\"\ncolor = \"never\"\n").unwrap();
        let (_, input) = typed();
        let mut ascii = facts(None);
        ascii.glyphs = Glyphs::Ascii;

        let (nerd_spans, _) = render_with(&input, 120, &ascii, Some(&nerd));
        let nerd_line = text(&nerd_spans);
        assert!(
            nerd_line.contains("mdl:"),
            "the ASCII limit draws hudr's ASCII model icon: {nerd_line}"
        );
        // Where a text is cut to fit, only the ellipsis is not ASCII.
        assert!(
            nerd_line.replace('…', "").is_ascii(),
            "nothing but ASCII reaches an ASCII frame: {nerd_line}"
        );

        let (off_spans, problems) = render_with(&input, 120, &ascii, Some(&none));
        assert!(
            problems.is_empty(),
            "a good config file is not an error: {problems:?}"
        );
        let off_line = text(&off_spans);
        assert!(
            !off_line.contains("mdl:"),
            "icons = none must stay off through the limit: {off_line}"
        );

        // The `[hudr]` table wins for the keys it sets, as for every other
        // key: its nerd icons are lowered by the same last limit.
        let mut with_table = ascii;
        with_table.overrides = Some(Arc::new(table("icons = \"nerd\"")));
        let (table_spans, _) = render_with(&input, 120, &with_table, Some(&none));
        let table_line = text(&table_spans);
        assert!(
            table_line.contains("mdl:"),
            "[hudr] icons beats the file's none: {table_line}"
        );
        assert!(
            table_line.replace('…', "").is_ascii(),
            "the frame's limit still applies last: {table_line}"
        );
    }

    /// hrdr's own `[hudr]` table asking for no icons stays iconless on an
    /// ASCII frame: the frame's limit lowers what is richer, it never switches
    /// an explicit `none` back on.
    #[test]
    fn a_tables_icons_none_stays_off_on_an_ascii_frame() {
        let (_, input) = typed();
        let mut ascii = facts(Some(&table("icons = \"none\"")));
        ascii.glyphs = Glyphs::Ascii;

        let (spans, problems) = render(&input, 120, &ascii);
        assert!(
            problems.is_empty(),
            "a good table is not an error: {problems:?}"
        );
        let rendered = text(&spans);
        assert!(!rendered.contains("mdl:"), "no model icon: {rendered}");
        assert!(
            rendered.replace('…', "").is_ascii(),
            "nothing but ASCII reaches an ASCII frame: {rendered}"
        );
    }

    /// The status row is one row: a layout hudr spreads over several lines
    /// gives its first line here, and the rest is not drawn.
    #[test]
    fn only_the_first_line_of_a_multiline_layout_is_drawn() {
        let overrides = table("color = \"never\"\nlayout.preset = \"two-line\"");
        let (rendered, problems) = line(Some(&overrides), 120);

        assert!(
            problems.is_empty(),
            "a good table is not an error: {problems:?}"
        );
        assert!(
            rendered.contains("proj"),
            "line one of the two-line preset is the workspace row: {rendered}"
        );
        assert!(
            !rendered.contains("claude-sonnet-4-6"),
            "line two stays undrawn: {rendered}"
        );
    }

    /// A colourless frame pins hudr's colour off even where the `[hudr]` table
    /// asks for colour; with a colour depth of its own the table's choice and
    /// a segment's bold reach the spans as ratatui styles.
    #[test]
    fn a_colourless_frame_pins_hudrs_colour_off() {
        let overrides = table("color = \"always\"\n[segments.dir]\nbold = true");
        let (_, input) = typed();

        let mut none = facts(Some(&overrides));
        none.depth = ColorDepth::None;
        let (plain, _) = render(&input, 120, &none);
        assert!(
            plain
                .iter()
                .all(|span| span.style.fg.is_none() && span.style.bg.is_none()),
            "no colour survives a colourless frame: {plain:?}"
        );

        let mut coloured = facts(Some(&overrides));
        coloured.depth = ColorDepth::TrueColor;
        let (rich, _) = render(&input, 120, &coloured);
        assert!(
            rich.iter()
                .any(|span| matches!(span.style.fg, Some(ratatui::style::Color::Rgb(..)))),
            "a colour depth keeps the table's colour: {rich:?}"
        );
        assert!(
            rich.iter().any(|span| {
                span.style
                    .add_modifier
                    .contains(ratatui::style::Modifier::BOLD)
            }),
            "a segment's bold reaches the spans: {rich:?}"
        );
    }

    /// The frame's colour depth decides hudr's `auto`: `auto` would ask the
    /// environment itself, which may say less than the frame resolved (hrdr's
    /// `color = "always"` under `$NO_COLOR`), so the row would be the one thing
    /// on screen without colour. A mode hudr's file or `[hudr]` named stays,
    /// except at depth `None`, where the frame strips colour whatever anything
    /// asked for.
    #[test]
    fn the_frames_depth_decides_hudrs_auto_colour() {
        assert_eq!(
            frame_color(ColorDepth::TrueColor, ColorMode::Auto),
            ColorMode::Always
        );
        assert_eq!(
            frame_color(ColorDepth::Ansi256, ColorMode::Auto),
            ColorMode::Ansi256
        );
        assert_eq!(
            frame_color(ColorDepth::Ansi16, ColorMode::Auto),
            ColorMode::Ansi256
        );
        assert_eq!(
            frame_color(ColorDepth::None, ColorMode::Auto),
            ColorMode::Never
        );

        // None overrides any other value.
        assert_eq!(
            frame_color(ColorDepth::None, ColorMode::Always),
            ColorMode::Never
        );
        assert_eq!(
            frame_color(ColorDepth::None, ColorMode::Ansi256),
            ColorMode::Never
        );

        // An explicit colour in hudr's file or `[hudr]` stays otherwise.
        assert_eq!(
            frame_color(ColorDepth::TrueColor, ColorMode::Never),
            ColorMode::Never
        );
        assert_eq!(
            frame_color(ColorDepth::TrueColor, ColorMode::Ansi256),
            ColorMode::Ansi256
        );
        assert_eq!(
            frame_color(ColorDepth::Ansi16, ColorMode::Always),
            ColorMode::Always
        );
    }

    /// An `auto` colour reaches the spans as the frame's depth, whatever the
    /// environment hudr's `auto` would have read: the row is painted with the
    /// rest of the frame.
    #[test]
    fn an_auto_colour_follows_the_frames_depth() {
        let (_, input) = typed();
        let mut coloured = facts(None);
        coloured.depth = ColorDepth::TrueColor;
        let (spans, _) = render(&input, 120, &coloured);

        assert!(
            spans
                .iter()
                .any(|span| matches!(span.style.fg, Some(ratatui::style::Color::Rgb(..)))),
            "an auto colour at the frame's depth paints: {spans:?}"
        );
    }

    /// A rejected override table is reported, and the bar still renders from the
    /// config that was loaded (the defaults here).
    #[test]
    fn a_bad_override_reports_an_error_and_still_renders_the_file_config() {
        let (rendered, problems) = line(Some(&table("theme = { name = \"nord\" }")), 120);
        let [problem] = problems.as_slice() else {
            panic!("a bad override table is reported: {problems:?}");
        };
        assert!(problem.contains("theme"), "{problem}");

        assert!(rendered.contains("proj"), "default layout: {rendered}");
        assert!(rendered.contains("claude-sonnet-4-6"), "{rendered}");
    }

    /// A `[hudr]` value that is no table is refused with one message saying
    /// so, and the row still draws from the config that loaded.
    #[test]
    fn a_hudr_value_that_is_no_table_is_refused_with_one_message() {
        let (_, input) = typed();
        let not_a_table = toml::Value::String("nope".into());

        let (spans, problems) = render(&input, 120, &facts(Some(&not_a_table)));
        let [problem] = problems.as_slice() else {
            panic!("a non-table is refused once: {problems:?}");
        };
        assert!(problem.contains("must be a table"), "{problem}");

        let rendered = text(&spans);
        assert!(!rendered.is_empty(), "the row still draws");
        assert!(rendered.contains("claude-sonnet-4-6"), "{rendered}");
    }

    /// The width is the terminal's: a narrow bar is truncated, not wrapped into
    /// rows the one-row status line would drop.
    #[test]
    fn a_narrow_width_truncates_the_line() {
        let (wide, _) = line(Some(&table("color = \"never\"")), 120);
        let (narrow, _) = line(Some(&table("color = \"never\"")), 24);

        assert!(!narrow.is_empty(), "{narrow:?}");
        assert!(width(&narrow) <= 24, "{narrow:?} is wider than 24 cells");
        assert!(narrow.len() < wide.len(), "narrow: {narrow:?}");
    }

    /// No hudr config file (the test environment's `$HOME` is a sandbox) is the
    /// ordinary case: hudr's defaults render the bar.
    #[test]
    fn defaults_render_without_a_hudr_config_file() {
        let (rendered, problems) = line(None, 120);

        assert!(
            problems.is_empty(),
            "no config file is not an error: {problems:?}"
        );
        assert!(rendered.contains("claude-sonnet-4-6"), "{rendered}");
    }

    /// The typed input with `extras`' quota replaced by `pools`' buckets.
    fn typed_with_pools(pools: &[hrdr_app::QuotaPool]) -> HudInput {
        let extras = UsageExtras {
            quota: hrdr_app::quota_from_pools(pools, 0),
            ..extras()
        };
        typed_from(&inputs(), &extras)
    }

    fn weekly_pool(id: &str, used_pct: f64) -> hrdr_app::QuotaPool {
        hrdr_app::QuotaPool {
            id: id.to_string(),
            label: None,
            description: None,
            url: None,
            state: Some(hrdr_app::QuotaPoolState::Available),
            meters: vec![hrdr_app::QuotaMeter {
                id: "seven_day".to_string(),
                used_pct: Some(used_pct),
                ..Default::default()
            }],
        }
    }

    /// Two pools with the same meter id both reach hudr's bar: the first by its
    /// meter id, the second as `pool/meter`, each labelled by its key.
    #[test]
    fn pools_sharing_a_meter_id_each_draw_a_quota_window() {
        let input = typed_with_pools(&[weekly_pool("plan", 60.0), weekly_pool("opus", 90.0)]);
        let overrides = table(
            "color = \"never\"\nicons = \"none\"\n\
             [layout]\nleft = [\"quota\"]\nright = []\n",
        );
        let (spans, problems) = render(&input, 120, &facts(Some(&overrides)));
        let rendered = text(&spans);

        assert!(
            problems.is_empty(),
            "a good table is not an error: {problems:?}"
        );
        assert!(rendered.contains("opus/seven_day 10%"), "{rendered}");
        assert!(rendered.contains("seven_day 40%"), "{rendered}");
    }

    /// hudr's quota gauge is set through hrdr's `[hudr]` table like any other
    /// hudr key: `[segments.quota] gauge = "used"` is accepted and changes how
    /// the gauge fills while the text, which tracks what is left, stays. Drawn
    /// with a colour depth, because the gauge's fill is colour: with the
    /// frame's `never` there is no fill to tell the two settings apart by.
    #[test]
    fn the_hudr_table_sets_the_quota_gauge() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "").unwrap();
        let input = typed_with_pools(&[weekly_pool("plan", 20.0)]);
        let base = "color = \"always\"\nicons = \"none\"\n\
                    [layout]\nleft = [\"quota\"]\nright = []\n";
        let gauge_facts = |overrides: toml::Value| Facts {
            overrides: Some(Arc::new(overrides)),
            glyphs: Glyphs::Unicode,
            depth: ColorDepth::TrueColor,
            sandbox: SandboxMode::Write,
        };

        let (remaining, problems) =
            render_with(&input, 120, &gauge_facts(table(base)), Some(&config));
        assert!(
            problems.is_empty(),
            "a good table is not an error: {problems:?}"
        );
        let used_table = table(&format!("{base}[segments.quota]\ngauge = \"used\"\n"));
        let (used, problems) = render_with(&input, 120, &gauge_facts(used_table), Some(&config));
        assert!(problems.is_empty(), "hudr accepts the gauge key");

        assert!(text(&remaining).contains("seven_day 80%"), "{remaining:?}");
        assert_eq!(text(&remaining), text(&used), "the text is the same");
        assert_ne!(remaining, used, "the gauge fills the other way");
    }
}
