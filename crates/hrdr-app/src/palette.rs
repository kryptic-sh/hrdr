//! Chat-role color resolution from an hjkl theme, shared by the frontends.
//!
//! hrdr reuses hjkl's theme system (a palette + `[ui]` styles TOML). The
//! mapping from that editor-oriented palette onto hrdr's *chat roles* — which
//! palette entries feed which role, and in what fallback order — lives here,
//! above any renderer. Each role resolves to an RGB triple or `None` (the
//! theme doesn't cover it); a frontend converts to its own color type and
//! applies its own medium-appropriate final fallbacks (ANSI names in the
//! terminal).

use hjkl_theme::Theme as HjklTheme;
use hjkl_theme::loader;

/// An RGB triple resolved from a theme.
pub type Rgb = (u8, u8, u8);

/// hrdr's chat-role colors as resolved from an hjkl theme (before frontend
/// fallbacks).
#[derive(Debug, Clone, Copy, Default)]
pub struct ChatPalette {
    /// Window/terminal background.
    pub background: Option<Rgb>,
    /// User prompt accent (the `❯` and user text).
    pub user: Option<Rgb>,
    /// User prompt background.
    pub user_bg: Option<Rgb>,
    /// Assistant message text.
    pub assistant: Option<Rgb>,
    /// Decoration nobody has to read: borders, separators, the scrollbar,
    /// rules, blank cells and art. Keeps the theme's own dim colour.
    pub faint: Option<Rgb>,
    /// Attention color: tool names, the inference loader.
    pub warn: Option<Rgb>,
    /// Slash-command output block background.
    pub command_bg: Option<Rgb>,
    /// Per-turn stats block background.
    pub stats_bg: Option<Rgb>,
    /// An expanded activity section's background: the member rows, the gap rows
    /// between them and the bodies opened under a row.
    pub activity_bg: Option<Rgb>,
    /// Sent/relayed peer message block background.
    pub peer_sent_bg: Option<Rgb>,
    /// Received peer message block background.
    pub peer_received_bg: Option<Rgb>,
    /// The bar drawn down the left of the user's own surfaces (the prompt block
    /// and the input pane).
    pub prompt_border: Option<Rgb>,
    /// The bar drawn down the left of a sent/relayed peer message block.
    pub peer_sent_border: Option<Rgb>,
    /// The bar drawn down the left of a received peer message block.
    pub peer_received_border: Option<Rgb>,
    /// Success marks (tool ✓).
    pub success: Option<Rgb>,
    /// Error marks (tool ✗).
    pub error: Option<Rgb>,
    /// Secondary accent (blue).
    pub accent: Option<Rgb>,
    /// Tertiary accent (magenta/purple).
    pub accent2: Option<Rgb>,
}

/// Load an hjkl theme from a spec — a baked-in theme name
/// ([`crate::BUILTIN_THEMES`]) or a theme TOML path. `None`, an unknown name,
/// or a file that fails to parse all fall back to the default baked-in theme
/// (Tokyo Night), and — should that ever fail to parse — to hjkl's bundled
/// default.
pub fn load_hjkl_theme(spec: Option<&str>) -> HjklTheme {
    let fallback = || {
        HjklTheme::from_toml_str(crate::BUILTIN_THEMES[0].1)
            .unwrap_or_else(|_| loader::default_theme())
    };
    let Some(s) = spec else { return fallback() };
    match crate::builtin_theme_toml(s) {
        Some(toml) => HjklTheme::from_toml_str(toml).unwrap_or_else(|_| fallback()),
        None => HjklTheme::from_path(std::path::Path::new(s)).unwrap_or_else(|_| fallback()),
    }
}

impl ChatPalette {
    /// [`load_hjkl_theme`] + [`ChatPalette::from_hjkl`].
    pub fn load(path: Option<&str>) -> Self {
        Self::from_hjkl(&load_hjkl_theme(path))
    }

    /// Map an hjkl theme's palette + UI styles onto hrdr's chat roles.
    pub fn from_hjkl(t: &HjklTheme) -> Self {
        let rgb = |c: hjkl_theme::Color| (c.r, c.g, c.b);
        let pal = |name: &str| t.palette.get(name).copied().map(rgb);
        // The syntect code-block background is the natural tool bg fallback.
        let panel = crate::panel_bg_rgb(crate::HighlightTheme::Dark);
        Self {
            background: t.ui.background.map(rgb),
            // Tokyo Night calls this `cyan`; some palettes name it `teal`.
            user: pal("cyan").or_else(|| pal("teal")).or_else(|| pal("blue")),
            user_bg: pal("bg_user")
                .or_else(|| pal("ui_selection"))
                .or(Some((0, 48, 60))),
            assistant: t.ui.foreground.map(rgb).or_else(|| pal("fg")),
            faint: t.ui.gutter.map(rgb).or_else(|| pal("comment")),
            warn: pal("yellow"),
            command_bg: pal("bg_command")
                .or_else(|| pal("ui_cursorline"))
                .or(Some(panel)),
            stats_bg: pal("bg_stats").or_else(|| pal("ui_cursorline")),
            activity_bg: pal("bg_activity"),
            peer_sent_bg: pal("bg_peer_sent"),
            peer_received_bg: pal("bg_peer_received"),
            prompt_border: pal("border_prompt")
                .or_else(|| pal("magenta_moon"))
                .or_else(|| pal("magenta")),
            peer_sent_border: pal("border_peer_sent"),
            peer_received_border: pal("border_peer_received"),
            success: pal("green"),
            error: t.ui.diagnostic_error.map(rgb).or_else(|| pal("red")),
            accent: pal("blue").or_else(|| pal("cyan")),
            accent2: pal("magenta")
                .or_else(|| pal("purple"))
                .or_else(|| pal("blue")),
        }
    }
}
