//! Chat-UI color theme for the terminal.
//!
//! hrdr reuses hjkl's theme system (a theme TOML with a palette + `[ui]`
//! styles). The role mapping — which palette entries feed which chat role —
//! is shared via [`hrdr_app::ChatPalette`]; this module converts the resolved
//! RGB roles to ratatui colors **and derives the readable ones** — `muted`,
//! the error text, the banner's text, the reasoning render theme — from the
//! final surfaces and the colour depth the frame is painted at, once when the
//! theme is made ([`contrast`] holds the measurement).

use hjkl_markdown_tui::MdTheme;
use hrdr_app::ChatPalette;
use hrdr_app::ColorDepth;
use hrdr_app::Rgb;
use ratatui::style::Color;

use crate::contrast;

/// Resolved colors for hrdr's chat surfaces.
#[derive(Debug, Clone)]
pub struct Theme {
    /// The theme's page background, when it names one — the surface the
    /// banner text is measured against, and the resting colour a `Reset` cell
    /// hovers from. hrdr paints no page of its own: the real page is the
    /// terminal's own background (see `docs/tui-guide.md`).
    pub background: Option<Color>,
    /// User prompt accent (the `❯` and user text).
    pub user: Color,
    /// User prompt background.
    pub user_bg: Color,
    /// Assistant message text.
    pub assistant: Color,
    /// Decoration nobody has to read: borders, separators, the scrollbar,
    /// rules, blank cells and art. The theme's own dim colour, unchanged
    /// (except at [`ColorDepth::Ansi16`], where it is the terminal's
    /// `DarkGray`, or `Gray` when a block is light, so it stays a colour apart
    /// from [`Self::muted`]).
    pub faint: Color,
    /// Secondary text: tool output, diff context, todos, hints, labels,
    /// timestamps, system lines. Calculated when the theme is made — the
    /// theme's dim colour (or its background, when it names no dim colour)
    /// mixed toward its text colour until the pair clears a 4.5:1 contrast
    /// on every surface it is drawn on, each colour measured as the frame
    /// will map it to at the depth the theme was made for.
    pub muted: Color,
    /// Attention color: tool names, the inference loader, the follow button.
    pub warn: Color,
    /// Slash-command output block background.
    pub command_bg: Color,
    /// Per-turn stats block background.
    pub stats_bg: Color,
    /// An expanded activity section's background: the member rows, the gap rows
    /// between them and the bodies opened under a row. Like the block
    /// backgrounds, a theme that names none gets one derived from the command
    /// block's background and its page, nudged off the page and every block
    /// background so the section still reads apart from each of them.
    pub activity_bg: Color,
    /// Sent/relayed peer message block background.
    pub peer_sent_bg: Color,
    /// Received peer message block background.
    pub peer_received_bg: Color,
    /// The bar down the left of the user's own surfaces (prompt + input pane).
    pub prompt_border: Color,
    /// The bar down the left of a sent/relayed peer message block.
    pub peer_sent_border: Color,
    /// The bar down the left of a received peer message block.
    pub peer_received_border: Color,
    /// Success marks (tool ✓).
    pub success: Color,
    /// Error marks (tool ✗, the failed-turn bar) and the quit-confirm banner's
    /// background. As **text** a failure is [`Self::error_text`]; this is what
    /// a mark or an icon wears.
    pub error: Color,
    /// [`Self::error`] as text — a failed tool's output, a failed turn's
    /// notice, removed diff lines: raised toward [`Self::assistant`] until it
    /// clears 4.5:1 on the surfaces error text is drawn on (the command and
    /// tool blocks), measured at the depth the theme was made for. Marks and
    /// icons keep [`Self::error`].
    pub error_text: Color,
    /// The foreground for text drawn **on** [`Self::error`] (the quit banner):
    /// whichever of the theme's background and white reads better on the
    /// error colour, walked to the first shade that clears 4.5:1 — computed
    /// when the theme is made, never while a frame draws.
    pub error_banner_fg: Color,
    /// Markdown render theme for reasoning text: every role dimmed by
    /// [`REASONING_DIM`], then raised toward its undimmed colour until it
    /// clears 4.5:1 on the surface that role is drawn on — the page (where
    /// the theme names one) for the text roles and the code block, the code
    /// span's lifted surface for inline code. The rule is decoration and
    /// keeps the plain dimming. Computed when the theme is made.
    pub reasoning_md: MdTheme,
    /// Secondary accent (blue) — extra variety for status-bar sections.
    pub accent: Color,
    /// Tertiary accent (magenta/purple) — extra variety for status-bar sections.
    pub accent2: Color,
}

impl Theme {
    /// Load a theme from a spec — a baked-in theme name (`tokyonight`,
    /// `dracula`, …) or an hjkl theme TOML path. When `spec` is `None`,
    /// unknown, or fails to parse, falls back to the baked-in default theme
    /// (Tokyo Night). Resolution lives in [`hrdr_app::load_hjkl_theme`].
    ///
    /// The derived colours are calculated for `depth`: a frame is lowered to
    /// it by `capr::map_colors` after the calculation, so every candidate and
    /// every surface is measured as the colour it is mapped to. A reload that
    /// changes the depth makes the theme again.
    pub fn load(spec: Option<&str>, depth: ColorDepth) -> Self {
        Self::from_palette(&ChatPalette::load(spec), depth)
    }

    /// Apply terminal fallback colors to any palette role that the theme
    /// omitted, then derive the readable colours from the final surfaces —
    /// the block backgrounds with their fallbacks, plus the page where the
    /// theme names one — measured as `capr` maps them at `depth`. The
    /// baked-in default theme defines every role, so the fallbacks only fire
    /// for incomplete user themes.
    fn from_palette(p: &ChatPalette, depth: ColorDepth) -> Self {
        let c =
            |rgb: Option<Rgb>, fb: Color| rgb.map(|(r, g, b)| Color::Rgb(r, g, b)).unwrap_or(fb);
        let user_bg_rgb = p.user_bg.unwrap_or((0, 48, 60));
        let user_bg = Color::Rgb(user_bg_rgb.0, user_bg_rgb.1, user_bg_rgb.2);
        let command_bg_rgb = p.command_bg.unwrap_or((32, 34, 58));
        let command_bg = Color::Rgb(command_bg_rgb.0, command_bg_rgb.1, command_bg_rgb.2);
        let stats_bg_rgb = p.stats_bg.unwrap_or((25, 27, 43));
        let stats_bg = Color::Rgb(stats_bg_rgb.0, stats_bg_rgb.1, stats_bg_rgb.2);
        let sent_accent = p.accent.unwrap_or((0x7a, 0xa2, 0xf7));
        let received_accent = distinct_accent(p.accent2.unwrap_or((0xbb, 0x9a, 0xf7)), sent_accent);
        let peer_sent_rgb =
            p.peer_sent_bg
                .unwrap_or(mix_rgb(command_bg_rgb, sent_accent, PEER_BG_ACCENT_MIX));
        let peer_received_rgb = p.peer_received_bg.unwrap_or(mix_rgb(
            command_bg_rgb,
            received_accent,
            PEER_BG_ACCENT_MIX,
        ));
        // The expanded activity section's surface: the theme's own, or the
        // command block's background blended toward the page — the prompt
        // block's background when the theme names no page — then nudged off the
        // page and every block background, so a theme naming no activity surface
        // still gets one the section reads apart on.
        let activity_bg_rgb = p.activity_bg.unwrap_or_else(|| {
            let towards = p.background.unwrap_or(user_bg_rgb);
            let blended = mix_rgb(command_bg_rgb, towards, ACTIVITY_BG_PAGE_MIX);
            let surfaces: Vec<Rgb> = [
                p.background,
                Some(user_bg_rgb),
                Some(command_bg_rgb),
                Some(stats_bg_rgb),
                Some(peer_sent_rgb),
                Some(peer_received_rgb),
            ]
            .into_iter()
            .flatten()
            .collect();
            separate_from_surfaces(blended, &surfaces)
        });
        let activity_bg = Color::Rgb(activity_bg_rgb.0, activity_bg_rgb.1, activity_bg_rgb.2);
        let peer_sent_bg = Color::Rgb(peer_sent_rgb.0, peer_sent_rgb.1, peer_sent_rgb.2);
        let peer_received_bg = Color::Rgb(
            peer_received_rgb.0,
            peer_received_rgb.1,
            peer_received_rgb.2,
        );
        let background = p.background.map(|(r, g, b)| Color::Rgb(r, g, b));
        let user = c(p.user, Color::Cyan);
        let assistant = c(p.assistant, Color::White);
        let warn = c(p.warn, Color::Yellow);
        let prompt_border = c(p.prompt_border, Color::Rgb(0xc0, 0x99, 0xff));
        let sent_border_rgb = p.peer_sent_border.unwrap_or(sent_accent);
        let received_border_rgb = p
            .peer_received_border
            .unwrap_or_else(|| distinct_accent(received_accent, sent_border_rgb));
        let peer_sent_border = Color::Rgb(sent_border_rgb.0, sent_border_rgb.1, sent_border_rgb.2);
        let peer_received_border = Color::Rgb(
            received_border_rgb.0,
            received_border_rgb.1,
            received_border_rgb.2,
        );
        let success = c(p.success, Color::Green);
        let error = c(p.error, Color::Red);
        let accent = c(p.accent, Color::Blue);
        let accent2 = c(p.accent2, Color::Magenta);

        // The surfaces muted text is drawn on: the page where the theme names
        // one (hrdr paints none itself) plus the block backgrounds, fallbacks
        // applied — the colours the frame actually paints.
        let surfaces: Vec<Rgb> = [
            p.background,
            rgb(user_bg),
            Some(command_bg_rgb),
            rgb(stats_bg),
            Some(activity_bg_rgb),
            Some(peer_sent_rgb),
            Some(peer_received_rgb),
        ]
        .into_iter()
        .flatten()
        .collect();
        // Error text lives inside the command and tool blocks only — and a
        // tool call's open body inside an expanded activity section.
        let error_surfaces: Vec<Rgb> = [rgb(command_bg), rgb(user_bg), Some(activity_bg_rgb)]
            .into_iter()
            .flatten()
            .collect();
        // Reasoning's page roles sit on the page — the theme's own background,
        // none at all when it names none — and on the activity section's
        // surface when an expanded section opens a thought under its row. An
        // inline code span sits on the surface the markdown renderer lifts the
        // block background to, on either.
        let reasoning_page: Vec<Rgb> = p
            .background
            .into_iter()
            .chain(std::iter::once(activity_bg_rgb))
            .collect();
        let reasoning_span: Vec<Rgb> = [
            rgb(lighten_block_bg(Color::Reset)),
            rgb(lighten_block_bg(activity_bg)),
        ]
        .into_iter()
        .flatten()
        .collect();

        let (faint, muted, error_text, error_banner_fg) = if depth == ColorDepth::Ansi16 {
            // The terminal picks its own RGB for the names it is given, so
            // none of this can be measured: the names are fixed by whether a
            // block is light, muted and faint stay two colours, and the
            // banner's text falls back to white.
            // One light block is enough for the greys: the darker pair still
            // reads better on a dark block than the lighter on a light one.
            let light = [
                user_bg,
                command_bg,
                stats_bg,
                activity_bg,
                peer_sent_bg,
                peer_received_bg,
            ]
            .into_iter()
            .any(is_light);
            let (faint, muted) = if light {
                (Color::Gray, Color::DarkGray)
            } else {
                (Color::DarkGray, Color::Gray)
            };
            // Not so for the reds, so the dark one takes both of the blocks
            // that carry error text being light.
            let error_text = if is_light(user_bg) && is_light(command_bg) {
                Color::Red
            } else {
                Color::LightRed
            };
            (faint, muted, error_text, Color::White)
        } else {
            (
                c(p.faint, Color::DarkGray),
                derive_muted(p, &surfaces, depth),
                derive_error_text(error, assistant, &error_surfaces, depth),
                derive_banner_fg(error, background, depth),
            )
        };
        let reasoning_md = md_theme_for(
            assistant,
            user,
            warn,
            success,
            |col| reasoning_color(col, &reasoning_page, depth),
            reasoning_color(assistant, &reasoning_span, depth),
            // The rule is decoration: plain dimming, never raised.
            dim_color(faint, REASONING_DIM),
        );

        Self {
            background,
            user,
            user_bg,
            assistant,
            faint,
            muted,
            warn,
            command_bg,
            stats_bg,
            activity_bg,
            peer_sent_bg,
            peer_received_bg,
            prompt_border,
            peer_sent_border,
            peer_received_border,
            success,
            error,
            error_text,
            error_banner_fg,
            reasoning_md,
            accent,
            accent2,
        }
    }

    /// Markdown render theme derived from these chat colors, so assistant
    /// markdown follows the active hjkl theme. Inline code spans wear the
    /// text colour itself — the renderer lifts their background, not their
    /// foreground.
    pub fn md_theme(&self) -> MdTheme {
        md_theme_for(
            self.assistant,
            self.user,
            self.warn,
            self.success,
            std::convert::identity,
            self.assistant,
            self.faint,
        )
    }
}

/// How much of a color's brightness reasoning text keeps.
const REASONING_DIM: f32 = 0.55;

/// How far a peer block's fallback background is blended from the command
/// block's background toward its accent, so sent and received blocks get their
/// own surface on a theme that names none of the peer palette keys.
const PEER_BG_ACCENT_MIX: f32 = 0.22;

/// How far an expanded activity section's fallback background is blended from
/// the command block's background toward the page (or the prompt block's
/// background when the theme names no page), before it is nudged off the other
/// surfaces.
const ACTIVITY_BG_PAGE_MIX: f32 = 0.5;

/// The per-channel distance an expanded activity section's surface keeps from
/// the page and from every block background, so the expanded region reads apart
/// from each of them.
const ACTIVITY_BG_SURFACE_GAP: u8 = 5;

/// Blend `from` toward `to` by `t`, rounded per channel.
pub(crate) fn mix_rgb(from: Rgb, to: Rgb, t: f32) -> Rgb {
    let blend = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8;
    (
        blend(from.0, to.0),
        blend(from.1, to.1),
        blend(from.2, to.2),
    )
}

/// `rgb` shifted — only when it sits too close to one of `surfaces` — by the
/// least uniform per-channel step (down first, then up) that puts every channel
/// at least [`ACTIVITY_BG_SURFACE_GAP`] from every surface's, so the fallback
/// keeps the blend's hue rather than drifting one channel at a time. A theme
/// whose surfaces leave no uniform step clear of them all takes the nearest
/// colour that is.
fn separate_from_surfaces(rgb: Rgb, surfaces: &[Rgb]) -> Rgb {
    let clears = |c: Rgb| {
        surfaces.iter().all(|s| {
            [c.0.abs_diff(s.0), c.1.abs_diff(s.1), c.2.abs_diff(s.2)]
                .iter()
                .all(|&d| d >= ACTIVITY_BG_SURFACE_GAP)
        })
    };
    if clears(rgb) {
        return rgb;
    }
    let shifted = |delta: i16| -> Rgb {
        let ch = |v: u8| (i16::from(v) + delta).clamp(0, i16::from(u8::MAX)) as u8;
        (ch(rgb.0), ch(rgb.1), ch(rgb.2))
    };
    for step in 1..=i16::from(u8::MAX) {
        for candidate in [shifted(-step), shifted(step)] {
            if clears(candidate) {
                return candidate;
            }
        }
    }
    let channel = |preferred: u8, pick: fn(&Rgb) -> u8| -> u8 {
        let near = |v: u8| {
            surfaces
                .iter()
                .any(|s| pick(s).abs_diff(v) < ACTIVITY_BG_SURFACE_GAP)
        };
        (0..=u8::MAX)
            .filter(|&v| !near(v))
            .min_by_key(|&v| (v.abs_diff(preferred), v))
            .unwrap_or(preferred)
    };
    (
        channel(rgb.0, |s| s.0),
        channel(rgb.1, |s| s.1),
        channel(rgb.2, |s| s.2),
    )
}

/// `preferred` unless it equals `other`, in which case the next accent that
/// differs, so a theme resolving both accents to one colour still gets two
/// peer directions apart.
fn distinct_accent(preferred: Rgb, other: Rgb) -> Rgb {
    if preferred != other {
        return preferred;
    }
    // Whichever of the two fallback accents the other side is not using.
    if other == (0xbb, 0x9a, 0xf7) {
        (0x7a, 0xa2, 0xf7)
    } else {
        (0xbb, 0x9a, 0xf7)
    }
}

/// Whether a block background is light: black reads better on it than white.
/// Judged by the theme's own RGB, since the name a 16-colour terminal is given
/// for a pale tint can be a bright hue rather than a white or a grey.
fn is_light(block: Color) -> bool {
    rgb(block).is_some_and(|block| {
        contrast::contrast_ratio((0, 0, 0), block)
            > contrast::contrast_ratio((255, 255, 255), block)
    })
}

/// `muted`: the theme's own dim colour — or its background, when the theme
/// names no dim colour — walked toward the text colour until the pair clears
/// [`contrast::MIN_TEXT_CONTRAST`] on every surface, each colour measured as
/// it is mapped to at `depth`. A text colour that clears no line keeps itself
/// (the walk never goes past it toward black or white); without a start or a
/// text colour, the terminal's grey stands, as a theme that names no colours
/// at all resolves to.
fn derive_muted(p: &ChatPalette, surfaces: &[Rgb], depth: ColorDepth) -> Color {
    let (Some(start), Some(text)) = (p.faint.or(p.background), p.assistant) else {
        return Color::Gray;
    };
    let measured_text = contrast::measured(text, depth);
    let text_clears = surfaces.iter().all(|s| {
        contrast::contrast_ratio(measured_text, contrast::measured(*s, depth))
            >= contrast::MIN_TEXT_CONTRAST
    });
    if !text_clears {
        return Color::Rgb(text.0, text.1, text.2);
    }
    let (r, g, b) =
        contrast::raise_to_contrast(start, text, surfaces, contrast::MIN_TEXT_CONTRAST, depth);
    Color::Rgb(r, g, b)
}

/// [`Theme::error`] as text: raised toward the text colour until it clears
/// the line on the surfaces error text is drawn on, measured at `depth`. A
/// theme with no error colour or no text colour keeps the colour as it
/// stands — the terminal's red.
fn derive_error_text(error: Color, assistant: Color, surfaces: &[Rgb], depth: ColorDepth) -> Color {
    let (Some(err), Some(text)) = (rgb(error), rgb(assistant)) else {
        return error;
    };
    let (r, g, b) =
        contrast::raise_to_contrast(err, text, surfaces, contrast::MIN_TEXT_CONTRAST, depth);
    Color::Rgb(r, g, b)
}

/// The foreground for text drawn on the error colour (the quit banner):
/// whichever of the theme's background and white has the higher contrast
/// against the error colour — both measured as mapped at `depth` — walked
/// toward whichever of black or white reads best until it clears the line.
/// A theme that names no background starts at white and is walked from there
/// the same way; an error colour with no RGB to measure gets plain white.
fn derive_banner_fg(error: Color, background: Option<Color>, depth: ColorDepth) -> Color {
    let Some(err) = rgb(error) else {
        return Color::White;
    };
    let white = (255, 255, 255);
    let dark = (0, 0, 0);
    let err_m = contrast::measured(err, depth);
    let white_m = contrast::measured(white, depth);
    // Whichever of the page and white reads better on the error colour.
    let pick = match background.and_then(rgb) {
        Some(bg)
            if contrast::contrast_ratio(contrast::measured(bg, depth), err_m)
                >= contrast::contrast_ratio(white_m, err_m) =>
        {
            bg
        }
        _ => white,
    };
    // Both can miss the line; walk the pick toward the extreme that reads best.
    let dark_m = contrast::measured(dark, depth);
    let extreme =
        if contrast::contrast_ratio(dark_m, err_m) >= contrast::contrast_ratio(white_m, err_m) {
            dark
        } else {
            white
        };
    let (r, g, b) =
        contrast::raise_to_contrast(pick, extreme, &[err], contrast::MIN_TEXT_CONTRAST, depth);
    Color::Rgb(r, g, b)
}

/// One role of the reasoning render theme: dimmed by [`REASONING_DIM`], then
/// raised toward the undimmed color until it clears
/// [`contrast::MIN_TEXT_CONTRAST`] on every surface it is given, measured at
/// `depth`. Colors without RGB components (the ANSI fallbacks) and
/// [`ColorDepth::Ansi16`] — whose surfaces are the terminal's to pick —
/// pass through as the plain dimming; so does an empty surface list.
fn reasoning_color(c: Color, surfaces: &[Rgb], depth: ColorDepth) -> Color {
    let dimmed = dim_color(c, REASONING_DIM);
    if depth == ColorDepth::Ansi16 {
        return dimmed;
    }
    let (Some(start), Some(target)) = (rgb(dimmed), rgb(c)) else {
        return dimmed;
    };
    let (r, g, b) =
        contrast::raise_to_contrast(start, target, surfaces, contrast::MIN_TEXT_CONTRAST, depth);
    Color::Rgb(r, g, b)
}

/// [`MdTheme::new`] over the roles the render theme is built from: the page
/// roles through `map`, the inline code span as `code_span` (the text colour
/// itself in the plain theme — only a span's background is lifted), and the
/// rule as `rule` (decoration, so the reasoning theme keeps the plain
/// dimming), so the plain and the reasoning themes cannot drift apart when a
/// role changes.
fn md_theme_for(
    assistant: Color,
    user: Color,
    warn: Color,
    success: Color,
    map: impl Fn(Color) -> Color,
    code_span: Color,
    rule: Color,
) -> MdTheme {
    MdTheme::new(
        map(assistant), // text
        map(user),      // heading1
        map(warn),      // heading 2-6
        code_span,      // inline code span
        map(success),   // code block
        map(user),      // link
        map(warn),      // list bullet
        map(assistant), // bold
        map(assistant), // italic
        rule,           // rule
    )
}

/// The RGB components of a color, `None` for the named/indexed/Reset ones that
/// have no measurable value.
pub(crate) fn rgb(c: Color) -> Option<(u8, u8, u8)> {
    match c {
        Color::Rgb(r, g, b) => Some((r, g, b)),
        _ => None,
    }
}

/// Scale an RGB color's brightness by `factor`. Named/indexed terminal colors
/// have no components to scale, so they pass through unchanged.
fn dim_color(c: Color, factor: f32) -> Color {
    let s = |v: u8| (v as f32 * factor).round().clamp(0.0, 255.0) as u8;
    match c {
        Color::Rgb(r, g, b) => Color::Rgb(s(r), s(g), s(b)),
        other => other,
    }
}

/// The surface an inline code span sits on: the block's own background lifted a
/// touch toward white, so the span reads as a lighter patch of the block rather
/// than as a colour of its own. A reasoning block's inline code is drawn on it,
/// so the theme measures the reasoning code span against
/// [`lighten_block_bg`] of the reasoning block's background (the terminal's
/// own, `Color::Reset`).
///
/// Only an RGB background can be lifted. A block on the terminal's own
/// background ([`Color::Reset`], the assistant and reasoning surfaces) and a
/// named/indexed colour have no components to blend, so both take a fixed dark
/// surface.
pub(crate) fn lighten_block_bg(bg: Color) -> Color {
    const ON_TERMINAL_BG: Color = Color::Rgb(0x32, 0x34, 0x3c);
    match bg {
        // ~8% of the way to white, per channel.
        Color::Rgb(r, g, b) => {
            let lift = |c: u8| c + (255 - c) / 12;
            Color::Rgb(lift(r), lift(g), lift(b))
        }
        _ => ON_TERMINAL_BG,
    }
}

/// How far a hovered cell's background moves away from its resting colour: a
/// tenth of the way toward white on a dark surface, or toward black on a light
/// one.
const HOVER_BG_SHIFT: f32 = 0.10;

/// Step added when a colour depth quantizes the shifted background back to the
/// cell's resting palette entry.
const HOVER_BG_SHIFT_STEP: f32 = 0.05;

/// The background a hovered cell wears: its own colour shifted slightly —
/// darker on a light surface, lighter on a dark one — with the cell's text and
/// modifiers untouched, so a hover reads as a soft highlight rather than an
/// underline.
///
/// [`Color::Reset`] has no RGB of its own: it starts from the theme's page
/// colour when the theme names one, and when no page is named there is no
/// resting surface to shift, so hover is unavailable and the cell keeps its
/// own background (a fixed patch could hide dark text on a light terminal).
/// A page named rather than given as RGB, and a named or indexed cell colour
/// (whose terminal palette is not ours to compute), take [`lighten_block_bg`]'s
/// fixed dark surface. At a depth that quantizes colours, a tiny shift that
/// maps back to the resting colour — the page's entry for a `Reset` cell — is
/// widened until the painted colour actually differs, so hover does not vanish
/// on a compressed palette; [`ColorDepth::None`] has no colours to show, so the
/// plain shift goes out and the sanitize pass resets it with the rest of the
/// frame.
pub(crate) fn hover_bg(bg: Color, page: Option<Color>, depth: ColorDepth) -> Color {
    let base = match bg {
        Color::Rgb(..) => bg,
        Color::Reset => match page {
            Some(page) => page,
            None => return bg,
        },
        _ => return lighten_block_bg(Color::Reset),
    };
    let Some((r, g, b)) = rgb(base) else {
        return lighten_block_bg(Color::Reset);
    };
    let lighter = !is_light(base);
    let shift = |amount: f32| -> Color {
        let channel = |c: u8| {
            let c = f32::from(c);
            let shifted = if lighter {
                c + (255.0 - c) * amount
            } else {
                c * (1.0 - amount)
            };
            shifted.round().clamp(0.0, 255.0) as u8
        };
        Color::Rgb(channel(r), channel(g), channel(b))
    };
    if matches!(depth, ColorDepth::TrueColor | ColorDepth::None) {
        return shift(HOVER_BG_SHIFT);
    }
    // What the cell's resting background is painted as at this depth: a
    // `Reset` cell shows the page, and comparing against `map_color(Reset)`
    // (which is `Reset` at every depth) would make every shifted candidate
    // look different and stop the widening at its first step.
    let resting = capr::map_color(base, depth);
    let mut amount = HOVER_BG_SHIFT;
    loop {
        let candidate = shift(amount);
        if capr::map_color(candidate, depth) != resting || amount >= 1.0 {
            return candidate;
        }
        amount = (amount + HOVER_BG_SHIFT_STEP).min(1.0);
    }
}

/// The foreground and background a hovered cell wears: [`hover_bg`]'s shifted
/// background, with the foreground raised back to the AA text line only when
/// that shift would drop a pair that cleared it below it. The raise walks
/// toward whichever of black or white reads better on the new background
/// through [`contrast::raise_to_contrast`], the same walk the theme's derived
/// colours use; a cell whose colours cannot be measured keeps its foreground
/// as it is — at [`ColorDepth::None`] there is no colour to show, and at
/// [`ColorDepth::Ansi16`] the terminal picks its own RGB for the names it is
/// given, so no contrast can be computed for it.
pub(crate) fn hover_colors(
    fg: Color,
    bg: Color,
    page: Option<Color>,
    depth: ColorDepth,
) -> (Color, Color) {
    let hovered_bg = hover_bg(bg, page, depth);
    if matches!(depth, ColorDepth::None | ColorDepth::Ansi16) {
        return (fg, hovered_bg);
    }
    let resting = match bg {
        Color::Reset => page.unwrap_or(Color::Reset),
        other => other,
    };
    let (Some(fg_rgb), Some(resting_rgb), Some(hovered_rgb)) =
        (rgb(fg), rgb(resting), rgb(hovered_bg))
    else {
        return (fg, hovered_bg);
    };
    let before = contrast::contrast_ratio(
        contrast::measured(fg_rgb, depth),
        contrast::measured(resting_rgb, depth),
    );
    let after = contrast::contrast_ratio(
        contrast::measured(fg_rgb, depth),
        contrast::measured(hovered_rgb, depth),
    );
    if before < contrast::MIN_TEXT_CONTRAST || after >= contrast::MIN_TEXT_CONTRAST {
        return (fg, hovered_bg);
    }
    let dark = (0, 0, 0);
    let white = (255, 255, 255);
    let on_hover = contrast::measured(hovered_rgb, depth);
    let target = if contrast::contrast_ratio(contrast::measured(dark, depth), on_hover)
        >= contrast::contrast_ratio(contrast::measured(white, depth), on_hover)
    {
        dark
    } else {
        white
    };
    let (r, g, b) = contrast::raise_to_contrast(
        fg_rgb,
        target,
        &[hovered_rgb],
        contrast::MIN_TEXT_CONTRAST,
        depth,
    );
    (Color::Rgb(r, g, b), hovered_bg)
}

impl Default for Theme {
    fn default() -> Self {
        // TrueColor: the default is for tests and previews, which paint the
        // frame's own colours; a running terminal loads at its real depth.
        Self::load(None, ColorDepth::TrueColor)
    }
}

#[cfg(test)]
mod theme_tests {
    use super::*;

    fn hex(c: Color) -> String {
        match c {
            Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
            other => panic!("expected an RGB color, got {other:?}"),
        }
    }

    /// A theme built from fixture TOML at `depth`, loaded through the same
    /// `Theme::load` a user's file takes.
    fn fixture(toml: &str, depth: ColorDepth) -> Theme {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.toml");
        std::fs::write(&path, toml).unwrap();
        Theme::load(Some(path.to_str().unwrap()), depth)
    }

    /// The two colours as `capr::map_colors` leaves them in a painted cell —
    /// the frame's own lowering, read back in the fixed RGB of the palette
    /// the depth maps to.
    fn painted(fg: Color, bg: Color, depth: ColorDepth) -> (Rgb, Rgb) {
        use ratatui::buffer::Buffer;
        use ratatui::layout::{
            Position,
            Rect,
        };

        let mut buf = Buffer::empty(Rect::new(0, 0, 1, 1));
        let cell = buf.cell_mut(Position::new(0, 0)).unwrap();
        cell.fg = fg;
        cell.bg = bg;
        capr::map_colors(&mut buf, depth);
        let cell = buf.cell(Position::new(0, 0)).unwrap();
        let rgb = |c: Color| match c {
            Color::Rgb(r, g, b) => (r, g, b),
            Color::Indexed(index) => capr::xterm_rgb(index),
            other => panic!("expected a measurable colour, got {other:?}"),
        };
        (rgb(cell.fg), rgb(cell.bg))
    }

    /// What a terminal at `depth` shows for `color`: `Reset` is the terminal's
    /// own background (no colour of ours), an RGB or indexed colour the palette
    /// entry `capr` maps it to, and a named colour its base-16 entry — the
    /// index whose `Ansi16` mapping is that name.
    fn shown(color: Color, depth: ColorDepth) -> Option<Rgb> {
        match capr::map_color(color, depth) {
            Color::Reset => None,
            Color::Rgb(r, g, b) => Some((r, g, b)),
            Color::Indexed(index) => Some(capr::xterm_rgb(index)),
            named => (0..16u8)
                .find(|&index| capr::map_color(Color::Indexed(index), ColorDepth::Ansi16) == named)
                .map(capr::xterm_rgb),
        }
    }

    /// `fg` on `bg` as the frame paints them at `depth`, asserted against the
    /// AA text line.
    fn clears(name: &str, what: &str, fg: Color, bg: Color, depth: ColorDepth) {
        let (fg, bg) = painted(fg, bg, depth);
        let ratio = contrast::contrast_ratio(fg, bg);
        assert!(
            ratio >= contrast::MIN_TEXT_CONTRAST,
            "{name} at {depth:?}: {what} {fg:?} on {bg:?} is {ratio:.2}"
        );
    }

    /// A baked-in theme name resolves — the picker's specs go through the
    /// same `Theme::load` as paths do. (Each bundled TOML's parse/coverage is
    /// tested in `hrdr_app::themes`.)
    #[test]
    fn a_builtin_name_loads_its_own_palette() {
        let dracula = Theme::load(Some("dracula"), ColorDepth::TrueColor);
        assert_eq!(hex(dracula.user), "#8be9fd", "dracula cyan");
        assert_eq!(hex(dracula.error), "#ff5555", "dracula red");
        // An unknown name falls back to the default (Tokyo Night).
        let fallback = Theme::load(Some("no-such-theme"), ColorDepth::TrueColor);
        assert_eq!(hex(fallback.user), "#7dcfff", "tokyonight cyan");
    }

    /// Every chat role resolves to its Tokyo Night (night) value — i.e. the
    /// bundled theme really is the theme in force, not a fallback. `muted` is
    /// the one role that is not looked up (it is derived when the theme is
    /// made), so it is asserted in the contrast tests below instead.
    #[test]
    fn every_role_resolves_to_a_tokyo_night_color() {
        let t = Theme::default();
        assert_eq!(hex(t.user), "#7dcfff", "cyan");
        assert_eq!(hex(t.assistant), "#c0caf5", "fg");
        assert_eq!(hex(t.faint), "#565f89", "comment");
        assert_eq!(hex(t.warn), "#e0af68", "yellow");
        assert_eq!(hex(t.success), "#9ece6a", "green");
        assert_eq!(hex(t.error), "#f7768e", "red");
        assert_eq!(hex(t.accent), "#7aa2f7", "blue");
        assert_eq!(hex(t.accent2), "#bb9af7", "magenta");

        assert_eq!(hex(t.user_bg), "#1e2030", "bg_dark (moon)");
        assert_eq!(hex(t.command_bg), "#24283b", "bg_storm");
        assert_eq!(hex(t.stats_bg), "#222436", "bg_moon");
        assert_eq!(hex(t.activity_bg), "#292e42", "bg_highlight");
        assert_eq!(hex(t.peer_sent_bg), "#374364", "bg_peer_sent");
        assert_eq!(hex(t.peer_received_bg), "#454164", "bg_peer_received");
        assert_eq!(hex(t.prompt_border), "#c099ff", "magenta (moon)");
        assert_eq!(hex(t.peer_sent_border), "#7aa2f7", "blue");
        assert_eq!(hex(t.peer_received_border), "#bb9af7", "magenta");
    }

    /// The two accents must differ.
    ///
    /// Regression: the theme named the purple `mauve` (a Catppuccin name) while
    /// `ChatPalette` looks up `magenta` (Tokyo Night's). The lookup missed and
    /// `accent2` silently fell through to `blue` — the same color as `accent`.
    #[test]
    fn the_two_accents_are_distinct() {
        let t = Theme::default();
        assert_ne!(t.accent, t.accent2, "accent2 fell back to accent");
    }

    /// `faint` keeps the theme's own dim colour — the split into `faint` and
    /// `muted` changed what is drawn with it, never the colour itself.
    #[test]
    fn faint_keeps_the_themes_own_dim_colour() {
        assert!(!hrdr_app::BUILTIN_THEMES.is_empty(), "the list is real");
        for (name, _) in hrdr_app::BUILTIN_THEMES {
            let hjkl = hrdr_app::load_hjkl_theme(Some(name));
            let source = hjkl
                .ui
                .gutter
                .map(|c| (c.r, c.g, c.b))
                .or_else(|| hjkl.palette.get("comment").map(|c| (c.r, c.g, c.b)))
                .unwrap_or_else(|| panic!("{name}: the theme names no dim colour"));
            let theme = Theme::load(Some(name), ColorDepth::TrueColor);
            assert_eq!(rgb(theme.faint), Some(source), "{name}");
        }
    }

    /// The rule is decoration: the reasoning theme keeps it at the plain
    /// dimmed faint colour instead of raising it like the text roles.
    #[test]
    fn the_reasoning_rule_is_the_dimmed_faint_colour_in_every_builtin_theme() {
        assert!(!hrdr_app::BUILTIN_THEMES.is_empty(), "the list is real");
        for (name, _) in hrdr_app::BUILTIN_THEMES {
            let t = Theme::load(Some(name), ColorDepth::TrueColor);
            assert_eq!(
                t.reasoning_md.rule,
                dim_color(t.faint, REASONING_DIM),
                "{name}"
            );
        }
    }

    /// For every built-in theme, at TrueColor and at 256 colours: each
    /// derived colour reaches 4.5:1 on each surface it is drawn on, measured
    /// as `capr::map_colors` leaves the pair in a painted cell — the contrast
    /// the reader actually gets, not the one the raw RGB suggests. A theme
    /// naming no page is measured on the block backgrounds it has, the expanded
    /// activity section's among them, so no role goes unchecked for want of a
    /// page.
    #[test]
    fn every_builtin_theme_reads_at_contrast_at_truecolour_and_256() {
        assert!(!hrdr_app::BUILTIN_THEMES.is_empty(), "the list is real");
        for (name, _) in hrdr_app::BUILTIN_THEMES {
            for depth in [ColorDepth::TrueColor, ColorDepth::Ansi256] {
                assert_reaches_the_line(name, &Theme::load(Some(name), depth), depth);
            }
        }
        for depth in [ColorDepth::TrueColor, ColorDepth::Ansi256] {
            assert_reaches_the_line("no-page", &fixture(THEME_WITHOUT_BACKGROUND, depth), depth);
        }
    }

    /// Every derived colour of `t` clears the AA line on each surface it is
    /// drawn on, as the frame maps both to palette entries at `depth`.
    fn assert_reaches_the_line(name: &str, t: &Theme, depth: ColorDepth) {
        // `muted` on every surface it is drawn on: the page (measured as the
        // theme's own background — the terminal's is unknown here) and the
        // block backgrounds.
        for surface in [
            t.background,
            Some(t.user_bg),
            Some(t.command_bg),
            Some(t.stats_bg),
            Some(t.activity_bg),
            Some(t.peer_sent_bg),
            Some(t.peer_received_bg),
        ]
        .into_iter()
        .flatten()
        {
            clears(name, "muted", t.muted, surface, depth);
        }
        // The readable error colour on the blocks error text is drawn in — the
        // tool and command blocks, the /diff output, and a tool call's open
        // body inside an expanded activity section.
        clears(name, "error text", t.error_text, t.command_bg, depth);
        clears(name, "error text", t.error_text, t.user_bg, depth);
        clears(name, "error text", t.error_text, t.activity_bg, depth);
        // The banner's text on the error colour it sits on.
        clears(name, "banner text", t.error_banner_fg, t.error, depth);
        // Every raised reasoning role on the page — where the theme names one —
        // and on an expanded section's surface, where an open thought body
        // renders; and the reasoning code span on the surface the markdown
        // renderer lifts either block background to. The rule is decoration.
        let md = &t.reasoning_md;
        let roles = [
            ("reasoning text", md.text),
            ("reasoning heading 1", md.heading1),
            ("reasoning heading", md.heading),
            ("reasoning link", md.link),
            ("reasoning list bullet", md.list_bullet),
            ("reasoning bold", md.bold),
            ("reasoning italic", md.italic),
            ("reasoning code block", md.code_block),
        ];
        if let Some(page) = t.background {
            for &(role, fg) in &roles {
                clears(name, role, fg, page, depth);
            }
        }
        for &(role, fg) in &roles {
            clears(name, role, fg, t.activity_bg, depth);
        }
        for lifted in [
            lighten_block_bg(Color::Reset),
            lighten_block_bg(t.activity_bg),
        ] {
            clears(
                name,
                "reasoning code span",
                t.reasoning_md.code_span,
                lifted,
                depth,
            );
        }
    }

    /// At 16 colours the named colours are the terminal's own and cannot be
    /// measured, so the derived colours are fixed names. Every built-in theme's
    /// blocks are dark: grey for text, DarkGray for decoration (two colours
    /// that stay two) and the light red for error text.
    #[test]
    fn at_ansi16_the_derived_colours_are_the_terminals_names() {
        assert!(!hrdr_app::BUILTIN_THEMES.is_empty(), "the list is real");
        for (name, _) in hrdr_app::BUILTIN_THEMES {
            let t = Theme::load(Some(name), ColorDepth::Ansi16);
            assert_eq!(t.muted, Color::Gray, "{name}");
            assert_eq!(t.faint, Color::DarkGray, "{name}");
            assert_ne!(t.muted, t.faint, "{name}");
            assert_eq!(t.error_text, Color::LightRed, "{name}");
            // The peer roles are lowered to base-16 names too (dark surfaces
            // may share a name there — see `docs/tui-guide.md`).
            for (role, color) in [
                ("activity_bg", t.activity_bg),
                ("peer_sent_bg", t.peer_sent_bg),
                ("peer_received_bg", t.peer_received_bg),
                ("peer_sent_border", t.peer_sent_border),
                ("peer_received_border", t.peer_received_border),
            ] {
                assert_ne!(color, Color::Reset, "{name}: {role}");
                let mapped = capr::map_color(color, ColorDepth::Ansi16);
                assert!(
                    !matches!(mapped, Color::Rgb(..) | Color::Indexed(..) | Color::Reset),
                    "{name}: {role} maps to a base-16 name, got {mapped:?}"
                );
            }
        }
    }

    /// A light block turns the greys round: the darker one for text, the
    /// lighter one for decoration. Cream and pastel blocks count, and so does
    /// one light block beside fallback ones. Error text takes the darker red
    /// only when both of the blocks that carry it are light.
    #[test]
    fn at_ansi16_light_blocks_take_the_darker_names() {
        for (label, toml, red) in [
            ("light", LIGHT_THEME, Color::Red),
            ("light-without-dim", LIGHT_THEME_WITHOUT_DIM, Color::Red),
            ("cream", CREAM_THEME, Color::Red),
            ("one-light-block", ONE_LIGHT_BLOCK_THEME, Color::LightRed),
        ] {
            let t = fixture(toml, ColorDepth::Ansi16);
            assert_eq!(t.muted, Color::DarkGray, "{label}");
            assert_eq!(t.faint, Color::Gray, "{label}");
            assert_eq!(t.error_text, red, "{label}");
        }
    }

    /// Secondary text and decoration never share a colour: whatever the depth
    /// maps them to, `muted` is a readable colour and `faint` the theme's own
    /// dim one (or the terminal's names at 16 colours). Compared as the frame
    /// paints them — two raw colours the depth maps to one palette entry are
    /// one colour to the reader.
    #[test]
    fn muted_and_faint_differ_in_every_builtin_theme() {
        assert!(!hrdr_app::BUILTIN_THEMES.is_empty(), "the list is real");
        for (name, _) in hrdr_app::BUILTIN_THEMES {
            for depth in [
                ColorDepth::TrueColor,
                ColorDepth::Ansi256,
                ColorDepth::Ansi16,
            ] {
                let t = Theme::load(Some(name), depth);
                let painted = |c: Color| match rgb(c) {
                    Some(measurable) => {
                        let m = contrast::measured(measurable, depth);
                        Color::Rgb(m.0, m.1, m.2)
                    }
                    None => c,
                };
                assert_ne!(painted(t.muted), painted(t.faint), "{name} at {depth:?}");
            }
        }
    }

    /// A theme that names no colours at all resolves to the terminal's own
    /// pair: grey for text, DarkGray for decoration.
    #[test]
    fn a_theme_with_no_colours_falls_back_to_the_terminals_pair() {
        let t = Theme::from_palette(&ChatPalette::default(), ColorDepth::TrueColor);
        assert_eq!(t.muted, Color::Gray);
        assert_eq!(t.faint, Color::DarkGray);
        assert_eq!(t.background, None, "it names no background either");
    }

    /// Every built-in theme gives sent and received peer blocks their own
    /// surfaces and left bars, distinct as painted at truecolor: from each
    /// other, from every block background and from the prompt bar. At 16
    /// colours the terminal quantizes every dark background to the same
    /// base-16 name, so that depth cannot keep them apart; the direction header
    /// and clean body carry the distinction there.
    #[test]
    fn every_builtin_theme_gives_peer_blocks_their_own_surfaces_and_bars() {
        assert!(!hrdr_app::BUILTIN_THEMES.is_empty(), "the list is real");
        for (name, _) in hrdr_app::BUILTIN_THEMES {
            let t = Theme::load(Some(name), ColorDepth::TrueColor);
            let colors = [
                ("peer_sent_bg", t.peer_sent_bg),
                ("peer_received_bg", t.peer_received_bg),
                ("peer_sent_border", t.peer_sent_border),
                ("peer_received_border", t.peer_received_border),
                ("user_bg", t.user_bg),
                ("command_bg", t.command_bg),
                ("stats_bg", t.stats_bg),
                ("prompt_border", t.prompt_border),
            ];
            let as_painted = |c: Color| painted(c, c, ColorDepth::TrueColor).0;
            for (role, color) in colors {
                assert_ne!(color, Color::Reset, "{name}: {role} must name a colour");
            }
            for (i, (a_role, a)) in colors.iter().enumerate() {
                for (b_role, b) in &colors[i + 1..] {
                    assert_ne!(
                        as_painted(*a),
                        as_painted(*b),
                        "{name} at truecolour: {a_role} and {b_role} must differ"
                    );
                }
            }
        }
    }

    /// The expanded activity section's surface is its own in every theme — dark,
    /// light or a harness mimic: it keeps apart from the transcript page and
    /// from every member's own block background (the tool-call block's prompt
    /// surface, the terminal's own for a thought, and the other block
    /// backgrounds), painted at truecolour.
    #[test]
    fn every_theme_gives_the_expanded_section_its_own_surface() {
        assert!(!hrdr_app::BUILTIN_THEMES.is_empty(), "the list is real");
        for (name, _) in hrdr_app::BUILTIN_THEMES {
            assert_activity_surface_is_its_own(
                name,
                &Theme::load(Some(name), ColorDepth::TrueColor),
            );
        }
        assert_activity_surface_is_its_own("light", &fixture(LIGHT_THEME, ColorDepth::TrueColor));
        assert_activity_surface_is_its_own(
            "no-page",
            &fixture(THEME_WITHOUT_BACKGROUND, ColorDepth::TrueColor),
        );
    }

    /// Every channel of the theme's expanded activity surface sits at least
    /// [`ACTIVITY_BG_SURFACE_GAP`] from the page's — where the theme names one
    /// — and from every block background's, as painted at truecolour.
    fn assert_activity_surface_is_its_own(name: &str, t: &Theme) {
        let as_painted = |c: Color| painted(c, c, ColorDepth::TrueColor).0;
        assert_ne!(t.activity_bg, Color::Reset, "{name}: it names a colour");
        let activity = as_painted(t.activity_bg);
        let mut others: Vec<(&str, Color)> = Vec::new();
        if let Some(page) = t.background {
            others.push(("page", page));
        }
        others.extend([
            ("user_bg", t.user_bg),
            ("command_bg", t.command_bg),
            ("stats_bg", t.stats_bg),
            ("peer_sent_bg", t.peer_sent_bg),
            ("peer_received_bg", t.peer_received_bg),
        ]);
        for (role, color) in others {
            let other = as_painted(color);
            for (channel, (a, b)) in [
                ("red", (activity.0, other.0)),
                ("green", (activity.1, other.1)),
                ("blue", (activity.2, other.2)),
            ] {
                assert!(
                    a.abs_diff(b) >= ACTIVITY_BG_SURFACE_GAP,
                    "{name}: activity_bg {activity:?} and {role} {other:?} differ \
                     by less than {ACTIVITY_BG_SURFACE_GAP} in {channel} ({a} vs {b})"
                );
            }
        }
    }

    /// A theme that names no activity surface gets one derived clear of the page
    /// and every block background, even when its blocks share one colour or sit
    /// within a few levels of the command-to-page blend — the two cases that
    /// used to land on the prompt block's own background.
    #[test]
    fn the_derived_activity_surface_is_clear_of_every_other_surface() {
        for (label, toml) in [
            (
                "default palette without bg_activity",
                INCOMPLETE_TOKYONIGHT_THEME,
            ),
            ("one-colour blocks, no page", ONE_COLOUR_BLOCKS_THEME),
        ] {
            assert_activity_surface_is_its_own(label, &fixture(toml, ColorDepth::TrueColor));
        }
    }

    /// A theme naming no peer keys derives its peer surfaces from the command
    /// background and its two accents, so they stay distinct there too.
    #[test]
    fn peer_surfaces_fall_back_to_distinct_derived_colours() {
        let t = Theme::from_palette(&ChatPalette::default(), ColorDepth::TrueColor);
        let colors = [
            ("peer_sent_bg", t.peer_sent_bg),
            ("peer_received_bg", t.peer_received_bg),
            ("peer_sent_border", t.peer_sent_border),
            ("peer_received_border", t.peer_received_border),
            ("command_bg", t.command_bg),
            ("user_bg", t.user_bg),
            ("stats_bg", t.stats_bg),
            ("activity_bg", t.activity_bg),
        ];
        for (i, (a_role, a)) in colors.iter().enumerate() {
            for (b_role, b) in &colors[i + 1..] {
                assert_ne!(a, b, "fallback {a_role} and {b_role} must differ");
            }
        }
    }

    /// A theme naming one accent — so both accent roles resolve to that same
    /// colour — still gives the peer directions their own surfaces and bars.
    #[test]
    fn one_accent_theme_still_separates_the_peer_directions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("one-accent.toml");
        std::fs::write(&path, ONE_ACCENT_THEME).unwrap();
        let spec = path.to_str().unwrap();
        let palette = ChatPalette::load(Some(spec));
        assert_eq!(
            palette.accent, palette.accent2,
            "the fixture resolves both accents to blue"
        );
        let t = Theme::load(Some(spec), ColorDepth::TrueColor);
        let colors = [
            ("peer_sent_bg", t.peer_sent_bg),
            ("peer_received_bg", t.peer_received_bg),
            ("peer_sent_border", t.peer_sent_border),
            ("peer_received_border", t.peer_received_border),
            ("command_bg", t.command_bg),
            ("user_bg", t.user_bg),
            ("stats_bg", t.stats_bg),
            ("activity_bg", t.activity_bg),
        ];
        for (i, (a_role, a)) in colors.iter().enumerate() {
            for (b_role, b) in &colors[i + 1..] {
                assert_ne!(a, b, "one-accent {a_role} and {b_role} must differ");
            }
        }
    }

    /// A theme with no `comment`/`gutter` starts at the background instead and
    /// walks toward the text colour: a light theme (white page, dark text)
    /// still gets a readable `muted`, darker than the page it started from.
    #[test]
    fn a_light_theme_without_a_dim_colour_starts_at_the_background() {
        let t = fixture(LIGHT_THEME_WITHOUT_DIM, ColorDepth::TrueColor);
        assert_eq!(t.faint, Color::DarkGray, "the fixture names no dim colour");
        let background =
            rgb(t.background.expect("the fixture names a page")).expect("the page is RGB");
        let muted = rgb(t.muted).expect("muted is RGB");
        assert_ne!(muted, background, "the walk moved off the page");
        for surface in [
            t.background,
            Some(t.user_bg),
            Some(t.command_bg),
            Some(t.stats_bg),
            Some(t.activity_bg),
        ]
        .into_iter()
        .flatten()
        {
            clears(
                "light-without-dim",
                "muted",
                t.muted,
                surface,
                ColorDepth::TrueColor,
            );
        }
        // Toward the text, never away from it: darker than the white page.
        let sum = |(r, g, b): Rgb| i32::from(r) + i32::from(g) + i32::from(b);
        assert!(
            sum(muted) < sum(background),
            "muted walked from the page toward the text"
        );
    }

    /// A theme whose own text colour does not reach the line keeps it as
    /// `muted`: the walk stops at the text colour and never goes past it
    /// toward black or white.
    #[test]
    fn a_theme_with_a_weak_text_colour_keeps_it_as_muted() {
        let t = fixture(WEAK_TEXT_THEME, ColorDepth::TrueColor);
        let text = rgb(t.assistant).expect("the text is RGB");
        let page = rgb(t.background.expect("the fixture names a page")).expect("RGB");
        assert!(
            contrast::contrast_ratio(text, page) < contrast::MIN_TEXT_CONTRAST,
            "the fixture's text really does miss the line"
        );
        assert_eq!(t.muted, t.assistant, "muted is the text colour itself");
    }

    /// A light theme works the same way as a dark one: `muted` mixes toward
    /// the (dark) text colour, never toward white, so it lands below the
    /// faint grey instead of above it — and must actually move, since the
    /// faint grey is unreadable on a white page.
    #[test]
    fn a_light_theme_reaches_text_contrast_by_mixing_toward_its_text() {
        let t = fixture(LIGHT_THEME, ColorDepth::TrueColor);
        let faint = rgb(t.faint).expect("the fixture names a dim colour");
        let muted = rgb(t.muted).expect("muted is RGB");
        let background = rgb(t.background.expect("the fixture names a page")).expect("RGB");
        assert!(
            contrast::contrast_ratio(faint, background) < contrast::MIN_TEXT_CONTRAST,
            "the fixture's faint grey really is unreadable on white"
        );
        assert_ne!(muted, faint, "the raise moved the colour");
        for surface in [
            t.background,
            Some(t.user_bg),
            Some(t.command_bg),
            Some(t.stats_bg),
            Some(t.activity_bg),
        ]
        .into_iter()
        .flatten()
        {
            clears("light", "muted", t.muted, surface, ColorDepth::TrueColor);
        }
        // Mixed toward the text, not away from it: darker than the faint grey.
        let sum = |(r, g, b): Rgb| i32::from(r) + i32::from(g) + i32::from(b);
        assert!(
            sum(muted) < sum(faint),
            "muted is darker than faint on a light theme"
        );
    }

    /// On a light theme no raised reasoning role may read worse than the plain
    /// dimmed colour it comes from, on the surface that role is drawn on — the
    /// page for the text roles and the code block, the lifted span for inline
    /// code — and the text role itself reaches the AA line on the page.
    #[test]
    fn light_theme_reasoning_roles_read_no_worse_than_the_dimmed_colours() {
        for (label, toml) in [
            ("light", LIGHT_THEME),
            ("light-without-dim", LIGHT_THEME_WITHOUT_DIM),
        ] {
            let t = fixture(toml, ColorDepth::TrueColor);
            let page = t.background.expect("the fixture names a page");
            let lifted = lighten_block_bg(Color::Reset);
            let roles: [(&str, Color, Color, Color); 9] = [
                ("text", t.reasoning_md.text, t.assistant, page),
                ("heading1", t.reasoning_md.heading1, t.user, page),
                ("heading", t.reasoning_md.heading, t.warn, page),
                ("code block", t.reasoning_md.code_block, t.success, page),
                ("link", t.reasoning_md.link, t.user, page),
                ("list bullet", t.reasoning_md.list_bullet, t.warn, page),
                ("bold", t.reasoning_md.bold, t.assistant, page),
                ("italic", t.reasoning_md.italic, t.assistant, page),
                ("code span", t.reasoning_md.code_span, t.assistant, lifted),
            ];
            for (role, raised, source, surface) in roles {
                let dimmed = dim_color(source, REASONING_DIM);
                // A named colour has no components to measure, and passes
                // through the raise unchanged — it equals its own dimming.
                let (Some(fg), Some(d_fg)) = (rgb(raised), rgb(dimmed)) else {
                    assert_eq!(
                        raised, dimmed,
                        "{label}: reasoning {role} changed a named colour"
                    );
                    continue;
                };
                let bg = rgb(surface).expect("the surface is RGB");
                let got = contrast::contrast_ratio(fg, bg);
                let want = contrast::contrast_ratio(d_fg, bg);
                assert!(
                    got + 1e-9 >= want,
                    "{label}: reasoning {role} {fg:?} on {bg:?} is {got:.2}, \
                     below the plain dimmed colour's {want:.2}"
                );
            }
            clears(
                label,
                "reasoning text",
                t.reasoning_md.text,
                page,
                ColorDepth::TrueColor,
            );
        }
    }

    /// A theme that names no page background is measured on the surfaces it
    /// does have — the block backgrounds — and still clears the line there.
    #[test]
    fn a_theme_without_a_background_is_measured_on_the_surfaces_it_has() {
        let t = fixture(THEME_WITHOUT_BACKGROUND, ColorDepth::TrueColor);
        assert!(t.background.is_none(), "the fixture names no background");
        for surface in [t.user_bg, t.command_bg, t.stats_bg, t.activity_bg] {
            clears("no-page", "muted", t.muted, surface, ColorDepth::TrueColor);
        }
    }

    /// Hover moves an RGB background away from its resting colour: lighter on a
    /// dark surface, darker on a light one; `Reset` follows the theme's RGB page
    /// colour when named, stays untouched without a page, and named/indexed
    /// colours fall back without panicking; and at 256/16 colours the shifted
    /// background maps to a different palette entry than the resting one —
    /// including a `Reset` cell on the page, whose resting entry is the page's.
    #[test]
    fn hover_bg_shifts_surfaces_and_survives_quantization() {
        let t = Theme::default();
        let dark = t.user_bg;
        let page = t.background.expect("the default theme names a page");
        let hovered = hover_bg(dark, t.background, ColorDepth::TrueColor);
        let (resting, lifted) = (
            rgb(dark).expect("user_bg is RGB"),
            rgb(hovered).expect("hover is RGB"),
        );
        assert!(
            lifted.0 > resting.0 && lifted.1 > resting.1 && lifted.2 > resting.2,
            "a dark surface lightens: {resting:?} -> {lifted:?}"
        );
        let light = Color::Rgb(0xf0, 0xf0, 0xf0);
        let hovered_light = hover_bg(light, None, ColorDepth::TrueColor);
        let darkened = rgb(hovered_light).expect("hover is RGB");
        assert!(
            darkened.0 < 0xf0 && darkened.1 < 0xf0 && darkened.2 < 0xf0,
            "a light surface darkens: {darkened:?}"
        );
        assert_eq!(
            hover_bg(Color::Reset, Some(light), ColorDepth::TrueColor),
            hovered_light,
            "Reset follows the theme's page colour when it names one"
        );
        for named in [Color::Red, Color::Indexed(9)] {
            assert!(
                rgb(hover_bg(named, t.background, ColorDepth::TrueColor)).is_some(),
                "{named:?} still paints a surface"
            );
        }
        // Without a page there is no surface to shift, and a guessed patch
        // could hide dark text on a light terminal: the cell stays untouched.
        for depth in [
            ColorDepth::TrueColor,
            ColorDepth::Ansi256,
            ColorDepth::Ansi16,
        ] {
            assert_eq!(
                hover_bg(Color::Reset, None, depth),
                Color::Reset,
                "hover is unavailable without a known page at {depth:?}"
            );
        }
        for depth in [ColorDepth::Ansi256, ColorDepth::Ansi16] {
            for bg in [dark, light, t.activity_bg] {
                let hovered = hover_bg(bg, t.background, depth);
                assert_ne!(
                    capr::map_color(bg, depth),
                    capr::map_color(hovered, depth),
                    "{bg:?} hover must remain visible at {depth:?}"
                );
            }
            // A `Reset` cell rests on the page, so the comparison is against
            // the page's palette entry: the default dark page, a light page
            // and a named page all have to map somewhere else.
            for page in [page, light, Color::Red] {
                let hovered = hover_bg(Color::Reset, Some(page), depth);
                let (resting, lifted) = (
                    shown(page, depth).expect("the page has a palette entry"),
                    shown(hovered, depth).expect("hover paints a colour"),
                );
                assert_ne!(
                    resting, lifted,
                    "Reset on {page:?} must change the mapped background at {depth:?}"
                );
            }
        }
    }

    /// At 16 colours the terminal picks its own RGB for the names it is given,
    /// so no contrast can be measured there: hover keeps the cell's foreground
    /// even where the truecolour calculation would have raised it.
    #[test]
    fn hover_at_16_colours_leaves_the_foreground_untouched() {
        // A mid grey on a dark surface clears AA, and a 10% lift of the
        // background drops it below the line — the pair truecolour raises back.
        let fg = Color::Rgb(0x90, 0x90, 0x90);
        let bg = Color::Rgb(0x20, 0x20, 0x20);
        let (raised, _) = hover_colors(fg, bg, None, ColorDepth::TrueColor);
        assert_ne!(raised, fg, "truecolour raises the pair back to AA");
        let hovered_bg = hover_bg(bg, None, ColorDepth::Ansi16);
        assert_ne!(
            hovered_bg, bg,
            "the 16-colour hover still shifts the background"
        );
        assert_eq!(
            hover_colors(fg, bg, None, ColorDepth::Ansi16),
            (fg, hovered_bg),
            "16 colours keeps the foreground it cannot measure"
        );
    }

    /// A hovered cell keeps the theme's `muted` text readable at the AA line —
    /// on the default dark theme and a light fixture, at truecolour and 256
    /// colours, for every surface a hover target can sit on.
    #[test]
    fn hovering_a_surface_keeps_muted_text_readable() {
        for depth in [ColorDepth::TrueColor, ColorDepth::Ansi256] {
            let dark = Theme::load(None, depth);
            let light = fixture(LIGHT_THEME, depth);
            for (name, t) in [("tokyonight", &dark), ("light", &light)] {
                for surface in [
                    t.background,
                    Some(t.user_bg),
                    Some(t.command_bg),
                    Some(t.stats_bg),
                    Some(t.activity_bg),
                ]
                .into_iter()
                .flatten()
                {
                    let (fg, bg) = hover_colors(t.muted, surface, t.background, depth);
                    clears(name, "muted on hover", fg, bg, depth);
                }
            }
        }
    }

    /// A light theme: white page, near-black text, a faint grey that cannot be
    /// read on it.
    const LIGHT_THEME: &str = r##"
[palette]
bg = "#ffffff"
fg = "#202124"
comment = "#9aa0a6"
bg_user = "#f1f3f4"
bg_command = "#e8eaed"
bg_stats = "#f8f9fa"

[ui]
background = "$bg"
foreground = "$fg"
gutter = "$comment"
"##;

    /// The same light theme with no `comment`/`gutter`: `muted` has to start
    /// at the background instead.
    const LIGHT_THEME_WITHOUT_DIM: &str = r##"
[palette]
bg = "#ffffff"
fg = "#202124"
bg_user = "#f1f3f4"
bg_command = "#e8eaed"
bg_stats = "#f8f9fa"

[ui]
background = "$bg"
foreground = "$fg"
"##;

    /// Pale tinted blocks, which a 16-colour terminal is given bright hues for.
    const CREAM_THEME: &str = r##"
[palette]
bg_user = "#f4f0d9"
bg_command = "#fdf6e3"
bg_stats = "#e0f2fe"
"##;

    /// A theme that names one accent only: both accent roles resolve to blue.
    const ONE_ACCENT_THEME: &str = r##"
[palette]
fg = "#d0d8e8"
comment = "#606a80"
blue = "#4488ff"
bg_user = "#181c26"
bg_command = "#202430"
bg_stats = "#1c202a"
"##;

    /// A light theme that names one block; the others take the dark fallbacks.
    const ONE_LIGHT_BLOCK_THEME: &str = r##"
[palette]
bg_command = "#fdf6e3"
"##;

    /// A light theme whose text colour itself misses the line on white:
    /// `muted` must be that colour, not a walk past it.
    const WEAK_TEXT_THEME: &str = r##"
[palette]
bg = "#ffffff"
fg = "#777777"
comment = "#555555"
bg_user = "#ffffff"
bg_command = "#ffffff"
bg_stats = "#ffffff"

[ui]
background = "$bg"
foreground = "$fg"
gutter = "$comment"
"##;

    /// A dark theme with the page background removed: the block backgrounds
    /// are all the surfaces muted text is drawn on, and the expanded section's
    /// surface is derived — the page it would have blended toward is absent.
    const THEME_WITHOUT_BACKGROUND: &str = r##"
[palette]
bg = "#16161e"
fg = "#c0caf5"
comment = "#565f89"
cyan = "#7dcfff"
yellow = "#e0af68"
green = "#9ece6a"
red = "#f7768e"
bg_user = "#1e2030"
bg_command = "#24283b"
bg_stats = "#222436"

[ui]
foreground = "$fg"
gutter = "$comment"
"##;

    /// The default theme's palette with `bg_activity` left out: the
    /// command-to-page blend lands within a couple of levels of `bg_user`.
    const INCOMPLETE_TOKYONIGHT_THEME: &str = r##"
[palette]
bg = "#1a1b26"
fg = "#c0caf5"
comment = "#565f89"
bg_user = "#1e2030"
bg_command = "#24283b"
bg_stats = "#222436"

[ui]
background = "$bg"
foreground = "$fg"
gutter = "$comment"
"##;

    /// A theme whose three blocks share one colour and which names no page: the
    /// blend has nothing to sit apart from without a nudge.
    const ONE_COLOUR_BLOCKS_THEME: &str = r##"
[palette]
fg = "#c0caf5"
comment = "#565f89"
bg_user = "#1c1e24"
bg_command = "#1c1e24"
bg_stats = "#1c1e24"

[ui]
foreground = "$fg"
gutter = "$comment"
"##;
}
