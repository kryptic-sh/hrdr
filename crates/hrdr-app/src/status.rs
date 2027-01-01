//! Shared status-bar content: which sections exist, their text, their drop
//! priority, and their color roles. Layout is the frontend's job — the TUI fits
//! sections to the terminal width (truncate/wrap per [`crate::StatusBarMode`])
//! — and each maps [`StatusRole`]s onto its own theme.

use crate::fmt_count;

/// Semantic color role of a status run — frontends map these to theme colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusRole {
    /// Working-directory name (user accent).
    Dir,
    /// Git branch (success green).
    Branch,
    /// Session input tokens (accent).
    TokensIn,
    /// Session output tokens (secondary accent).
    TokensOut,
    /// The filled part of the context gauge (inverted text on the level color).
    CtxFill(CtxLevel),
    /// The unfilled part of the context gauge (text on a faint background).
    CtxRest,
    /// Plain context count when the window size is unknown (warn).
    CtxPlain,
    /// Provider name, shown before the model (muted).
    Provider,
    /// Model name (default foreground).
    Model,
    /// Reasoning-effort label (warn).
    Effort,
    /// Time-to-first-token of the latest turn (muted).
    Ttft,
    /// The sandbox-confinement badge (inverted on the accent2 slot).
    Sandbox,
    /// The running background-command count (warn, clickable in the TUI).
    Background,
    /// Session name, right-aligned (inverted on the accent2 slot).
    Session,
}

/// Theme slot a semantic role colors from. A theme exposes these nine colors
/// (under its own field names); mapping slot → concrete color is the only
/// renderer-specific piece.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeSlot {
    User,
    Assistant,
    /// Secondary text, raised to readable contrast.
    Muted,
    /// Decoration nobody has to read.
    Faint,
    Warn,
    Success,
    Error,
    Accent,
    Accent2,
}

/// Renderer-agnostic style spec: which theme slots to paint with. `fg: None`
/// means inverted text (black) over `bg` — used by the context-gauge fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoleStyle {
    pub fg: Option<ThemeSlot>,
    pub bg: Option<ThemeSlot>,
    pub bold: bool,
}

impl RoleStyle {
    const fn fg(slot: ThemeSlot) -> Self {
        Self {
            fg: Some(slot),
            bg: None,
            bold: false,
        }
    }
}

/// The one place the status-bar color semantics live — frontends resolve the
/// returned slots against their theme instead of re-deciding role → color.
pub fn status_role_style(role: StatusRole) -> RoleStyle {
    match role {
        StatusRole::Dir => RoleStyle::fg(ThemeSlot::User),
        StatusRole::Branch => RoleStyle::fg(ThemeSlot::Success),
        StatusRole::TokensIn => RoleStyle::fg(ThemeSlot::Accent),
        StatusRole::TokensOut => RoleStyle::fg(ThemeSlot::Accent2),
        StatusRole::CtxFill(level) => RoleStyle {
            fg: None,
            bg: Some(ctx_level_slot(level)),
            bold: true,
        },
        StatusRole::CtxRest => RoleStyle {
            fg: Some(ThemeSlot::Assistant),
            bg: Some(ThemeSlot::Faint),
            bold: false,
        },
        StatusRole::CtxPlain => RoleStyle::fg(ThemeSlot::Warn),
        StatusRole::Provider => RoleStyle::fg(ThemeSlot::Muted),
        StatusRole::Model => RoleStyle::fg(ThemeSlot::Assistant),
        StatusRole::Effort => RoleStyle::fg(ThemeSlot::Warn),
        StatusRole::Ttft => RoleStyle::fg(ThemeSlot::Muted),
        // A badge: inverted (black) text on a filled accent background — same
        // treatment as the session badge.
        StatusRole::Sandbox => RoleStyle {
            fg: None,
            bg: Some(ThemeSlot::Accent2),
            bold: false,
        },
        // Attention, not alarm: a command running detached is a thing you may
        // want to look at, not a failure.
        StatusRole::Background => RoleStyle::fg(ThemeSlot::Warn),
        // A badge: inverted (black) text on a filled accent background.
        StatusRole::Session => RoleStyle {
            fg: None,
            bg: Some(ThemeSlot::Accent2),
            bold: false,
        },
    }
}

/// The gauge-fill color slot for a context-usage level.
pub fn ctx_level_slot(level: CtxLevel) -> ThemeSlot {
    match level {
        CtxLevel::Ok => ThemeSlot::Success,
        CtxLevel::Warn => ThemeSlot::Warn,
        CtxLevel::Critical => ThemeSlot::Error,
    }
}

/// Diff-line coloring semantics (additions green, deletions red, hunk headers
/// in the user accent, file headers/context muted) — shared with
/// [`crate::classify_diff_line`].
pub fn diff_kind_slot(kind: crate::DiffLineKind) -> ThemeSlot {
    match kind {
        crate::DiffLineKind::FileAdd => ThemeSlot::Success,
        crate::DiffLineKind::FileRemove => ThemeSlot::Error,
        crate::DiffLineKind::Hunk => ThemeSlot::User,
        crate::DiffLineKind::Add => ThemeSlot::Success,
        crate::DiffLineKind::Remove => ThemeSlot::Error,
        crate::DiffLineKind::Meta => ThemeSlot::Muted,
    }
}

/// How full the context window is, for the gauge's fill color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtxLevel {
    /// Comfortable (green).
    Ok,
    /// Getting close to the auto-compact threshold (amber: from
    /// [`CTX_WARN_PERCENT`] of that threshold, or with auto-compaction off from
    /// [`CTX_WARN_WINDOW_PERCENT`] of the window).
    Warn,
    /// At/over the auto-compact threshold (red).
    Critical,
}

/// Where the amber band starts, as a percentage of the red line
/// ([`StatusInputs::auto_compact_at`]) while auto-compaction is on.
///
/// A fraction of the window fixed in code would put the amber band on top of
/// the red one under the default `auto_compact_size` (70% of the window), so the
/// gauge would only ever show two bands; anchoring it to the red line keeps all
/// three reachable whatever threshold the agent resolves.
pub const CTX_WARN_PERCENT: u32 = 85;

/// Where the amber band starts with auto-compaction off, as a percentage of the
/// context window: no red line is in force to anchor it to — the agent still
/// publishes a threshold, but nothing enforces it — so the band stays where it
/// sat before the gauge followed the agent's threshold.
pub const CTX_WARN_WINDOW_PERCENT: u32 = 70;

/// One styled run of text within a status section.
#[derive(Debug, Clone)]
pub struct StatusRun {
    pub text: String,
    pub role: StatusRole,
}

/// The context gauge's raw data, for a frontend that can draw a real progress
/// bar instead of the character-cell fill the text runs encode.
#[derive(Debug, Clone)]
pub struct CtxGauge {
    /// Fill fraction, `0.0..=1.0`.
    pub frac: f64,
    pub level: CtxLevel,
    /// The gauge's label (`" 12.3k of 32k "`).
    pub label: String,
}

/// One status-bar section: a drop `priority` (higher = dropped first when the
/// TUI truncates) and its styled runs. `gauge` carries the context gauge's
/// raw data when this section is it — text frontends use the pre-split
/// fill/rest runs, pixel frontends draw a real bar from the gauge.
#[derive(Debug, Clone)]
pub struct StatusSeg {
    pub priority: u8,
    pub runs: Vec<StatusRun>,
    pub gauge: Option<CtxGauge>,
}

impl StatusSeg {
    fn one(priority: u8, text: String, role: StatusRole) -> Self {
        Self {
            priority,
            runs: vec![StatusRun { text, role }],
            gauge: None,
        }
    }
    /// Display width in characters.
    pub fn width(&self) -> usize {
        self.runs.iter().map(|r| r.text.chars().count()).sum()
    }
}

/// Everything the status bar shows, gathered by the frontend.
pub struct StatusInputs<'a> {
    /// Display working directory (the basename is shown).
    pub dir: &'a str,
    pub branch: Option<&'a str>,
    /// Session-cumulative prompt/completion tokens.
    pub tokens_in: usize,
    pub tokens_out: usize,
    /// Prompt tokens of the latest model call (context in use).
    pub ctx_used: usize,
    pub context_window: Option<u32>,
    /// Whether auto-compaction is enabled (the `auto_compact` toggle; `false`
    /// disables the red level).
    pub auto_compact_enabled: bool,
    /// Token buffer reserved below the window — the gauge's fallback red line is
    /// `context_window − compaction_reserved` when the agent has not published a
    /// resolved threshold ([`Self::auto_compact_at`]).
    pub compaction_reserved: u32,
    /// The token count the agent would actually compact at, resolved from its
    /// own policy. When set it overrides the `context_window − reserved` red
    /// line, so a configured `auto_compact_size` moves the gauge with it.
    pub auto_compact_at: Option<u32>,
    /// Active provider name, shown before the model when set.
    pub provider: Option<&'a str>,
    pub model: &'a str,
    /// Session name, right-aligned on the status bar (empty/None → no right side).
    pub session: Option<&'a str>,
    /// The sandbox-confinement badge label (`yolo` / `write` / `read only` /
    /// `jail`), shown next to the context gauge when set.
    pub sandbox: Option<&'a str>,
    /// Detached background commands (`BackgroundKind::Command`) still running —
    /// sub-agents are not counted. No section is rendered when zero.
    pub background_running: usize,
    pub effort: Option<&'a str>,
    /// Time-to-first-token of the latest turn, seconds.
    pub ttft: Option<f64>,
    /// Whether Nerd-font glyphs (folder/branch icons) may be used.
    pub nerd_icons: bool,
}

/// The status-bar badge label for a sandbox mode — the user-facing name of what
/// the agent's tools are confined to. Distinct from [`hrdr_tools::SandboxMode::as_str`]
/// (the canonical config spelling) on purpose: `none` reads as nothing on a bar,
/// and `read` is ambiguous next to a read-only *session*.
pub fn sandbox_label(mode: hrdr_tools::SandboxMode) -> &'static str {
    match mode {
        hrdr_tools::SandboxMode::None => "Yolo",
        hrdr_tools::SandboxMode::Write => "Write",
        hrdr_tools::SandboxMode::Read => "Read Only",
        hrdr_tools::SandboxMode::Jail => "Jail",
    }
}

/// Build the status sections in display order. Priorities (drop order under
/// truncation, highest first): ttft 6, effort 5, tokens 4, branch/background 3,
/// model 2, context 1, dir 0.
pub fn status_sections(i: &StatusInputs) -> Vec<StatusSeg> {
    let mut sections = Vec::new();

    // cwd basename + folder icon (Nerd glyphs only when the icon mode allows).
    let folder = if i.nerd_icons { "\u{f07b} " } else { "" };
    let branch_icon = if i.nerd_icons { "\u{e0a0} " } else { "" };
    // Both separators: on Windows a `C:\…\project` path has no `/` to split on,
    // so the whole path became the label — and being the highest-priority
    // section, it crowded every other one (the context gauge included) out of a
    // narrow bar.
    let dir_label = i
        .dir
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or(i.dir);
    sections.push(StatusSeg::one(
        0,
        format!(" {folder}{dir_label}"),
        StatusRole::Dir,
    ));
    if let Some(branch) = i.branch {
        sections.push(StatusSeg::one(
            3,
            format!("{branch_icon}{branch}"),
            StatusRole::Branch,
        ));
    }
    // Only when something is running: a zero count would be one more thing to
    // read on every bar, and its click target would open an empty panel.
    if i.background_running > 0 {
        sections.push(StatusSeg::one(
            3,
            format!(" bg {} ", i.background_running),
            StatusRole::Background,
        ));
    }
    sections.push(StatusSeg::one(
        4,
        format!("↑{}", fmt_count(i.tokens_in)),
        StatusRole::TokensIn,
    ));
    sections.push(StatusSeg::one(
        4,
        format!("↓{}", fmt_count(i.tokens_out)),
        StatusRole::TokensOut,
    ));
    // Context: a used/free gauge when the window is known, else a plain count.
    match i.context_window {
        Some(w) if w > 0 => {
            let frac = (i.ctx_used as f64 / w as f64).clamp(0.0, 1.0);
            // Fill color escalates with usage: green → amber → red at the
            // threshold the agent itself compacts at. The agent publishes the
            // resolved figure — the default 70% share and a configured
            // `auto_compact_size` alike — so the red line cannot drift from where
            // compaction actually fires; fall back to the context-full trigger
            // when it could not decide. Amber sits at CTX_WARN_PERCENT of that
            // line, so the three bands stay reachable whatever it resolves to.
            //
            // With auto-compaction off there is no red line in force — the
            // published figure is then a threshold nothing enforces — so the
            // amber band anchors to CTX_WARN_WINDOW_PERCENT of the window, where
            // it sat before the gauge followed the agent's threshold.
            let used_tokens = i.ctx_used as u32;
            let (critical_at, warn_at) = if i.auto_compact_enabled {
                let critical_at = i
                    .auto_compact_at
                    .unwrap_or_else(|| crate::compaction_trigger(w, i.compaction_reserved));
                (
                    Some(critical_at),
                    u64::from(critical_at) * u64::from(CTX_WARN_PERCENT) / 100,
                )
            } else {
                (
                    None,
                    u64::from(w) * u64::from(CTX_WARN_WINDOW_PERCENT) / 100,
                )
            };
            let level = if critical_at.is_some_and(|at| used_tokens >= at) {
                CtxLevel::Critical
            } else if u64::from(used_tokens) >= warn_at {
                CtxLevel::Warn
            } else {
                CtxLevel::Ok
            };
            let label = format!(" {} of {} ", fmt_count(i.ctx_used), fmt_count(w as usize));
            let chars: Vec<char> = label.chars().collect();
            let fill = ((frac * chars.len() as f64).round() as usize).min(chars.len());
            let used: String = chars[..fill].iter().collect();
            let free: String = chars[fill..].iter().collect();
            let mut runs = Vec::new();
            if !used.is_empty() {
                runs.push(StatusRun {
                    text: used,
                    role: StatusRole::CtxFill(level),
                });
            }
            if !free.is_empty() {
                runs.push(StatusRun {
                    text: free,
                    role: StatusRole::CtxRest,
                });
            }
            sections.push(StatusSeg {
                priority: 1,
                runs,
                gauge: Some(CtxGauge { frac, level, label }),
            });
        }
        _ => sections.push(StatusSeg::one(
            1,
            format!(" {} ctx ", fmt_count(i.ctx_used)),
            StatusRole::CtxPlain,
        )),
    }
    // The sandbox-confinement badge rides next to the context gauge, at the
    // same drop priority so the two leave the bar together under truncation.
    if let Some(label) = i.sandbox {
        sections.push(StatusSeg::one(1, format!(" {label} "), StatusRole::Sandbox));
    }
    // Provider + model share one section so they never split across a wrap or
    // get dropped independently under truncation.
    let mut model_runs = Vec::new();
    if let Some(provider) = i.provider {
        model_runs.push(StatusRun {
            text: provider.to_string(),
            role: StatusRole::Provider,
        });
        // `://`, not `/`: the status bar spells the identity exactly as every
        // input surface takes it (`--model`, `$HRDR_MODEL`, `model =` in
        // config.toml), so what you read is what you can paste back.
        model_runs.push(StatusRun {
            text: "://".to_string(),
            role: StatusRole::Provider,
        });
    }
    model_runs.push(StatusRun {
        text: i.model.to_string(),
        role: StatusRole::Model,
    });
    sections.push(StatusSeg {
        priority: 2,
        runs: model_runs,
        gauge: None,
    });
    if let Some(effort) = i.effort {
        sections.push(StatusSeg::one(5, effort.to_string(), StatusRole::Effort));
    }
    if let Some(secs) = i.ttft {
        sections.push(StatusSeg::one(
            6,
            format!("ttft {secs:.2}s"),
            StatusRole::Ttft,
        ));
    }
    sections
}

/// The right-aligned status sections — currently just the session name, shown
/// flush to the right edge. Empty when there's no named session yet. Kept
/// separate from [`status_sections`] (the left side) so a frontend can lay the
/// two out on opposite ends of the bar.
pub fn status_right_sections(i: &StatusInputs) -> Vec<StatusSeg> {
    let mut sections = Vec::new();
    if let Some(name) = i.session.filter(|s| !s.is_empty()) {
        // A space either side so the colored background reads as a badge.
        sections.push(StatusSeg::one(0, format!(" {name} "), StatusRole::Session));
    }
    sections
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs<'a>() -> StatusInputs<'a> {
        StatusInputs {
            dir: "/home/me/proj",
            branch: Some("main"),
            tokens_in: 1200,
            tokens_out: 90,
            ctx_used: 900,
            context_window: Some(1000),
            auto_compact_enabled: true,
            compaction_reserved: 150, // critical at 1000 − 150 = 850 ≤ 900
            auto_compact_at: None,
            provider: Some("zen"),
            model: "qwen3",
            session: Some("my-session"),
            sandbox: Some("Write"),
            background_running: 0,
            effort: None,
            ttft: Some(1.5),
            nerd_icons: false,
        }
    }

    /// The dir section shows the cwd's basename, whichever separator the
    /// platform writes paths with.
    ///
    /// Regression: only `/` was split on, so on Windows the whole
    /// `C:\Users\…\project` path became the label. It carries priority 0, so a
    /// narrow bar dropped every other section — the context gauge included —
    /// before it would drop that.
    #[test]
    fn the_dir_section_shows_the_basename_on_either_separator() {
        let label = |dir: &str| -> String {
            let i = StatusInputs { dir, ..inputs() };
            status_sections(&i)[0]
                .runs
                .iter()
                .map(|r| r.text.as_str())
                .collect::<String>()
        };
        assert_eq!(label("/home/me/proj"), " proj");
        assert_eq!(label(r"C:\Users\me\proj"), " proj");
        assert_eq!(label(r"C:\Users\me\proj\"), " proj");
    }

    /// The model section carries the provider before the model (one section, so
    /// they never split), and drops to just the model when no provider is set.
    ///
    /// Spelled `provider://model` — the identity's canonical form, and the exact
    /// string `--model` / `$HRDR_MODEL` / `model =` take — so what the chrome shows
    /// is what a user can paste back. It used to render `zen/qwen3`, a form nothing
    /// accepts.
    #[test]
    fn the_model_section_shows_provider_and_model() {
        let segs = status_sections(&inputs());
        let model_seg = segs
            .iter()
            .find(|s| s.runs.iter().any(|r| r.role == StatusRole::Model))
            .expect("a model section exists");
        let text: String = model_seg.runs.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(text, "zen://qwen3");
        assert_eq!(
            text.parse::<hrdr_agent::ModelRef>().map(|r| r.to_string()),
            Ok(text.clone()),
            "the chrome renders a parseable identity, not a lookalike"
        );
        assert!(
            model_seg
                .runs
                .iter()
                .any(|r| r.role == StatusRole::Provider)
        );

        let i2 = StatusInputs {
            provider: None,
            ..inputs()
        };
        let segs2 = status_sections(&i2);
        let model_seg2 = segs2
            .iter()
            .find(|s| s.runs.iter().any(|r| r.role == StatusRole::Model))
            .unwrap();
        let text2: String = model_seg2.runs.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(text2, "qwen3");
    }

    /// The session name is a right-side section, absent when unnamed.
    #[test]
    fn the_session_is_a_right_side_section() {
        let right = status_right_sections(&inputs());
        assert_eq!(right.len(), 1);
        // Padded a space either side so its background reads as a badge.
        assert_eq!(right[0].runs[0].text, " my-session ");
        assert_eq!(right[0].runs[0].role, StatusRole::Session);

        let unnamed = StatusInputs {
            session: None,
            ..inputs()
        };
        assert!(status_right_sections(&unnamed).is_empty());
        let empty = StatusInputs {
            session: Some(""),
            ..inputs()
        };
        assert!(status_right_sections(&empty).is_empty());
    }

    /// The background count is a section only while something is running, so a
    /// zero never renders a dead click target (or a stale count).
    #[test]
    fn the_background_count_appears_only_while_commands_run() {
        let count = |n| {
            let i = StatusInputs {
                background_running: n,
                ..inputs()
            };
            status_sections(&i)
                .into_iter()
                .find(|s| s.runs.iter().any(|r| r.role == StatusRole::Background))
                .map(|s| {
                    let text: String = s.runs.iter().map(|r| r.text.as_str()).collect();
                    (s.priority, text)
                })
        };
        assert_eq!(count(0), None);
        assert_eq!(count(2), Some((3, " bg 2 ".to_string())));
    }

    #[test]
    fn sections_cover_roles_and_levels() {
        let segs = status_sections(&inputs());
        // dir, branch, in, out, ctx, sandbox, model, ttft (no effort).
        assert_eq!(segs.len(), 8);
        assert!(segs[0].runs[0].text.contains("proj"));
        // 90% of a 1000-token window with an 0.85 trigger → critical fill.
        let ctx = &segs[4];
        assert_eq!(ctx.runs[0].role, StatusRole::CtxFill(CtxLevel::Critical));
        // The raw gauge data rides along for pixel frontends.
        let gauge = ctx.gauge.as_ref().expect("ctx section carries the gauge");
        assert!((gauge.frac - 0.9).abs() < 1e-9);
        assert_eq!(gauge.level, CtxLevel::Critical);
        assert!(gauge.label.contains("of"));
        // The sandbox badge sits right after the context gauge, same priority.
        let sb = &segs[5];
        assert_eq!(sb.priority, 1);
        assert_eq!(sb.runs[0].text, " Write ");
        assert_eq!(sb.runs[0].role, StatusRole::Sandbox);
        // Unknown window → plain count.
        let mut i2 = inputs();
        i2.context_window = None;
        let segs2 = status_sections(&i2);
        assert!(
            segs2
                .iter()
                .any(|s| s.runs.iter().any(|r| r.role == StatusRole::CtxPlain))
        );
    }

    /// The gauge's red line is the threshold the agent publishes, not the raw
    /// `window − reserved` figure: a configured `auto_compact_size` moves the
    /// point where it turns red along with it. The amber band sits at
    /// [`CTX_WARN_PERCENT`] of that line so it does not collapse into the red one
    /// under the default 70% share, and with auto-compaction off it goes back to
    /// [`CTX_WARN_WINDOW_PERCENT`] of the window — the published figure is no
    /// threshold in force then.
    #[test]
    fn the_context_gauge_is_critical_at_the_agents_published_threshold() {
        let level_at = |context_window: Option<u32>,
                        auto_compact_at: Option<u32>,
                        auto_compact_enabled: bool,
                        used: usize| {
            let i = StatusInputs {
                ctx_used: used,
                context_window,
                auto_compact_at,
                auto_compact_enabled,
                ..inputs()
            };
            status_sections(&i)
                .iter()
                .find_map(|s| s.gauge.as_ref().map(|g| g.level))
                .expect("the context gauge exists")
        };
        let window = Some(1000);
        let published = Some(500);
        assert_eq!(level_at(window, published, true, 500), CtxLevel::Critical);
        // 85% of the 500-token red line is 425.
        assert_eq!(level_at(window, published, true, 499), CtxLevel::Warn);
        assert_eq!(level_at(window, published, true, 425), CtxLevel::Warn);
        assert_eq!(level_at(window, published, true, 424), CtxLevel::Ok);

        // The three bands under the default share: 70% of a 200k window is the
        // red line, so amber starts at 85% of that rather than at 70% of the
        // window, where it would sit on top of the red one.
        let big = Some(200_000);
        let default_share = Some(140_000);
        assert_eq!(
            level_at(big, default_share, true, 140_000),
            CtxLevel::Critical
        );
        assert_eq!(level_at(big, default_share, true, 139_999), CtxLevel::Warn);
        assert_eq!(level_at(big, default_share, true, 119_000), CtxLevel::Warn);
        assert_eq!(level_at(big, default_share, true, 118_999), CtxLevel::Ok);

        // With auto-compaction off the published figure is not a threshold in
        // force: nothing turns red, and amber sits at 70% of the window — 140k
        // here, not the 85% of the published share that would have painted 119k
        // amber.
        assert_eq!(level_at(big, default_share, false, 119_000), CtxLevel::Ok);
        assert_eq!(level_at(big, default_share, false, 139_999), CtxLevel::Ok);
        assert_eq!(level_at(big, default_share, false, 140_000), CtxLevel::Warn);
        assert_eq!(level_at(big, default_share, false, 199_999), CtxLevel::Warn);
    }
}
