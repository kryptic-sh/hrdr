//! The embedded hudr status bar: the status-line payload as hudr's typed input,
//! rendered by hudr's own renderer and parsed back into ratatui spans.
//!
//! This is the in-process half of the native path in plan 05: no JSON round trip
//! and no child process. The configuration is hudr's own
//! (`~/.config/hudr/config.toml`), layered with hrdr's `[hudr]` table supplied by
//! the caller; hudr owns the schema and the merge, so a partial table changes
//! only the keys it names. Nothing is cached here — the caller decides when a
//! rendered line is stale.

use hrdr_app::{ColorDepth, Glyphs, StatusLinePayload, UsageExtras};
use hudr::state::{
    HarnessKind, HudInput, HudState, RawContextWindow, RawCost, RawEffort, RawModel, RawQuotaEntry,
    RawSandbox, RawSubagent, RawVim,
};
use ratatui::text::Span;

/// The status-line payload as hudr's typed input.
///
/// The fields [`StatusLinePayload`] serialises for a custom `statusline_command`,
/// typed instead of encoded: [`HudState::from_input`] then derives the same state
/// hudr's JSON ingester would from that document, without the round trip — except
/// the payload's `ttft` and its `branch` fallback, which are not mapped: hudr's
/// TTFT segment stays empty (it is off by default) and the branch is resolved from
/// the same cwd. A figure the payload does not carry stays `None` rather than
/// becoming zero, so hudr shows "unknown" instead of "free"; the background count
/// is written only when nonzero, since hudr reads an absent count as the same zero.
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
    input.subagents = Some(subagents(
        payload.subagents_running,
        payload.subagents_total,
    ));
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
    input
}

/// hrdr's `[hudr]` table with the frame's glyph and colour decisions folded in.
///
/// An ASCII frame pins the bar to `icons = "ascii"`, and a `None` depth pins it
/// to `color = "never"`, so hudr's own config cannot re-introduce glyphs or
/// colour the final pass would have to strip. At [`ColorDepth::Ansi16`] hudr
/// keeps its own depth: the pass maps its cells like the theme's.
///
/// A table that already resolved the icons to `none` keeps it: those glyphs are
/// off on purpose, and the pin must not switch them back on. [`render`] applies
/// the same rule to hudr's own config file.
///
/// With no `[hudr]` table at all, one is synthesised for exactly those keys.
/// hudr is the default renderer and draws Nerd-Font icons out of its defaults,
/// so leaving it alone would put PUA runes in an ASCII frame for the `?` fallback
/// to eat. Nothing is fabricated when the frame decides neither key. An existing
/// table keeps every other key, and a `[hudr]` value that is not a table is
/// returned untouched for hudr to reject and report.
pub(crate) fn overrides(
    base: Option<&toml::Value>,
    glyphs: Glyphs,
    depth: ColorDepth,
) -> Option<toml::Value> {
    let mut table = match base {
        Some(value) => match value.as_table() {
            Some(table) => table.clone(),
            None => return Some(value.clone()),
        },
        None => toml::map::Map::new(),
    };
    let icons_off = table.get("icons").and_then(toml::Value::as_str) == Some("none");
    if glyphs.is_ascii() && !icons_off {
        table.insert("icons".to_string(), toml::Value::String("ascii".into()));
    }
    if depth == ColorDepth::None {
        table.insert("color".to_string(), toml::Value::String("never".into()));
    }
    if base.is_none() && table.is_empty() {
        return None;
    }
    Some(toml::Value::Table(table))
}

/// Render `input` through hudr, in the user's config layered with `overrides`
/// (hrdr's own `[hudr]` table), and parse the ANSI result into spans.
///
/// The second half of the result is a message when the override table was
/// rejected, for the caller to show beside the bar. The bar itself still renders
/// from the loaded config — [`hudr::config::Config::apply_value`] only assigns
/// after the whole table merged and validated, so a bad table leaves it
/// untouched — and a config file that cannot be read or parsed falls back to
/// hudr's defaults, also with its message.
pub(crate) fn render(
    input: &HudInput,
    overrides: Option<&toml::Value>,
    width: u16,
    jailed: bool,
) -> (Vec<Span<'static>>, Option<String>) {
    render_with(
        input,
        overrides,
        width,
        hudr::paths::hudr_config_path(None).as_deref(),
        jailed,
    )
}

/// [`render`] against an explicit hudr config path, so a test can drive a config
/// file of its own instead of moving `$HUDR_CONFIG`/`$HOME` for every test in
/// the process.
fn render_with(
    input: &HudInput,
    overrides: Option<&toml::Value>,
    width: u16,
    path: Option<&std::path::Path>,
    jailed: bool,
) -> (Vec<Span<'static>>, Option<String>) {
    let (mut config, mut problem) = match hudr::config::Config::load_from(path) {
        Ok((config, _)) => (config, None),
        Err(err) => (hudr::config::Config::default(), Some(err.to_string())),
    };
    let overrides = overrides.map(|overrides| unpinned(overrides, config.icons));
    if let Some(overrides) = overrides.as_ref()
        && let Err(err) = config.apply_value(overrides)
    {
        problem = Some(err.to_string());
    }
    // Jail gets hudr's own sandbox segment beside the context gauge, but only
    // where no layout was chosen: any `layout` key, `layout.mode` included,
    // counts as the user's own layout — theirs is theirs to place. hudr ships
    // the segment off, so jail switches it on with the layout entry.
    if jailed
        && config.layout == hudr::config::LayoutConfig::default()
        && !overrides
            .as_ref()
            .and_then(toml::Value::as_table)
            .is_some_and(|table| table.contains_key("layout"))
    {
        let after_ctx = config
            .layout
            .left
            .iter()
            .position(|id| *id == hudr::config::SegmentId::Context)
            .map_or(config.layout.left.len(), |idx| idx + 1);
        config
            .layout
            .left
            .insert(after_ctx, hudr::config::SegmentId::Sandbox);
        config.segments.sandbox.style_cfg.enabled = true;
    }
    let options = config.ingest_options(Some(HarnessKind::Hrdr));
    let state = HudState::from_input(input, &options);
    let ansi = hudr::render::render(&state, &config, Some(width));
    (crate::ansi::parse_line(&ansi), problem)
}

/// `overrides` without the frame's `icons` pin when hudr's own config resolved
/// the icons to `none`: a user who turned them off gets no icons on a `TERM=dumb`
/// console either. Any other resolved mode keeps the pin, which is what stops
/// hudr's Nerd-Font default reaching an ASCII frame.
///
/// The file's `none` therefore wins over both the pin and an `icons` value in
/// hrdr's own `[hudr]` table: a config that says "icons off" and "icons ascii"
/// at once is contradictory, and "off" is the reading that cannot put a rune
/// the terminal cannot draw back on screen.
fn unpinned(overrides: &toml::Value, icons: hudr::theme::IconMode) -> toml::Value {
    let mut overrides = overrides.clone();
    if icons == hudr::theme::IconMode::None
        && let Some(table) = overrides.as_table_mut()
        && table.get("icons").and_then(toml::Value::as_str) == Some("ascii")
    {
        table.remove("icons");
    }
    overrides
}

/// `value` as a non-empty owned string, or `None` when it is blank: hudr treats
/// a blank directory like an absent one, so sending `Some("")` would mean the
/// same and read as known.
fn non_empty(value: &str) -> Option<String> {
    (!value.trim().is_empty()).then(|| value.to_string())
}

/// hudr's sub-agent list from the payload's counts: the running ones first, the
/// rest idle, matching the list the payload serialises. The count is known even
/// at zero, so hudr always draws its segment with that count rather than hiding
/// it.
fn subagents(running: usize, total: usize) -> Vec<RawSubagent> {
    let idle = total.saturating_sub(running);
    let entry = |status: &str| RawSubagent {
        status: Some(status.to_string()),
    };
    let running = (0..running).map(|_| entry("running"));
    let idle = (0..idle).map(|_| entry("idle"));
    running.chain(idle).collect()
}

#[cfg(test)]
mod tests {
    use hrdr_agent::{RateLimitBucket, RateLimits};
    use hrdr_app::StatusInputs;
    use hudr::state::IngestOptions;

    use super::*;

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

    fn width(text: &str) -> usize {
        unicode_width::UnicodeWidthStr::width(text)
    }

    fn line(overrides: Option<&toml::Value>, at: u16) -> (String, Option<String>) {
        let (_, input) = typed();
        let (spans, problem) = render(&input, overrides, at, false);
        (text(&spans), problem)
    }

    /// Fill in the payload's fields and check hudr derives the payload's figures:
    /// this is the mapping `input` exists for. TTFT and the branch fallback are
    /// not mapped (see [`input`]).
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
        assert_eq!(state.ctx_used, Some(900));
        assert_eq!(state.ctx_window, Some(1000));
        assert_eq!(state.used_pct, Some(90.0));
        assert_eq!(
            state.compaction,
            Some(hudr::state::CompactionThreshold {
                enabled: true,
                trigger_tokens: 850,
            })
        );
        assert!(state.subagents_reported);
        assert_eq!(state.subagents_running, 1);
        assert_eq!(state.subagents_total, 2);
        assert_eq!(state.task_count, 3);
        assert_eq!(state.agent_state.as_deref(), Some("working"));
        assert_eq!(state.vim_mode.as_deref(), Some("normal"));
        assert_eq!(state.cost_usd, Some(0.42));
        assert_eq!(state.terminal_width, Some(120));
        // The two exceptions, asserted: neither the payload's `ttft` nor its
        // `branch` string is mapped, so hudr's TTFT stays empty and the branch
        // is resolved from the cwd — which does not exist here, so the
        // payload's "main" must not survive as a typed branch.
        assert_eq!(state.ttft_secs, None);
        assert!(state.branch.is_none());

        let [quota] = state.quotas.as_slice() else {
            panic!("expected one quota bucket, got {:?}", state.quotas);
        };
        assert_eq!(quota.bucket, "requests");
        assert_eq!(quota.remaining_fraction, 0.82);
        assert_eq!(quota.reset_in_seconds, Some(340));
    }

    /// The payload's background count and its sub-agent counts reach hudr's
    /// state. A zero sub-agent count is still reported: the list is known and
    /// empty, not missing.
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
        assert!(state.subagents_reported);
        assert_eq!((state.subagents_running, state.subagents_total), (0, 0));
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
        assert!(state.subagents_reported);
        assert_eq!(state.subagents_total, 0);
        assert_eq!(state.task_count, 0);
    }

    /// A jailed session gets hudr's own sandbox segment on the bar — placed
    /// only where the user's config chose no layout of its own: a layout they
    /// set is theirs, and outside jail the segment has nothing to say.
    #[test]
    fn the_jailed_bar_carries_the_sandbox_segment() {
        let jailed_inputs = StatusInputs {
            sandbox: Some("Jail"),
            ..inputs()
        };
        let input = typed_from(&jailed_inputs, &extras());
        let base = table("color = \"never\"");

        let (jailed_spans, _) = render(&input, Some(&base), 120, true);
        let jailed = text(&jailed_spans);
        assert!(
            jailed.contains("Jail"),
            "the segment draws the mode: {jailed}"
        );

        let (free_spans, _) = render(&input, Some(&base), 120, false);
        let free = text(&free_spans);
        assert!(!free.contains("Jail"), "outside jail: {free}");

        let own = table("color = \"never\"\nlayout.left = [\"model\"]");
        let (own_spans, _) = render(&input, Some(&own), 120, true);
        let own = text(&own_spans);
        assert!(
            !own.contains("Jail"),
            "a layout the user set is not added to: {own}"
        );
    }

    /// A priced session with tokens and context renders its provider, model and
    /// context percentage, plus the quota and sub-agent counts it reported.
    #[test]
    fn the_bar_shows_the_model_provider_and_context_percentage() {
        let (text, problem) = line(Some(&table("color = \"never\"")), 120);

        assert_eq!(problem, None, "a good table is not an error");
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
        let (spans, _) = render(&input, Some(&table("color = \"never\"")), 120, false);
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
        let (spans, _) = render(&running, Some(&overrides), 120, false);
        let rendered = text(&spans);
        assert!(
            rendered.contains("\u{f085} 2"),
            "two background commands: {rendered}"
        );

        let idle = typed_from(&inputs(), &extras());
        let (spans, _) = render(&idle, Some(&overrides), 120, false);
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
        let (unpriced, _) = render(&input, Some(&overrides), 120, false);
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

    /// An ASCII frame pins hudr's `icons`, a `None` depth pins its `color`, and
    /// every other key in the user's table is carried through untouched.
    #[test]
    fn ascii_and_no_colour_fold_into_an_existing_override_table() {
        let base = table("layout.left = [\"model\"]\nicons = \"nerd\"");
        let folded =
            overrides(Some(&base), Glyphs::Ascii, ColorDepth::None).expect("a table stays a table");
        let folded = folded.as_table().expect("a table");

        assert_eq!(folded["icons"].as_str(), Some("ascii"));
        assert_eq!(folded["color"].as_str(), Some("never"));
        assert_eq!(
            folded["layout"], base["layout"],
            "keys the frame has no opinion on are carried through"
        );
    }

    /// The fold is conditional: Unicode/truecolour leaves the table exactly as
    /// it was, and an ASCII frame at 16 colours takes hudr's own depth (only
    /// `None` forces `color = "never"`).
    #[test]
    fn the_hudr_fold_only_names_what_the_frame_decides() {
        let base = table("layout.left = [\"model\"]\nicons = \"nerd\"\ncolor = \"256\"");
        assert_eq!(
            overrides(Some(&base), Glyphs::Unicode, ColorDepth::TrueColor),
            Some(base.clone())
        );

        let folded = overrides(Some(&base), Glyphs::Ascii, ColorDepth::Ansi16)
            .expect("a table stays a table");
        let folded = folded.as_table().expect("a table");
        assert_eq!(folded["icons"].as_str(), Some("ascii"));
        assert_eq!(
            folded["color"].as_str(),
            Some("256"),
            "hudr keeps its own depth at 16 colours; the frame pass maps its cells"
        );
    }

    /// A user who set hudr's icons to `none` in hrdr's own `[hudr]` table keeps
    /// them off: the frame's ASCII pin must not switch them back on.
    #[test]
    fn a_users_icons_none_is_not_overwritten_by_the_pin() {
        let base = table("icons = \"none\"\ncolor = \"never\"");
        let folded = overrides(Some(&base), Glyphs::Ascii, ColorDepth::Ansi16)
            .expect("a table stays a table");
        let folded = folded.as_table().expect("a table");
        assert_eq!(
            folded["icons"].as_str(),
            Some("none"),
            "an explicit icons = none survives the ASCII pin"
        );
    }

    /// hudr's own config turning the icons off survives the pin too: the bar
    /// draws no icon glyph even where the frame resolves to ASCII.
    #[test]
    fn a_hudr_config_with_icons_off_keeps_the_bar_iconless() {
        let dir = tempfile::tempdir().unwrap();
        let none = dir.path().join("none.toml");
        std::fs::write(&none, "icons = \"none\"\ncolor = \"never\"\n").unwrap();
        let ascii = dir.path().join("ascii.toml");
        std::fs::write(&ascii, "icons = \"ascii\"\ncolor = \"never\"\n").unwrap();

        let (_, input) = typed();
        let pinned =
            overrides(None, Glyphs::Ascii, ColorDepth::None).expect("the frame decides both keys");

        let (pinned_spans, _) = render_with(&input, Some(&pinned), 120, Some(&ascii), false);
        let pinned_line = text(&pinned_spans);
        assert!(
            pinned_line.contains("mdl:"),
            "the ASCII pin draws hudr's ASCII model icon: {pinned_line}"
        );

        let (off_spans, problem) = render_with(&input, Some(&pinned), 120, Some(&none), false);
        assert_eq!(problem, None, "a good config file is not an error");
        let off_line = text(&off_spans);
        assert!(
            !off_line.contains("mdl:"),
            "icons = none must stay off through the pin: {off_line}"
        );
    }

    /// No table is synthesised for exactly the keys the frame decides, nothing is
    /// fabricated when it decides neither, and a non-table value is hudr's own
    /// error to report — left untouched.
    #[test]
    fn a_missing_table_is_synthesised_for_the_frames_keys_only() {
        let folded =
            overrides(None, Glyphs::Ascii, ColorDepth::None).expect("the frame decides both keys");
        let folded = folded.as_table().expect("a table");
        assert_eq!(folded["icons"].as_str(), Some("ascii"));
        assert_eq!(folded["color"].as_str(), Some("never"));

        let icons_only =
            overrides(None, Glyphs::Ascii, ColorDepth::Ansi16).expect("the frame decides glyphs");
        let icons_only = icons_only.as_table().expect("a table");
        assert_eq!(icons_only["icons"].as_str(), Some("ascii"));
        assert!(
            icons_only.get("color").is_none(),
            "the frame has no opinion on hudr's depth at 16 colours"
        );

        assert_eq!(
            overrides(None, Glyphs::Unicode, ColorDepth::TrueColor),
            None,
            "nothing to pin is not a table to fabricate"
        );

        let not_a_table = toml::Value::String("nope".into());
        assert_eq!(
            overrides(Some(&not_a_table), Glyphs::Ascii, ColorDepth::None),
            Some(not_a_table)
        );
    }

    /// A rejected override table is reported, and the bar still renders from the
    /// config that was loaded (the defaults here).
    #[test]
    fn a_bad_override_reports_an_error_and_still_renders_the_file_config() {
        let (rendered, problem) = line(Some(&table("theme = { name = \"nord\" }")), 120);
        let problem = problem.expect("a bad override table is reported");
        assert!(problem.contains("theme"), "{problem}");

        assert!(rendered.contains("proj"), "default layout: {rendered}");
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
        let (rendered, problem) = line(None, 120);

        assert_eq!(problem, None, "no config file is not an error");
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
        let (spans, problem) = render(&input, Some(&overrides), 120, false);
        let rendered = text(&spans);

        assert_eq!(problem, None, "a good table is not an error");
        assert!(rendered.contains("opus/seven_day 10%"), "{rendered}");
        assert!(rendered.contains("seven_day 40%"), "{rendered}");
    }

    /// hudr 0.5's quota gauge is set through hrdr's `[hudr]` table like any
    /// other hudr key: `[segments.quota] gauge = "used"` is accepted and changes
    /// how the gauge fills while the text, which tracks what is left, stays.
    #[test]
    fn the_hudr_table_sets_the_quota_gauge() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "").unwrap();
        let input = typed_with_pools(&[weekly_pool("plan", 20.0)]);
        let base = "color = \"always\"\nicons = \"none\"\n\
                    [layout]\nleft = [\"quota\"]\nright = []\n";

        let (remaining, problem) =
            render_with(&input, Some(&table(base)), 120, Some(&config), false);
        assert_eq!(problem, None, "a good table is not an error");
        let used_table = table(&format!("{base}[segments.quota]\ngauge = \"used\"\n"));
        let (used, problem) = render_with(&input, Some(&used_table), 120, Some(&config), false);
        assert_eq!(problem, None, "hudr accepts the gauge key");

        assert!(text(&remaining).contains("seven_day 80%"), "{remaining:?}");
        assert_eq!(text(&remaining), text(&used), "the text is the same");
        assert_ne!(remaining, used, "the gauge fills the other way");
    }
}
