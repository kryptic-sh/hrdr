//! Shared syntect code-block highlighting, used by every frontend: the TUI
//! paints the spans natively and the hub PWA gets the same ones as JSON through
//! `hrdr-transcript-wasm`. One syntax set and one theme set, loaded once here,
//! so the frontends cannot drift.
//!
//! A renderer asks for a fenced block's body as rows of coloured spans —
//! [`highlight_code`] — or keeps a [`HighlightCache`] across frames while a
//! block streams. Both take an info string (the language of the fence) and a
//! [`HighlightTheme`]; neither knows how the spans are painted, so no frontend
//! type is in the seam.

use std::sync::OnceLock;

use syntect::highlighting::{
    HighlightIterator,
    HighlightState,
    Highlighter,
    Style as SyntectStyle,
    Theme,
    ThemeSet,
};
use syntect::parsing::{
    ParseState,
    ScopeStack,
    SyntaxReference,
    SyntaxSet,
};
use syntect::util::LinesWithEndings;

/// The bundled syntax set, deserialized once.
pub fn syntax_set() -> &'static SyntaxSet {
    static SS: OnceLock<SyntaxSet> = OnceLock::new();
    SS.get_or_init(SyntaxSet::load_defaults_newlines)
}

/// Which bundled syntect theme a block is coloured with. A selector, so a
/// frontend names a mode rather than carrying a theme of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HighlightTheme {
    /// `base16-ocean.dark`, the dark palette (the TUI's, and the hub's today).
    #[default]
    Dark,
    /// `base16-ocean.light`, the light palette for a light-styled frontend.
    Light,
}

impl HighlightTheme {
    /// The name of the bundled syntect theme behind this selector.
    pub fn name(self) -> &'static str {
        match self {
            Self::Dark => "base16-ocean.dark",
            Self::Light => "base16-ocean.light",
        }
    }

    /// This selector's theme, deserialized once from the bundled theme set.
    pub fn theme(self) -> &'static Theme {
        static TS: OnceLock<ThemeSet> = OnceLock::new();
        TS.get_or_init(ThemeSet::load_defaults)
            .themes
            .get(self.name())
            .expect("syntect ships both base16-ocean themes")
    }
}

/// Panel background RGB for code blocks and tool output: the theme's
/// background with a dark fallback. Frontends convert to their color type.
pub fn panel_bg_rgb(theme: HighlightTheme) -> (u8, u8, u8) {
    theme
        .theme()
        .settings
        .background
        .map(|c| (c.r, c.g, c.b))
        .unwrap_or((30, 32, 40))
}

/// A 24-bit colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HighlightColor {
    /// Red channel, `0..=255`.
    pub r: u8,
    /// Green channel, `0..=255`.
    pub g: u8,
    /// Blue channel, `0..=255`.
    pub b: u8,
}

impl HighlightColor {
    fn of(style: SyntectStyle) -> Self {
        Self {
            r: style.foreground.r,
            g: style.foreground.g,
            b: style.foreground.b,
        }
    }
}

/// One styled span of a highlighted line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightSpan {
    /// The span's foreground colour.
    pub fg: HighlightColor,
    /// The span's text, exactly as syntect split it (keeps the trailing
    /// newline; frontends trim it as their renderer needs).
    pub text: String,
}

/// One highlighted line: its styled spans, in order.
pub type HlLine = Vec<HighlightSpan>;

/// Highlight a whole code block in one shot: `lang` is the fence's info string
/// and each row of spans belongs to one line of `content`, including an
/// unterminated last line. The grammar comes from `lang`, else from the
/// block's first line, else plain text (see [`has_grammar`]). Callers that
/// highlight the same growing block on every frame want a [`HighlightCache`]
/// instead.
pub fn highlight_code(lang: &str, content: &str, theme: HighlightTheme) -> Vec<HlLine> {
    HighlightCache::new(theme).highlight(lang, content)
}

/// Whether a grammar claims this block: the info string, else the first line,
/// else nothing. A renderer can leave a block no grammar claims as plain text
/// instead of colouring it in the theme's foreground.
pub fn has_grammar(lang: &str, content: &str) -> bool {
    let ss = syntax_set();
    let plain = ss.find_syntax_plain_text();
    resolve_syntax(ss, lang, content).name != plain.name
}

/// The syntax for a block: its info string, else its first line, else plain
/// text.
fn resolve_syntax<'a>(ss: &'a SyntaxSet, lang: &str, content: &str) -> &'a SyntaxReference {
    ss.find_syntax_by_token(lang)
        .or_else(|| ss.find_syntax_by_first_line(content))
        .unwrap_or_else(|| ss.find_syntax_plain_text())
}

/// One highlight-runner item as a [`HighlightSpan`].
fn span((style, text): (SyntectStyle, &str)) -> HighlightSpan {
    HighlightSpan {
        fg: HighlightColor::of(style),
        text: text.to_string(),
    }
}

/// Highlighter state for one code block: everything needed to resume
/// highlighting where the last call left off.
struct BlockState {
    lang: String,
    /// The complete-line prefix already highlighted (ends with `\n` or empty).
    consumed: String,
    parse: ParseState,
    hstate: HighlightState,
    /// Highlighted spans, one entry per consumed line.
    lines: Vec<HlLine>,
    /// LRU stamp.
    tick: u64,
}

/// Incremental code-block highlighter with a small LRU of in-progress blocks.
///
/// [`highlight`](Self::highlight) matches the request against a cached block
/// whose already-highlighted content is a *prefix* of the new content (the
/// shape of a streaming block: it only grows), highlights just the new
/// complete lines (committing parser state), and highlights the partial tail
/// line on cloned state so the next append can redo it. A finished block hits
/// the prefix-equality fast path on subsequent calls and does no syntect work.
pub struct HighlightCache {
    highlighter: Highlighter<'static>,
    blocks: Vec<BlockState>,
    tick: u64,
}

/// In-progress + recently finished blocks kept per cache (per UI thread).
const HL_CACHE_BLOCKS: usize = 64;

impl HighlightCache {
    /// A cache that colours blocks with `theme`.
    pub fn new(theme: HighlightTheme) -> Self {
        Self {
            highlighter: Highlighter::new(theme.theme()),
            blocks: Vec::new(),
            tick: 0,
        }
    }

    /// [`Self::highlight_each`], collected: an owned copy of every line.
    pub fn highlight(&mut self, lang: &str, content: &str) -> Vec<HlLine> {
        let mut out = Vec::new();
        self.highlight_each(lang, content, |line| out.push(line.clone()));
        out
    }

    /// Highlight a fenced block's body, reusing all work from a previous call
    /// whose content is a prefix of `content`, and hand `each` the spans of
    /// every line in order — including the partial (unterminated) tail line.
    ///
    /// Lines are lent, not returned: a streaming block is highlighted again on
    /// every frame, and its committed lines are already cached here, so copying
    /// them out would double the work of a caller that builds its own rows.
    pub fn highlight_each(&mut self, lang: &str, content: &str, mut each: impl FnMut(&HlLine)) {
        self.tick += 1;
        let ss = syntax_set();
        let mut block = match self
            .blocks
            .iter()
            .position(|b| b.lang == lang && content.starts_with(&b.consumed))
        {
            Some(i) => self.blocks.swap_remove(i),
            None => {
                let syntax = resolve_syntax(ss, lang, content);
                BlockState {
                    lang: lang.to_string(),
                    consumed: String::new(),
                    parse: ParseState::new(syntax),
                    hstate: HighlightState::new(&self.highlighter, ScopeStack::new()),
                    lines: Vec::new(),
                    tick: 0,
                }
            }
        };

        // Split what's new into complete lines (committed) + a partial tail.
        let rest = &content[block.consumed.len()..];
        let complete_end = rest.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let (complete, partial) = rest.split_at(complete_end);
        for line in LinesWithEndings::from(complete) {
            let ops = block.parse.parse_line(line, ss).unwrap_or_default();
            let spans: HlLine =
                HighlightIterator::new(&mut block.hstate, &ops, line, &self.highlighter)
                    .map(span)
                    .collect();
            block.lines.push(spans);
        }
        block.consumed.push_str(complete);

        block.lines.iter().for_each(&mut each);
        if !partial.is_empty() {
            // Highlight the tail on cloned state — the next append re-does it.
            let mut parse = block.parse.clone();
            let mut hstate = block.hstate.clone();
            let ops = parse.parse_line(partial, ss).unwrap_or_default();
            let spans: HlLine =
                HighlightIterator::new(&mut hstate, &ops, partial, &self.highlighter)
                    .map(span)
                    .collect();
            each(&spans);
        }

        block.tick = self.tick;
        self.blocks.push(block);
        if self.blocks.len() > HL_CACHE_BLOCKS {
            // Drop the least-recently-used block.
            if let Some(i) = self
                .blocks
                .iter()
                .enumerate()
                .min_by_key(|(_, b)| b.tick)
                .map(|(i, _)| i)
            {
                self.blocks.swap_remove(i);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rust source that no grammar's first-line match claims, so an absent or
    /// unknown info string really does render plain.
    const RUST: &str = "fn main() {\n    let x = 1;\n    println!(\"{x}\");\n";

    fn text(lines: &[HlLine]) -> String {
        lines
            .iter()
            .flat_map(|l| l.iter().map(|s| s.text.as_str()))
            .collect()
    }

    fn colors(lines: &[HlLine]) -> Vec<HighlightColor> {
        let mut out: Vec<HighlightColor> =
            lines.iter().flat_map(|l| l.iter().map(|s| s.fg)).collect();
        out.sort_by_key(|c| (c.r, c.g, c.b));
        out.dedup();
        out
    }

    #[test]
    fn incremental_matches_streaming_appends() {
        let mut cache = HighlightCache::new(HighlightTheme::Dark);
        // Streamed in three appends, the last leaving a partial line.
        let a = "fn main() {\n";
        let b = "fn main() {\n    let x = 1;\n";
        let c = "fn main() {\n    let x = 1;\n    println!(\"{x}\")";
        assert_eq!(text(&cache.highlight("rust", a)), a);
        assert_eq!(text(&cache.highlight("rust", b)), b);
        let inc = cache.highlight("rust", c);
        assert_eq!(text(&inc), c);
        // A fresh cache highlighting the full content in one shot must agree
        // (styles and split) with the incremental path.
        let full = highlight_code("rust", c, HighlightTheme::Dark);
        assert_eq!(inc.len(), full.len());
        for (li, fl) in inc.iter().zip(full.iter()) {
            assert_eq!(li, fl);
        }
        // Re-requesting identical content is a pure cache hit (same result).
        assert_eq!(cache.highlight("rust", c), inc);
    }

    #[test]
    fn an_info_string_picks_its_grammar() {
        let rust = highlight_code("rust", RUST, HighlightTheme::Dark);
        let plain = highlight_code("", RUST, HighlightTheme::Dark);
        assert_eq!(text(&rust), RUST);
        assert_eq!(text(&plain), RUST);
        // The grammar colours the keywords, the string and the function name;
        // plain text keeps every span in the theme's foreground.
        assert!(
            colors(&rust).len() > 1,
            "a rust block renders in one colour: {:?}",
            colors(&rust)
        );
        assert_eq!(
            colors(&plain).len(),
            1,
            "a block with no grammar is not plain: {:?}",
            colors(&plain)
        );
        assert_ne!(colors(&rust), colors(&plain));
    }

    #[test]
    fn an_unknown_or_absent_language_falls_back_to_plain() {
        let absent = highlight_code("", RUST, HighlightTheme::Dark);
        let unknown = highlight_code("not-a-real-language", RUST, HighlightTheme::Dark);
        assert_eq!(unknown, absent);
        assert_eq!(text(&unknown), RUST);
        assert!(!has_grammar("", RUST));
        assert!(!has_grammar("not-a-real-language", RUST));
        assert!(has_grammar("rust", RUST));
    }

    #[test]
    fn the_dark_theme_foregrounds_match_the_hub_stylesheet_palette() {
        // Every foreground the dark theme sets for a scope, plus its default
        // foreground. The hub's `src/app.css` carries one `.hl-<rrggbb>` rule per
        // entry, so a syntect theme upgrade that changes the palette fails here
        // first; add the rule beside the others when this list moves.
        let theme = HighlightTheme::Dark.theme();
        let mut colors: Vec<String> = theme
            .scopes
            .iter()
            .filter_map(|item| item.style.foreground)
            .chain(theme.settings.foreground)
            .map(|c| format!("{:02x}{:02x}{:02x}", c.r, c.g, c.b))
            .collect();
        colors.sort();
        colors.dedup();
        assert_eq!(
            colors,
            [
                "2b303b", "4f5b66", "565656", "65737e", "8fa1b3", "967efb", "96b5b4", "a3be8c",
                "a6e22e", "ab7967", "b48ead", "bf616a", "c0c5ce", "d08770", "ebcb8b", "eff1f5",
                "f92672",
            ]
            .map(String::from)
        );
    }

    #[test]
    fn the_theme_selector_picks_the_palette_for_the_mode() {
        let dark = highlight_code("rust", RUST, HighlightTheme::Dark);
        let light = highlight_code("rust", RUST, HighlightTheme::Light);
        assert_eq!(text(&light), RUST);
        // The same code differs in colour, not in text: the theme is applied.
        assert_ne!(colors(&dark), colors(&light));
        // base16-ocean.dark is a dark panel and base16-ocean.light a light one.
        let (r, g, b) = panel_bg_rgb(HighlightTheme::Dark);
        assert!(
            r < 0x80 && g < 0x80 && b < 0x80,
            "dark bg {r:#x}{g:#x}{b:#x}"
        );
        let (r, g, b) = panel_bg_rgb(HighlightTheme::Light);
        assert!(
            r > 0x80 && g > 0x80 && b > 0x80,
            "light bg {r:#x}{g:#x}{b:#x}"
        );
        assert_eq!(HighlightTheme::default(), HighlightTheme::Dark);
    }
}
