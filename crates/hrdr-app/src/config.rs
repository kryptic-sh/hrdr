//! Frontend/display configuration shared by hrdr's frontends: [`UiConfig`]
//! (the knobs that affect how a frontend renders and behaves, split out of
//! `hrdr_agent::AgentConfig` so the core agent crate stays
//! representation-agnostic) plus the config-string ⇄ enum mappings for the
//! display modes, so every frontend resolves and persists settings identically.
//!
//! # Validation policy
//!
//! The enum-like display settings (`icons`, `glyph_mode`, `color`,
//! `statusbar`, `statusbar_renderer`, `layout`) are validated by
//! [`UiConfig::validate`]: an unrecognized value produces a
//! **warning** that names the valid options, rather than silently falling back
//! to the default. These are cosmetic per-frontend preferences — a typo should
//! not refuse to start the whole app — so they warn and default, unlike the
//! agent-side config-file values that are hard errors (see
//! `hrdr_agent::config`). Because a bad value defaults the same way whether it
//! came from the file or a `HRDR_*` env var, [`UiConfig::validate`] checks the
//! resolved value and does not distinguish the two sources.

use hrdr_agent::parse_env_bool;

use std::collections::BTreeMap;

use crate::display::{
    ColorDepth,
    ColorMode,
    GlyphMode,
    Glyphs,
    parse_color_mode,
    parse_glyph_mode,
};

/// Default lifetime (in turns) a completed TODO item stays visible before it's
/// pruned: the turn it finishes plus four more.
pub const DEFAULT_TODO_TTL_TURNS: u64 = 5;

/// Max active task rows the TODO panel lists before folding the rest behind its
/// `more` row.
pub const DEFAULT_TODO_PANEL_MAX_ITEMS: u16 = 5;

/// Max text rows the input box auto-grows to.
pub const INPUT_MAX_ROWS: u16 = 5;

/// Frontend/display configuration. Loaded from the same
/// `~/.config/hrdr/config.toml` + `HRDR_*` env vars as
/// [`hrdr_agent::AgentConfig`] (precedence: env > file > default) — the file
/// keys and env names are unchanged; only the owning crate moved.
#[derive(Debug, Clone)]
pub struct UiConfig {
    /// Input discipline for the TUI: `true` = vim (hjkl), `false` = plain
    /// claude-style input (default). CLI `--vim`.
    pub vim_mode: bool,
    /// Path to an hjkl theme TOML; `None` uses the bundled default.
    pub theme: Option<String>,
    /// Follow the focused agent's model with a matching theme: at startup and
    /// whenever focus changes, apply the theme for the focused agent's provider
    /// (or its `[model_themes]` rule), falling back to `theme`. Off by default,
    /// and a manual `/theme <spec>` pick turns it off for the session. CLI
    /// `--follow-model-theme`.
    pub follow_model_theme: bool,
    /// `[model_themes]` overrides for [`Self::follow_model_theme`]: a key naming
    /// a provider (`claude`), a `provider://model`, or a bare model id, mapped
    /// to a theme spec. An explicit entry wins over the provider default.
    pub model_themes: BTreeMap<String, String>,
    /// Icon set for the TUI: `nerd` (default), `unicode`, or `ascii`. `None`
    /// resolves to nerd (there's no portable way to probe the terminal font).
    pub icons: Option<String>,
    /// Glyph set for the whole TUI: `auto` (default; detect from the locale and
    /// `TERM`), `unicode`, or `ascii` (see [`GlyphMode`]). CLI `--glyph-mode`.
    pub glyph_mode: Option<String>,
    /// Colour depth: `auto` (default; detect from
    /// `NO_COLOR`/`COLORTERM`/`WT_SESSION`/`TERM`), `always`, `256`, `16`, or
    /// `never` (see [`ColorMode`]). CLI `--color`.
    pub color: Option<String>,
    /// Status-bar mode: `none`, `truncate` (default), or `wrap` (see
    /// [`StatusBarMode`]).
    pub statusbar: Option<String>,
    /// Which renderer owns the status row when no `statusline_command` is set:
    /// `hudr` (default) draws it with the embedded hudr renderer, `native`
    /// keeps the built-in sections (see [`StatusBarRenderer`]). CLI
    /// `--statusbar-renderer`.
    pub statusbar_renderer: Option<String>,
    /// hrdr's `[hudr]` table: overrides layered over hudr's own config file, as
    /// raw TOML. hudr owns the schema and the merge, so a partial table changes
    /// only the keys it names and hrdr never duplicates the schema.
    pub hudr: Option<toml::Value>,
    /// Shell command whose stdout replaces the built-in status bar, e.g. `hudr`.
    /// It receives the JSON state document on stdin and prints one line of ANSI.
    /// `None` keeps the built-in bar. CLI `--statusline-command`.
    pub statusline_command: Option<String>,
    /// How often the status-line command is re-run while a turn is in flight, in
    /// seconds. Default 1; `0` re-runs it on events only (turn start/finish,
    /// usage or count changes, a rename, a resize). CLI
    /// `--statusline-interval-secs`.
    pub statusline_interval_secs: u64,
    /// Whether the status row wears the block's blank row above and below it.
    /// Default `false`: the row sits flush against the input box and the bottom
    /// of the screen, keeping only the transcript's left/right padding.
    /// `true` is the padded style with a blank row either side. CLI
    /// `--statusline-padded`.
    pub statusline_padded: bool,
    /// Transcript layout style: `comfy` (default; a blank pad row above and
    /// below every block) or `compact` (no blank pad rows at all), see
    /// [`LayoutStyle`]. CLI `--layout`.
    pub layout: Option<String>,
    /// Ring the terminal bell when a turn finishes (after a short minimum
    /// duration, so quick turns stay quiet). Default `true`.
    pub bell: bool,
    /// Show the model's reasoning blocks in full (toggle at runtime with
    /// `/thinking`). Default `false`. CLI `--thinking`.
    pub thinking: bool,
    /// On TUI startup, resume the most recent session for the cwd. Default
    /// `true`.
    pub auto_resume: bool,
    /// How many turns a completed TODO item stays visible before it's pruned.
    /// Default [`DEFAULT_TODO_TTL_TURNS`].
    pub todo_ttl: u64,
    /// Max active task rows the TODO panel lists before folding the rest behind
    /// its `more` row. Minimum 1; default [`DEFAULT_TODO_PANEL_MAX_ITEMS`].
    pub todo_panel_max_items: u16,
    /// Max transcript entries kept in the scrollback buffer. Older entries are
    /// evicted from the front to keep render performance stable. Default
    /// [`hrdr_agent::DEFAULT_SCROLLBACK`].
    pub scrollback: usize,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            vim_mode: false,
            theme: None,
            follow_model_theme: false,
            model_themes: BTreeMap::new(),
            icons: None,
            glyph_mode: None,
            color: None,
            statusbar: None,
            statusbar_renderer: None,
            hudr: None,
            statusline_command: None,
            statusline_interval_secs: 1,
            statusline_padded: false,
            layout: None,
            bell: true,
            thinking: false,
            auto_resume: true,
            todo_ttl: DEFAULT_TODO_TTL_TURNS,
            todo_panel_max_items: DEFAULT_TODO_PANEL_MAX_ITEMS,
            scrollback: hrdr_agent::DEFAULT_SCROLLBACK,
        }
    }
}

/// Launch-time UI values that outrank a config reload. Mirrors
/// [`hrdr_agent::LaunchOverrides`] for [`UiConfig`]: a CLI flag is an explicit
/// choice for this run, so editing `config.toml` or running `/reload` must not
/// silently replace it. Startup and hot-reload both go through
/// [`UiLaunchOverrides::apply`], keeping a single source of truth.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UiLaunchOverrides {
    pub vim_mode: Option<bool>,
    pub theme: Option<String>,
    pub follow_model_theme: Option<bool>,
    pub auto_resume: Option<bool>,
    pub bell: Option<bool>,
    pub thinking: Option<bool>,
    pub icons: Option<String>,
    pub glyph_mode: Option<String>,
    pub color: Option<String>,
    pub statusbar: Option<String>,
    pub statusbar_renderer: Option<String>,
    /// Raw value passed to `--statusline-command`. An empty or blank string
    /// explicitly clears any file/env command via
    /// [`UiConfig::set_statusline_command`], so `Some("")` outranks a
    /// configured command on reload too.
    pub statusline_command: Option<String>,
    pub statusline_interval_secs: Option<u64>,
    pub statusline_padded: Option<bool>,
    pub layout: Option<String>,
    pub todo_ttl: Option<u64>,
    pub todo_panel_max_items: Option<u16>,
}

impl UiLaunchOverrides {
    /// Layer the launch flags onto a [`UiConfig`] (both at startup and after a
    /// config reload).
    pub fn apply(&self, ui: &mut UiConfig) {
        if let Some(vim) = self.vim_mode {
            ui.vim_mode = vim;
        }
        if let Some(t) = &self.theme {
            ui.theme = Some(t.clone());
        }
        if let Some(follow) = self.follow_model_theme {
            ui.follow_model_theme = follow;
        }
        if let Some(auto_resume) = self.auto_resume {
            ui.auto_resume = auto_resume;
        }
        if let Some(bell) = self.bell {
            ui.bell = bell;
        }
        if let Some(thinking) = self.thinking {
            ui.thinking = thinking;
        }
        if let Some(i) = &self.icons {
            ui.icons = Some(i.clone());
        }
        if let Some(g) = &self.glyph_mode {
            ui.glyph_mode = Some(g.clone());
        }
        if let Some(c) = &self.color {
            ui.color = Some(c.clone());
        }
        if let Some(s) = &self.statusbar {
            ui.statusbar = Some(s.clone());
        }
        if let Some(s) = &self.statusbar_renderer {
            ui.statusbar_renderer = Some(s.clone());
        }
        if let Some(s) = &self.statusline_command {
            ui.set_statusline_command(s.clone());
        }
        if let Some(n) = self.statusline_interval_secs {
            ui.statusline_interval_secs = n;
        }
        if let Some(padded) = self.statusline_padded {
            ui.statusline_padded = padded;
        }
        if let Some(style) = &self.layout {
            ui.layout = Some(style.clone());
        }
        if let Some(n) = self.todo_ttl {
            ui.todo_ttl = n;
        }
        if let Some(n) = self.todo_panel_max_items {
            ui.set_todo_panel_max_items(n);
        }
    }
}

/// Combined launch-time overrides (agent + UI) that outrank a config reload.
#[derive(Debug, Clone, Default)]
pub struct LaunchOverrides {
    pub agent: hrdr_agent::LaunchOverrides,
    pub ui: UiLaunchOverrides,
    /// The `--sandbox`-family flag in force at launch, if any: a config reload
    /// does not advise a restart while this flag decides the mode (unless
    /// `builtin_jail` keeps built-in `prisoner` in `jail`). Cleared if a forced
    /// jail replaces the launch sandbox.
    pub sandbox_flag: Option<hrdr_tools::SandboxMode>,
    /// The mode an `--agent` profile declared at launch, if any: a config
    /// reload does not advise a restart while that declaration decides the
    /// mode (without a `sandbox_flag`).
    pub declared_sandbox: Option<hrdr_tools::SandboxMode>,
    /// Whether `--agent` selected the built-in `prisoner` (with its `jail`
    /// still declared), which keeps `jail` under every sandbox flag.
    pub builtin_jail: bool,
    /// The `--agent` profile the main agent launched as, by its resolved name:
    /// what the agent list labels the main row with, on a fresh launch and on a
    /// resume alike — a resume labels the row with it without rewriting the
    /// resumed session's recorded profile. `None` for the built-in main agent.
    pub profile: Option<String>,
    /// Whether `--trust`/`--trust-always` was typed at launch. Used with
    /// `sandbox_flag` to decide hub/remote resumes of a jailed session.
    pub trust_flag: bool,
}

impl LaunchOverrides {
    /// Whether the launch included an explicit typed flag that asks for a
    /// non-jailed session (`--trust`/`--trust-always`, or a non-jail sandbox
    /// flag). A jailed session resumed without an interactive prompt uses this
    /// to decide whether staying outside jail was explicitly requested.
    pub fn explicit_outside_jail(&self) -> bool {
        self.trust_flag
            || self
                .sandbox_flag
                .is_some_and(|mode| mode != hrdr_tools::SandboxMode::Jail)
    }
}

/// Subset of config.toml the UI layer parses; all fields optional. Unknown
/// keys (the agent's) are ignored, and vice versa — both layers read the same
/// file leniently.
#[derive(serde::Deserialize, Default)]
struct UiFileConfig {
    vim: Option<bool>,
    theme: Option<String>,
    follow_model_theme: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_model_themes")]
    model_themes: Option<BTreeMap<String, String>>,
    icons: Option<String>,
    glyph_mode: Option<String>,
    #[serde(default, deserialize_with = "deserialize_string_or_int")]
    color: Option<String>,
    statusbar: Option<String>,
    statusbar_renderer: Option<String>,
    hudr: Option<toml::Value>,
    statusline_command: Option<String>,
    statusline_interval_secs: Option<u64>,
    statusline_padded: Option<bool>,
    layout: Option<String>,
    bell: Option<bool>,
    thinking: Option<bool>,
    auto_resume: Option<bool>,
    todo_ttl: Option<u64>,
    todo_panel_max_items: Option<u16>,
    scrollback: Option<usize>,
}

/// `Option<String>`, but a bare integer is accepted and stringified: TOML has no
/// unquoted strings, so `color = 16` is an integer, and a plain `Option<String>`
/// rejects the whole document — which `read_config_file` treats as an absent
/// file, silently dropping *every* UI key, not just this one. The value reaches
/// `ColorMode` as the same `"16"` its quoted spelling gives it.
fn deserialize_string_or_int<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum StringOrInt {
        String(String),
        Integer(i64),
    }
    let value: Option<StringOrInt> = serde::Deserialize::deserialize(deserializer)?;
    Ok(value.map(|value| match value {
        StringOrInt::String(text) => text,
        StringOrInt::Integer(n) => n.to_string(),
    }))
}

/// `Option<BTreeMap<String, String>>` for `[model_themes]`, keeping only the
/// table's string-valued keys: one rule with a non-string value (`gpt-5 = 5`)
/// must not fail the document — `read_config_file` reads a failed parse as "no
/// file at all", silently dropping every other UI key with it. A value that is
/// not a table reads as no rules. The agent's own read of the file already
/// treats the table as opaque TOML, so both readers still accept the file.
fn deserialize_model_themes<'de, D>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value: Option<toml::Value> = serde::Deserialize::deserialize(deserializer)?;
    Ok(value.map(|value| {
        value
            .as_table()
            .into_iter()
            .flatten()
            .filter_map(|(key, value)| value.as_str().map(|v| (key.clone(), v.to_string())))
            .collect()
    }))
}

impl UiConfig {
    /// Load with precedence env > config file > defaults. Lenient like
    /// [`hrdr_agent::AgentConfig::load`]: a malformed file is treated as
    /// absent (the agent-side `load_checked` already surfaces the warning).
    pub fn load() -> Self {
        Self::load_diagnosed().0
    }

    /// Load, returning the config alongside any warnings about unrecognized
    /// enum-like settings (see [`validate`](Self::validate)). The frontends
    /// surface the warnings as a startup notice; [`load`](Self::load) drops them.
    pub fn load_diagnosed() -> (Self, Vec<String>) {
        let mut cfg = Self::default();
        if let Some(fc) = hrdr_agent::read_config_file::<UiFileConfig>() {
            cfg.apply_file(fc);
        }
        cfg.apply_env();
        let warnings = cfg.validate();
        (cfg, warnings)
    }

    /// The glyph set the TUI should draw with, resolved against the live
    /// environment. An explicit `glyph_mode` ignores it entirely.
    pub fn glyphs(&self) -> Glyphs {
        parse_glyph_mode(self.glyph_mode.as_deref()).resolve()
    }

    /// The colour depth the TUI should draw with, resolved against the live
    /// environment. An explicit `color` ignores it entirely (including
    /// `NO_COLOR`, which a user asking for colour overrides).
    pub fn color_depth(&self) -> ColorDepth {
        parse_color_mode(self.color.as_deref()).resolve()
    }

    /// Set the TODO panel's page size, clamped to at least one row: a zero page
    /// would hide every active task behind the `more` row. Every source (file,
    /// `HRDR_*` env, CLI flag) goes through here, so none can bypass the floor.
    pub fn set_todo_panel_max_items(&mut self, value: u16) {
        self.todo_panel_max_items = value.max(1);
    }

    /// Set (or clear, with an empty/blank command) the status-line command. Every
    /// source goes through here, so an empty string means "no command" whichever
    /// one it came from rather than a command that prints nothing and fails on
    /// every refresh.
    pub fn set_statusline_command(&mut self, value: impl Into<String>) {
        let value = value.into();
        self.statusline_command = (!value.trim().is_empty()).then_some(value);
    }

    /// Warn about unrecognized enum-like settings, naming the valid options for
    /// each (`icons`, `glyph_mode`, `color`, `statusbar`, `statusbar_renderer`,
    /// `layout`). A warning, not an error: the setting falls back to its default
    /// (see the config module docs). Checks the resolved value, so it covers
    /// both the config file and `HRDR_*` env.
    pub fn validate(&self) -> Vec<String> {
        /// Recognized spellings for one setting, and the canonical options to
        /// print. `recognized` includes aliases the `from_config` mappings
        /// accept; `options` is the short human-facing list.
        fn check(
            warnings: &mut Vec<String>,
            field: &str,
            value: Option<&str>,
            recognized: &[&str],
            options: &str,
        ) {
            if let Some(raw) = value {
                let v = raw.trim().to_ascii_lowercase();
                if !recognized.contains(&v.as_str()) {
                    warnings.push(format!(
                        "{field} = \"{raw}\" is not a known value (valid: {options}); \
                         using the default"
                    ));
                }
            }
        }
        let mut warnings = Vec::new();
        check(
            &mut warnings,
            "icons",
            self.icons.as_deref(),
            &["nerd", "unicode", "ascii"],
            "nerd, unicode, ascii",
        );
        if let Some(raw) = self.glyph_mode.as_deref()
            && raw.parse::<GlyphMode>().is_err()
        {
            warnings.push(format!(
                "glyph_mode = \"{raw}\" is not a known value (valid: auto, unicode, ascii); \
                 using the default"
            ));
        }
        if let Some(raw) = self.color.as_deref()
            && raw.parse::<ColorMode>().is_err()
        {
            warnings.push(format!(
                "color = \"{raw}\" is not a known value (valid: auto, always, 256, 16, never); \
                 using the default"
            ));
        }
        check(
            &mut warnings,
            "statusbar",
            self.statusbar.as_deref(),
            &["none", "off", "hidden", "truncate", "wrap"],
            "none, truncate, wrap",
        );
        check(
            &mut warnings,
            "statusbar_renderer",
            self.statusbar_renderer.as_deref(),
            &["hudr", "native"],
            "hudr, native",
        );
        check(
            &mut warnings,
            "layout",
            self.layout.as_deref(),
            &["comfy", "compact"],
            "comfy, compact",
        );
        warnings
    }

    fn apply_file(&mut self, fc: UiFileConfig) {
        if let Some(v) = fc.vim {
            self.vim_mode = v;
        }
        if let Some(v) = fc.theme {
            self.theme = Some(v);
        }
        if let Some(v) = fc.follow_model_theme {
            self.follow_model_theme = v;
        }
        if let Some(v) = fc.model_themes {
            self.model_themes = v;
        }
        if let Some(v) = fc.icons {
            self.icons = Some(v);
        }
        if let Some(v) = fc.glyph_mode {
            self.glyph_mode = Some(v);
        }
        if let Some(v) = fc.color {
            self.color = Some(v);
        }
        if let Some(v) = fc.statusbar {
            self.statusbar = Some(v);
        }
        if let Some(v) = fc.statusbar_renderer {
            self.statusbar_renderer = Some(v);
        }
        if let Some(v) = fc.hudr {
            self.hudr = Some(v);
        }
        if let Some(v) = fc.statusline_command {
            self.set_statusline_command(v);
        }
        if let Some(v) = fc.statusline_interval_secs {
            self.statusline_interval_secs = v;
        }
        if let Some(v) = fc.statusline_padded {
            self.statusline_padded = v;
        }
        if let Some(v) = fc.layout {
            self.layout = Some(v);
        }
        if let Some(v) = fc.bell {
            self.bell = v;
        }
        if let Some(v) = fc.thinking {
            self.thinking = v;
        }
        if let Some(v) = fc.auto_resume {
            self.auto_resume = v;
        }
        if let Some(v) = fc.todo_ttl {
            self.todo_ttl = v;
        }
        if let Some(v) = fc.todo_panel_max_items {
            self.set_todo_panel_max_items(v);
        }
        if let Some(v) = fc.scrollback {
            self.scrollback = v;
        }
    }

    fn apply_env(&mut self) {
        for (name, set) in UI_ENV_SETTERS {
            if let Ok(v) = std::env::var(name) {
                set(self, v);
            }
        }
    }
}

/// Env var → setter table for [`UiConfig::apply_env`]; one row per knob, same
/// var names as before the AgentConfig split.
type UiEnvSetter = fn(&mut UiConfig, String);
const UI_ENV_SETTERS: &[(&str, UiEnvSetter)] = &[
    ("HRDR_THEME", |c, v| c.theme = Some(v)),
    ("HRDR_FOLLOW_MODEL_THEME", |c, v| {
        if let Some(b) = parse_env_bool(&v) {
            c.follow_model_theme = b;
        }
    }),
    ("HRDR_ICONS", |c, v| c.icons = Some(v)),
    ("HRDR_GLYPH_MODE", |c, v| c.glyph_mode = Some(v)),
    ("HRDR_COLOR", |c, v| c.color = Some(v)),
    ("HRDR_STATUSBAR", |c, v| c.statusbar = Some(v)),
    ("HRDR_STATUSBAR_RENDERER", |c, v| {
        c.statusbar_renderer = Some(v)
    }),
    ("HRDR_STATUSLINE_COMMAND", |c, v| {
        c.set_statusline_command(v)
    }),
    ("HRDR_STATUSLINE_INTERVAL_SECS", |c, v| {
        if let Ok(n) = v.parse() {
            c.statusline_interval_secs = n;
        }
    }),
    ("HRDR_STATUSLINE_PADDED", |c, v| {
        if let Some(b) = parse_env_bool(&v) {
            c.statusline_padded = b;
        }
    }),
    ("HRDR_LAYOUT", |c, v| c.layout = Some(v)),
    ("HRDR_BELL", |c, v| {
        if let Some(b) = parse_env_bool(&v) {
            c.bell = b;
        }
    }),
    ("HRDR_THINKING", |c, v| {
        if let Some(b) = parse_env_bool(&v) {
            c.thinking = b;
        }
    }),
    ("HRDR_AUTO_RESUME", |c, v| {
        if let Some(b) = parse_env_bool(&v) {
            c.auto_resume = b;
        }
    }),
    ("HRDR_TODO_TTL", |c, v| {
        if let Ok(n) = v.parse() {
            c.todo_ttl = n;
        }
    }),
    ("HRDR_TODO_PANEL_MAX_ITEMS", |c, v| {
        if let Ok(n) = v.parse() {
            c.set_todo_panel_max_items(n);
        }
    }),
    ("HRDR_SCROLLBACK", |c, v| {
        if let Ok(n) = v.parse() {
            c.scrollback = n;
        }
    }),
];

/// How the status bar behaves when it doesn't fit the terminal width.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StatusBarMode {
    /// Hidden entirely.
    None,
    /// Drop the least-important sections until it fits one row.
    Truncate,
    /// Wrap onto multiple rows so everything is shown.
    Wrap,
}

impl StatusBarMode {
    /// Resolve from a config string; anything unrecognized (incl. `None`) is
    /// `Truncate` — the default.
    pub fn from_config(s: Option<&str>) -> Self {
        match s.map(|x| x.trim().to_ascii_lowercase()).as_deref() {
            Some("none" | "off" | "hidden") => Self::None,
            Some("wrap") => Self::Wrap,
            _ => Self::Truncate,
        }
    }

    /// Canonical config string, for persistence (round-trips `from_config`).
    pub fn as_config_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Truncate => "truncate",
            Self::Wrap => "wrap",
        }
    }
}

/// How much vertical space a transcript block takes: the layout style the TUI
/// draws the transcript in.
///
/// `Comfy` is the default look: every block wears a blank pad row above and
/// below its body (two untinted blocks share one gap row, and two tinted blocks
/// get a separator row between them — see `BlockRole` in
/// `crates/hrdr-tui/src/ui/block.rs`). `Compact` drops every blank pad row
/// between blocks and the separator between two tinted ones, so more text fits
/// on screen at once; the horizontal padding, the wrap width, the tints and the
/// left bars are unchanged.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum LayoutStyle {
    /// The default style: a blank pad row above and below every block.
    #[default]
    Comfy,
    /// No blank vertical pad rows at all.
    Compact,
}

impl LayoutStyle {
    /// Resolve from a config string; anything unrecognized (incl. `None`) is
    /// `Comfy` — the default.
    pub fn from_config(s: Option<&str>) -> Self {
        s.and_then(Self::parse_config).unwrap_or_default()
    }

    /// Parse one config spelling, `None` when it names no style. A flag uses it
    /// to refuse a typo rather than falling back to the default.
    pub fn parse_config(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "comfy" => Some(Self::Comfy),
            "compact" => Some(Self::Compact),
            _ => None,
        }
    }

    /// Canonical config string, for persistence (round-trips `from_config`).
    pub fn as_config_str(self) -> &'static str {
        match self {
            Self::Comfy => "comfy",
            Self::Compact => "compact",
        }
    }
}

/// Which renderer draws the status row when no `statusline_command` is set.
///
/// `statusline_command` outranks both: a custom line is painted whenever one
/// produces output, so the renderer only decides the built-in row. hrdr ships
/// `Hudr` — the embedded hudr renderer, in hudr's own layout and theme — and
/// keeps the section layout as `Native`, the opt-out.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum StatusBarRenderer {
    /// hudr's embedded renderer (`hudr::render`), the default.
    #[default]
    Hudr,
    /// hrdr's built-in section layout.
    Native,
}

impl StatusBarRenderer {
    /// Resolve from a config string; anything unrecognized (incl. `None`) is
    /// `Hudr` — the default.
    pub fn from_config(s: Option<&str>) -> Self {
        match s.map(|x| x.trim().to_ascii_lowercase()).as_deref() {
            Some("native") => Self::Native,
            _ => Self::Hudr,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_file_config_applies_over_defaults() {
        let fc: UiFileConfig = toml::from_str(
            r#"
            vim = true
            theme = "dark"
            icons = "ascii"
            glyph_mode = "ascii"
            color = "256"
            statusbar = "wrap"
            bell = false
            thinking = true
            auto_resume = false
            todo_ttl = 10
            todo_panel_max_items = 8
            statusline_command = "hudr --bar"
            statusline_interval_secs = 0
            layout = "compact"
            # agent-side keys are ignored, not an error:
            model = "qwen3"
            temperature = 0.5
            "#,
        )
        .unwrap();
        let mut cfg = UiConfig::default();
        cfg.apply_file(fc);
        assert!(cfg.vim_mode);
        assert_eq!(cfg.theme.as_deref(), Some("dark"));
        assert_eq!(cfg.icons.as_deref(), Some("ascii"));
        assert_eq!(cfg.glyph_mode.as_deref(), Some("ascii"));
        assert_eq!(cfg.color.as_deref(), Some("256"));
        assert_eq!(cfg.statusbar.as_deref(), Some("wrap"));
        assert_eq!(cfg.statusline_command.as_deref(), Some("hudr --bar"));
        assert_eq!(cfg.statusline_interval_secs, 0);
        assert_eq!(cfg.layout.as_deref(), Some("compact"));
        assert_eq!(
            LayoutStyle::from_config(cfg.layout.as_deref()),
            LayoutStyle::Compact
        );
        assert!(!cfg.bell);
        assert!(cfg.thinking);
        assert!(!cfg.auto_resume);
        assert_eq!(cfg.todo_ttl, 10);
        assert_eq!(cfg.todo_panel_max_items, 8);
        // Empty file keeps defaults.
        let mut d = UiConfig::default();
        d.apply_file(UiFileConfig::default());
        assert!(!d.vim_mode);
        assert!(!d.follow_model_theme, "model theme following is opt-in");
        assert!(d.model_themes.is_empty(), "no rules by default");
        assert!(d.bell && d.auto_resume);
        assert!(!d.thinking);
        assert_eq!(d.glyph_mode, None);
        assert_eq!(d.color, None);
        assert_eq!(d.todo_ttl, DEFAULT_TODO_TTL_TURNS);
        assert_eq!(d.todo_panel_max_items, DEFAULT_TODO_PANEL_MAX_ITEMS);
        assert_eq!(d.statusline_command, None);
        assert_eq!(d.statusline_interval_secs, 1);
        assert!(
            !d.statusline_padded,
            "the status line is snug unless asked otherwise"
        );
        assert_eq!(d.layout, None, "the comfy layout style is the default");
        assert_eq!(
            LayoutStyle::from_config(d.layout.as_deref()),
            LayoutStyle::Comfy
        );
    }

    /// `color = 16` unquoted is an integer in TOML, and a plain `Option<String>`
    /// rejects it — which `read_config_file` swallows as "no file at all", so
    /// one unquoted digit would silently drop *every* UI key, not just this one.
    /// Both spellings mean the same `"16"`, the neighbouring keys survive, and
    /// `ColorMode` parsing is unchanged (the value still has to be a string by
    /// the time it gets there).
    #[test]
    fn color_accepts_a_quoted_or_unquoted_16() {
        for text in [
            "glyph_mode = \"ascii\"\ncolor = 16\nstatusbar = \"wrap\"\n",
            "glyph_mode = \"ascii\"\ncolor = \"16\"\nstatusbar = \"wrap\"\n",
        ] {
            let fc: UiFileConfig = toml::from_str(text).unwrap_or_else(|e| panic!("{text}: {e}"));
            let mut cfg = UiConfig::default();
            cfg.apply_file(fc);
            assert_eq!(cfg.glyph_mode.as_deref(), Some("ascii"), "{text}");
            assert_eq!(cfg.color.as_deref(), Some("16"), "{text}");
            assert_eq!(cfg.statusbar.as_deref(), Some("wrap"), "{text}");
            assert_eq!(
                parse_color_mode(cfg.color.as_deref()),
                ColorMode::Ansi16,
                "{text}"
            );
            assert!(cfg.validate().is_empty(), "{text}: {:?}", cfg.validate());
        }

        // Every integer spelling the mode knows, and the other string values.
        let fc: UiFileConfig = toml::from_str("color = 256").unwrap();
        let mut cfg = UiConfig::default();
        cfg.apply_file(fc);
        assert_eq!(parse_color_mode(cfg.color.as_deref()), ColorMode::Ansi256);
        let fc: UiFileConfig = toml::from_str("color = \"always\"").unwrap();
        let mut cfg = UiConfig::default();
        cfg.apply_file(fc);
        assert_eq!(parse_color_mode(cfg.color.as_deref()), ColorMode::Always);

        // A file without `color` still loads: the field stays optional.
        let fc: UiFileConfig = toml::from_str("glyph_mode = \"ascii\"").unwrap();
        let mut cfg = UiConfig::default();
        cfg.apply_file(fc);
        assert_eq!(cfg.color, None);
        assert_eq!(parse_color_mode(None), ColorMode::Auto);

        // The agent reads the same bytes and must keep accepting them: one
        // config.toml, two readers.
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "glyph_mode = \"ascii\"\ncolor = 16\n").expect("written");
        let errors = hrdr_agent::config_file_errors(&path);
        assert!(errors.is_empty(), "the agent refused the file: {errors:?}");
    }

    /// Serializes every test in this module that touches the environment:
    /// `set_var` is process-global, and `unsafe` because a concurrent reader is
    /// undefined behaviour — the rule `hrdr-agent`'s env tests follow.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Restores an environment variable, including when an assertion panics.
    struct RestoreEnv {
        name: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            // SAFETY: the test that owns this guard holds ENV_LOCK for its whole
            // body.
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var(self.name, value),
                    None => std::env::remove_var(self.name),
                }
            }
        }
    }

    /// The TODO panel's cap is a real config item: the file and the env var both
    /// set it, and a configured 0 clamps up to one page rather than hiding every
    /// task behind the `more` row.
    #[test]
    fn todo_panel_max_items_comes_from_file_and_env_and_never_pages_zero() {
        const VAR: &str = "HRDR_TODO_PANEL_MAX_ITEMS";
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _restore = RestoreEnv {
            name: VAR,
            previous: std::env::var_os(VAR),
        };

        let fc: UiFileConfig = toml::from_str("todo_panel_max_items = 2").unwrap();
        let mut cfg = UiConfig::default();
        cfg.apply_file(fc);
        assert_eq!(cfg.todo_panel_max_items, 2);

        // SAFETY: this test holds ENV_LOCK, and `_restore` puts the
        // variable back even if an assertion below panics.
        unsafe { std::env::set_var(VAR, "3") };
        let mut cfg = UiConfig::default();
        cfg.apply_env();
        assert_eq!(cfg.todo_panel_max_items, 3);

        // A configured 0 resolves to one page, through the real load path.
        // SAFETY: as above.
        unsafe { std::env::set_var(VAR, "0") };
        let (cfg, _) = UiConfig::load_diagnosed();
        assert_eq!(cfg.todo_panel_max_items, 1, "a zero page is clamped to one");
    }

    /// The status-line command and its interval are real config items: the env
    /// vars set both, and a blank command resolves to `None` (no command) rather
    /// than a command that prints nothing and fails on every refresh.
    #[test]
    fn statusline_command_and_interval_come_from_env() {
        const COMMAND: &str = "HRDR_STATUSLINE_COMMAND";
        const INTERVAL: &str = "HRDR_STATUSLINE_INTERVAL_SECS";
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _restore_command = RestoreEnv {
            name: COMMAND,
            previous: std::env::var_os(COMMAND),
        };
        let _restore_interval = RestoreEnv {
            name: INTERVAL,
            previous: std::env::var_os(INTERVAL),
        };

        // SAFETY: this test holds ENV_LOCK, and the guards above put both
        // variables back even if an assertion below panics.
        unsafe {
            std::env::set_var(COMMAND, "hudr --bar");
            std::env::set_var(INTERVAL, "5");
        }
        let (cfg, _) = UiConfig::load_diagnosed();
        assert_eq!(cfg.statusline_command.as_deref(), Some("hudr --bar"));
        assert_eq!(cfg.statusline_interval_secs, 5);

        // 0 is meaningful — events only — and must survive.
        // SAFETY: as above.
        unsafe { std::env::set_var(INTERVAL, "0") };
        let (cfg, _) = UiConfig::load_diagnosed();
        assert_eq!(cfg.statusline_interval_secs, 0);

        // A blank command means "back to the built-in bar".
        // SAFETY: as above.
        unsafe { std::env::set_var(COMMAND, "   ") };
        let (cfg, _) = UiConfig::load_diagnosed();
        assert_eq!(cfg.statusline_command, None);

        // A non-numeric interval is ignored, keeping the default.
        // SAFETY: as above.
        unsafe {
            std::env::set_var(INTERVAL, "often");
            std::env::remove_var(COMMAND);
        }
        let (cfg, _) = UiConfig::load_diagnosed();
        assert_eq!(cfg.statusline_interval_secs, 1);
        assert_eq!(cfg.statusline_command, None);
    }

    /// `layout` is a real config item: the file and the env var both set it,
    /// the env outranks the file, an absent key keeps the default (`comfy`),
    /// and an unknown spelling warns naming both styles instead of refusing to
    /// start (the policy every enum-like display setting follows).
    #[test]
    fn layout_comes_from_file_and_env_with_env_outranking_the_file() {
        const VAR: &str = "HRDR_LAYOUT";
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _restore = RestoreEnv {
            name: VAR,
            previous: std::env::var_os(VAR),
        };

        // SAFETY: this test holds ENV_LOCK, and `_restore` puts the variable
        // back even if an assertion below panics.
        unsafe { std::env::remove_var(VAR) };
        let mut cfg = UiConfig::default();
        cfg.apply_env();
        assert_eq!(cfg.layout, None, "an unset variable leaves it unset");
        assert_eq!(
            LayoutStyle::from_config(cfg.layout.as_deref()),
            LayoutStyle::Comfy,
            "the comfy style is the default"
        );

        // The file sets it.
        let fc: UiFileConfig = toml::from_str("layout = \"compact\"").unwrap();
        let mut cfg = UiConfig::default();
        cfg.apply_file(fc);
        assert_eq!(cfg.layout.as_deref(), Some("compact"));
        assert_eq!(
            LayoutStyle::from_config(cfg.layout.as_deref()),
            LayoutStyle::Compact
        );
        assert!(cfg.validate().is_empty(), "{:?}", cfg.validate());

        // The env outranks the file: `apply_env` runs after `apply_file`, onto
        // the same config.
        // SAFETY: as above.
        unsafe { std::env::set_var(VAR, "comfy") };
        cfg.apply_env();
        assert_eq!(
            LayoutStyle::from_config(cfg.layout.as_deref()),
            LayoutStyle::Comfy,
            "the env outranks the file"
        );

        // …and the variable sets the style on its own.
        // SAFETY: as above.
        unsafe { std::env::set_var(VAR, " COMPACT ") };
        let mut cfg = UiConfig::default();
        cfg.apply_env();
        assert_eq!(
            LayoutStyle::from_config(cfg.layout.as_deref()),
            LayoutStyle::Compact
        );
        assert!(cfg.validate().is_empty(), "{:?}", cfg.validate());

        // An unknown spelling resolves to comfy and is warned about, naming the
        // valid styles.
        // SAFETY: as above.
        unsafe { std::env::set_var(VAR, "tight") };
        let mut cfg = UiConfig::default();
        cfg.apply_env();
        assert_eq!(
            LayoutStyle::from_config(cfg.layout.as_deref()),
            LayoutStyle::Comfy
        );
        let warnings = cfg.validate();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("layout") && warnings[0].contains("comfy, compact"),
            "{warnings:?}"
        );
    }

    /// The two style names round-trip, the default is `comfy`, and only those
    /// two spellings parse.
    #[test]
    fn layout_config_strings_round_trip_and_the_default_is_comfy() {
        assert_eq!(LayoutStyle::default(), LayoutStyle::Comfy);
        for style in [LayoutStyle::Comfy, LayoutStyle::Compact] {
            assert_eq!(
                LayoutStyle::from_config(Some(style.as_config_str())),
                style,
                "{style:?}"
            );
        }
        assert_eq!(LayoutStyle::from_config(None), LayoutStyle::Comfy);
        assert_eq!(
            LayoutStyle::from_config(Some(" COMFY ")),
            LayoutStyle::Comfy
        );
        assert_eq!(LayoutStyle::parse_config("tight"), None);
        assert_eq!(LayoutStyle::from_config(Some("tight")), LayoutStyle::Comfy);
    }

    /// `statusline_padded` is a real config item: the file and the env var both
    /// set it, and the row stays snug (`false`) unless one of them asks for the
    /// padded style.
    #[test]
    fn statusline_padded_comes_from_file_and_env() {
        const VAR: &str = "HRDR_STATUSLINE_PADDED";
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _restore = RestoreEnv {
            name: VAR,
            previous: std::env::var_os(VAR),
        };

        // The file: `true` pads the row, an absent key leaves it snug.
        let fc: UiFileConfig = toml::from_str("statusline_padded = true").unwrap();
        let mut cfg = UiConfig::default();
        cfg.apply_file(fc);
        assert!(cfg.statusline_padded);
        let mut cfg = UiConfig::default();
        cfg.apply_file(UiFileConfig::default());
        assert!(!cfg.statusline_padded, "an absent key stays snug");

        // SAFETY: this test holds ENV_LOCK, and `_restore` puts the variable
        // back even if an assertion below panics.
        unsafe { std::env::remove_var(VAR) };
        let (cfg, _) = UiConfig::load_diagnosed();
        assert!(
            !cfg.statusline_padded,
            "an unset variable keeps the default"
        );

        // SAFETY: as above.
        unsafe { std::env::set_var(VAR, "true") };
        let (cfg, _) = UiConfig::load_diagnosed();
        assert!(cfg.statusline_padded);

        // SAFETY: as above.
        unsafe { std::env::set_var(VAR, "false") };
        let (cfg, _) = UiConfig::load_diagnosed();
        assert!(!cfg.statusline_padded, "an explicit false is snug again");
    }

    /// `HRDR_GLYPH_MODE` / `HRDR_COLOR` set the two knobs, and unset stays
    /// unset (`None`), so detection runs instead of being pinned by the loader.
    /// The config-file half of the keys is `ui_file_config_applies_over_defaults`.
    #[test]
    fn glyph_mode_and_color_come_from_env() {
        const GLYPHS: &str = "HRDR_GLYPH_MODE";
        const COLOR: &str = "HRDR_COLOR";
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _restore_glyphs = RestoreEnv {
            name: GLYPHS,
            previous: std::env::var_os(GLYPHS),
        };
        let _restore_color = RestoreEnv {
            name: COLOR,
            previous: std::env::var_os(COLOR),
        };

        // SAFETY: this test holds ENV_LOCK, and the guards above put both
        // variables back even if an assertion below panics.
        unsafe {
            std::env::remove_var(GLYPHS);
            std::env::remove_var(COLOR);
        }
        let (cfg, warnings) = UiConfig::load_diagnosed();
        assert_eq!(cfg.glyph_mode, None);
        assert_eq!(cfg.color, None);
        assert!(warnings.is_empty(), "{warnings:?}");

        // SAFETY: as above.
        unsafe {
            std::env::set_var(GLYPHS, "ascii");
            std::env::set_var(COLOR, "16");
        }
        let (cfg, warnings) = UiConfig::load_diagnosed();
        assert_eq!(cfg.glyph_mode.as_deref(), Some("ascii"));
        assert_eq!(cfg.color.as_deref(), Some("16"));
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn hrdr_thinking_env_var_sets_thinking_flag() {
        const THINKING: &str = "HRDR_THINKING";
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _restore = RestoreEnv {
            name: THINKING,
            previous: std::env::var_os(THINKING),
        };

        // SAFETY: this test holds ENV_LOCK, and `_restore` puts the variable
        // back even if an assertion below panics.
        unsafe { std::env::remove_var(THINKING) };
        assert!(!UiConfig::load().thinking, "thinking defaults to false");

        // SAFETY: as above.
        unsafe { std::env::set_var(THINKING, "1") };
        assert!(
            UiConfig::load().thinking,
            "HRDR_THINKING=1 enables thinking"
        );

        // SAFETY: as above.
        unsafe { std::env::set_var(THINKING, "false") };
        assert!(
            !UiConfig::load().thinking,
            "HRDR_THINKING=false disables thinking"
        );
    }

    /// `follow_model_theme` and `[model_themes]` are real config items: off and
    /// empty by default, set by the file and `HRDR_FOLLOW_MODEL_THEME` (env
    /// outranks the file), and the boolean round-trips through `persist_setting`
    /// without disturbing the table beside it.
    #[test]
    fn follow_model_theme_and_model_themes_parse_persist_and_round_trip() {
        const VAR: &str = "HRDR_FOLLOW_MODEL_THEME";
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _restore = RestoreEnv {
            name: VAR,
            previous: std::env::var_os(VAR),
        };

        // Off by default, with no rules.
        let d = UiConfig::default();
        assert!(!d.follow_model_theme, "following is opt-in");
        assert!(d.model_themes.is_empty());

        hrdr_test_support::with_test_env(|_| {
            // SAFETY: this test holds ENV_LOCK for its whole body, and `_restore`
            // puts the variable back even if an assertion below panics.
            unsafe { std::env::remove_var(VAR) };
            let path = hrdr_agent::config_file_path().expect("a private config path");
            std::fs::create_dir_all(path.parent().expect("the config has a directory"))
                .expect("the config directory is creatable");
            std::fs::write(
                &path,
                "follow_model_theme = true\n\
                 [model_themes]\n\
                 claude = \"nord\"\n\
                 \"claude://claude-opus-4\" = \"dracula\"\n",
            )
            .expect("the config is written");

            let (cfg, warnings) = UiConfig::load_diagnosed();
            assert!(warnings.is_empty(), "{warnings:?}");
            assert!(cfg.follow_model_theme, "the file turns following on");
            assert_eq!(
                cfg.model_themes.get("claude").map(String::as_str),
                Some("nord")
            );
            assert_eq!(
                cfg.model_themes
                    .get("claude://claude-opus-4")
                    .map(String::as_str),
                Some("dracula")
            );

            // The env var outranks the file, both ways round.
            // SAFETY: as above.
            unsafe { std::env::set_var(VAR, "false") };
            let (cfg, _) = UiConfig::load_diagnosed();
            assert!(!cfg.follow_model_theme, "an explicit false wins");
            // SAFETY: as above.
            unsafe { std::env::set_var(VAR, "1") };
            let (cfg, _) = UiConfig::load_diagnosed();
            assert!(cfg.follow_model_theme);
            // SAFETY: as above.
            unsafe { std::env::remove_var(VAR) };

            // Persisting the key round-trips and leaves the table in place.
            hrdr_agent::persist_setting(
                "follow_model_theme",
                hrdr_agent::ConfigValue::Bool(false),
                true,
            )
            .expect("persisted");
            let (cfg, _) = UiConfig::load_diagnosed();
            assert!(!cfg.follow_model_theme, "the persisted false reads back");
            assert_eq!(
                cfg.model_themes.get("claude").map(String::as_str),
                Some("nord"),
                "the [model_themes] table survives the write"
            );
        });
    }

    /// An explicit mode is a decision for this run: it ignores the environment
    /// (including `NO_COLOR` and `TERM=dumb`), while `auto` obeys it.
    #[test]
    fn explicit_glyph_and_colour_modes_ignore_the_environment() {
        const GLYPHS: &str = "HRDR_GLYPH_MODE";
        const COLOR: &str = "HRDR_COLOR";
        const TERM: &str = "TERM";
        const NO_COLOR: &str = "NO_COLOR";
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _restore_glyphs = RestoreEnv {
            name: GLYPHS,
            previous: std::env::var_os(GLYPHS),
        };
        let _restore_color = RestoreEnv {
            name: COLOR,
            previous: std::env::var_os(COLOR),
        };
        let _restore_term = RestoreEnv {
            name: TERM,
            previous: std::env::var_os(TERM),
        };
        let _restore_no_color = RestoreEnv {
            name: NO_COLOR,
            previous: std::env::var_os(NO_COLOR),
        };

        // SAFETY: this test holds ENV_LOCK, and the guards above put every
        // variable back even if an assertion below panics.
        unsafe {
            std::env::set_var(GLYPHS, "unicode");
            std::env::set_var(COLOR, "always");
            std::env::set_var(TERM, "dumb");
            std::env::set_var(NO_COLOR, "1");
        }
        let (cfg, _) = UiConfig::load_diagnosed();
        assert_eq!(cfg.glyphs(), Glyphs::Unicode);
        assert_eq!(cfg.color_depth(), ColorDepth::TrueColor);

        // The same hostile environment under `auto` detection.
        // SAFETY: as above.
        unsafe {
            std::env::remove_var(GLYPHS);
            std::env::remove_var(COLOR);
        }
        let (cfg, _) = UiConfig::load_diagnosed();
        assert_eq!(cfg.glyphs(), Glyphs::Ascii);
        assert_eq!(cfg.color_depth(), ColorDepth::None);
    }

    /// ONE `config.toml`, TWO readers — and the agent's reader now refuses
    /// unknown keys, so it has to know the frontend's.
    ///
    /// The regression this exists for: `deny_unknown_fields` went onto the
    /// agent's `FileConfig` to make a typo fail loudly, and made every *display*
    /// setting fail loudly too. A config that had worked for months —
    /// `statusbar = "truncate"`, `theme = "tokyonight"` — refused to start, and
    /// the error helpfully listed the valid keys, none of which was the one the
    /// user had written. The two layers cannot see each other's structs (the
    /// dependency runs one way), so this walks every key the UI parses through
    /// the agent's loader and fails if any is rejected.
    #[test]
    fn the_agent_accepts_every_ui_key() {
        // Every field of `UiFileConfig`, with a value of the right shape. Adding a
        // UI key without declaring it on the agent's `FileConfig` fails here.
        const UI_KEYS: &str = r#"
            vim = true
            theme = "tokyonight"
            follow_model_theme = true
            model_themes = { "claude" = "claude", "claude://claude-opus-4" = "dracula", "gpt-5" = 5 }
            icons = "nerd"
            glyph_mode = "auto"
            color = "always"
            statusbar = "truncate"
            statusbar_renderer = "hudr"
            hudr = { color = "never" }
            statusline_command = "hudr"
            statusline_interval_secs = 2
            statusline_padded = true
            layout = "compact"
            bell = true
            thinking = true
            auto_resume = true
            todo_ttl = 10
            todo_panel_max_items = 8
            scrollback = 500
        "#;
        // The UI reads them all…
        let ui: UiFileConfig = toml::from_str(UI_KEYS).expect("the UI parses its own keys");
        let mut cfg = UiConfig::default();
        cfg.apply_file(ui);
        assert_eq!(cfg.statusbar.as_deref(), Some("truncate"));
        assert!(cfg.follow_model_theme);
        assert_eq!(
            cfg.model_themes.get("claude").map(String::as_str),
            Some("claude")
        );
        assert!(
            !cfg.model_themes.contains_key("gpt-5"),
            "a non-string rule is skipped, not fatal: {:?}",
            cfg.model_themes
        );
        assert_eq!(cfg.glyph_mode.as_deref(), Some("auto"));
        assert_eq!(cfg.color.as_deref(), Some("always"));
        assert_eq!(cfg.statusbar_renderer.as_deref(), Some("hudr"));
        assert!(
            cfg.hudr
                .as_ref()
                .and_then(|hudr| hudr.get("color"))
                .is_some(),
            "the [hudr] table is kept as raw TOML: {:?}",
            cfg.hudr
        );
        assert_eq!(cfg.statusline_command.as_deref(), Some("hudr"));
        assert_eq!(cfg.statusline_interval_secs, 2);
        assert!(cfg.statusline_padded);
        assert_eq!(cfg.layout.as_deref(), Some("compact"));
        assert_eq!(cfg.todo_panel_max_items, 8);
        assert!(cfg.thinking);

        // …and the AGENT accepts the same file rather than refusing to start.
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, format!("{UI_KEYS}\nmodel = \"zen://kimi-k2\"\n"))
            .expect("the config is written");
        let errors = hrdr_agent::config_file_errors(&path);
        assert!(
            errors.is_empty(),
            "the agent refused the frontend's own keys: {errors:?}"
        );

        // …while a key NEITHER layer knows is still refused — the whole point of
        // `deny_unknown_fields` survives.
        std::fs::write(&path, "tiemstamps = \"relative\"\n").expect("written");
        assert!(
            !hrdr_agent::config_file_errors(&path).is_empty(),
            "a typo must still fail loudly"
        );
    }

    /// A `[model_themes]` rule whose value is not a string is skipped rather
    /// than failing the document: `read_config_file` reads a failed parse as
    /// "no file at all", so one bad rule would take every other UI key with it.
    #[test]
    fn a_non_string_model_themes_value_does_not_drop_the_rest_of_the_ui_config() {
        let fc: UiFileConfig = toml::from_str(
            "theme = \"claude\"\nfollow_model_theme = true\n\
             [model_themes]\nclaude = \"nord\"\ngpt-5 = 5\n",
        )
        .expect("a non-string rule is skipped, not fatal");
        let mut cfg = UiConfig::default();
        cfg.apply_file(fc);
        assert_eq!(
            cfg.theme.as_deref(),
            Some("claude"),
            "the neighbouring keys survive"
        );
        assert!(cfg.follow_model_theme);
        assert_eq!(
            cfg.model_themes.get("claude").map(String::as_str),
            Some("nord")
        );
        assert!(
            !cfg.model_themes.contains_key("gpt-5"),
            "the non-string rule is skipped: {:?}",
            cfg.model_themes
        );

        // A `model_themes` that is not a table at all reads as no rules.
        let fc: UiFileConfig =
            toml::from_str("theme = \"claude\"\nmodel_themes = 5\n").expect("still parses");
        let mut cfg = UiConfig::default();
        cfg.apply_file(fc);
        assert_eq!(cfg.theme.as_deref(), Some("claude"));
        assert!(cfg.model_themes.is_empty(), "{:?}", cfg.model_themes);
    }

    #[test]
    fn unknown_enum_values_warn_naming_valid_options() {
        let mut cfg = UiConfig {
            icons: Some("nerdfont".to_string()),
            statusbar: Some("compact".to_string()),
            ..Default::default()
        };
        let warnings = cfg.validate();
        // Every bad enum is reported together, each naming its valid options.
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("icons") && w.contains("nerd, unicode, ascii")),
            "{warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("statusbar") && w.contains("none, truncate, wrap")),
            "{warnings:?}"
        );

        // Recognized values (including aliases and case/whitespace) warn about
        // nothing; unset fields are silent.
        cfg.icons = Some("ASCII".to_string());
        cfg.statusbar = None;
        assert!(cfg.validate().is_empty(), "{:?}", cfg.validate());
    }

    /// The two new knobs are enum-like UI settings too: a misspelling warns
    /// naming the valid options instead of refusing to start, and the accepted
    /// spellings (case and padding included) are silent.
    #[test]
    fn unknown_glyph_and_colour_values_warn_naming_valid_options() {
        let cfg = UiConfig {
            glyph_mode: Some("ansii".to_string()),
            color: Some("truecolor".to_string()),
            ..Default::default()
        };
        let warnings = cfg.validate();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("glyph_mode") && w.contains("auto, unicode, ascii")),
            "{warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("color") && w.contains("auto, always, 256, 16, never")),
            "{warnings:?}"
        );

        let cfg = UiConfig {
            glyph_mode: Some(" ASCII ".to_string()),
            color: Some("256".to_string()),
            ..Default::default()
        };
        assert!(cfg.validate().is_empty(), "{:?}", cfg.validate());
    }

    /// The status-bar renderer is an enum-like UI setting: unset (or unreadable)
    /// resolves to hudr, the default; `native` is the opt-out and a misspelling
    /// warns naming both rather than refusing to start.
    #[test]
    fn status_bar_renderer_resolves_and_warns_on_a_typo() {
        assert_eq!(
            StatusBarRenderer::from_config(None),
            StatusBarRenderer::Hudr,
            "hudr is the default renderer"
        );
        assert_eq!(
            StatusBarRenderer::from_config(Some("hua")),
            StatusBarRenderer::Hudr,
            "an unrecognized value falls back to the default"
        );
        assert_eq!(
            StatusBarRenderer::from_config(Some(" native ")),
            StatusBarRenderer::Native,
            "case and padding do not matter"
        );

        let cfg = UiConfig {
            statusbar_renderer: Some("builtin".to_string()),
            ..Default::default()
        };
        let warnings = cfg.validate();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("statusbar_renderer") && warnings[0].contains("hudr, native"),
            "{warnings:?}"
        );

        let cfg = UiConfig {
            statusbar_renderer: Some("NATIVE".to_string()),
            ..Default::default()
        };
        assert!(cfg.validate().is_empty(), "{:?}", cfg.validate());
    }

    /// `HRDR_STATUSBAR_RENDERER` sets the renderer, and an unset one stays unset
    /// (resolving to hudr) rather than being pinned by the loader.
    #[test]
    fn statusbar_renderer_comes_from_env() {
        const VAR: &str = "HRDR_STATUSBAR_RENDERER";
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _restore = RestoreEnv {
            name: VAR,
            previous: std::env::var_os(VAR),
        };

        // SAFETY: this test holds ENV_LOCK, and `_restore` puts the variable
        // back even if an assertion below panics.
        unsafe { std::env::set_var(VAR, "native") };
        let mut cfg = UiConfig::default();
        cfg.apply_env();
        assert_eq!(cfg.statusbar_renderer.as_deref(), Some("native"));
        assert_eq!(
            StatusBarRenderer::from_config(cfg.statusbar_renderer.as_deref()),
            StatusBarRenderer::Native
        );

        // SAFETY: as above.
        unsafe { std::env::remove_var(VAR) };
        let mut cfg = UiConfig::default();
        cfg.apply_env();
        assert_eq!(cfg.statusbar_renderer, None);
        assert_eq!(
            StatusBarRenderer::from_config(cfg.statusbar_renderer.as_deref()),
            StatusBarRenderer::Hudr
        );
    }

    #[test]
    fn status_bar_mode_from_config() {
        assert_eq!(
            StatusBarMode::from_config(Some("hidden")),
            StatusBarMode::None
        );
        assert_eq!(
            StatusBarMode::from_config(Some("wrap")),
            StatusBarMode::Wrap
        );
        assert_eq!(StatusBarMode::from_config(None), StatusBarMode::Truncate);
    }

    #[test]
    fn config_strings_round_trip() {
        for m in [
            StatusBarMode::None,
            StatusBarMode::Truncate,
            StatusBarMode::Wrap,
        ] {
            assert_eq!(StatusBarMode::from_config(Some(m.as_config_str())), m);
        }
    }

    #[test]
    fn ui_launch_overrides_apply_only_set_fields_and_enforce_invariants() {
        let mut ui = UiConfig {
            vim_mode: false,
            theme: Some("file-theme".to_string()),
            icons: Some("nerd".to_string()),
            glyph_mode: Some("unicode".to_string()),
            color: Some("always".to_string()),
            statusbar: Some("wrap".to_string()),
            statusbar_renderer: Some("hudr".to_string()),
            statusline_command: Some("hudr".to_string()),
            statusline_interval_secs: 5,
            layout: Some("comfy".to_string()),
            bell: true,
            thinking: false,
            auto_resume: true,
            todo_ttl: 12,
            todo_panel_max_items: 9,
            ..Default::default()
        };

        // Empty overrides leave every field untouched.
        UiLaunchOverrides::default().apply(&mut ui);
        assert_eq!(ui.theme.as_deref(), Some("file-theme"));
        assert_eq!(ui.statusline_command.as_deref(), Some("hudr"));
        assert_eq!(ui.layout.as_deref(), Some("comfy"));
        assert_eq!(ui.todo_ttl, 12);
        assert_eq!(ui.todo_panel_max_items, 9);

        let overrides = UiLaunchOverrides {
            vim_mode: Some(true),
            theme: Some("cli-theme".to_string()),
            follow_model_theme: Some(true),
            auto_resume: Some(false),
            bell: Some(false),
            thinking: Some(true),
            icons: Some("ascii".to_string()),
            glyph_mode: Some("ascii".to_string()),
            color: Some("16".to_string()),
            statusbar: Some("none".to_string()),
            statusbar_renderer: Some("native".to_string()),
            statusline_command: Some("custom-bar".to_string()),
            statusline_interval_secs: Some(0),
            statusline_padded: Some(true),
            layout: Some("compact".to_string()),
            todo_ttl: Some(2),
            todo_panel_max_items: Some(0),
        };
        overrides.apply(&mut ui);

        assert!(ui.vim_mode);
        assert_eq!(ui.theme.as_deref(), Some("cli-theme"));
        assert!(
            ui.follow_model_theme,
            "--follow-model-theme outranks the file"
        );
        assert!(!ui.auto_resume);
        assert!(!ui.bell);
        assert!(ui.thinking);
        assert_eq!(ui.icons.as_deref(), Some("ascii"));
        assert_eq!(ui.glyph_mode.as_deref(), Some("ascii"));
        assert_eq!(ui.color.as_deref(), Some("16"));
        assert_eq!(ui.statusbar.as_deref(), Some("none"));
        assert_eq!(ui.statusbar_renderer.as_deref(), Some("native"));
        assert_eq!(ui.statusline_command.as_deref(), Some("custom-bar"));
        assert_eq!(ui.statusline_interval_secs, 0);
        assert!(ui.statusline_padded);
        assert_eq!(ui.layout.as_deref(), Some("compact"));
        assert_eq!(ui.todo_ttl, 2);
        assert_eq!(
            ui.todo_panel_max_items, 1,
            "zero panel cap clamps to the floor of 1"
        );

        // An empty `--statusline-command ''` clears a configured command.
        let clear = UiLaunchOverrides {
            statusline_command: Some("   ".to_string()),
            ..Default::default()
        };
        clear.apply(&mut ui);
        assert_eq!(ui.statusline_command, None);
    }
}
