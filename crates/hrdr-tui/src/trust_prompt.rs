//! The directory-trust question, asked before a session opens.
//!
//! It lives here, and it is drawn with ratatui, for one reason: **portability**.
//! Hand-written escape sequences are fine on any Unix terminal and are not safe
//! on Windows. crossterm only emits ANSI once it has confirmed the console can
//! parse it ([`crossterm::ansi_support::supports_ansi`], which lazily turns on
//! `ENABLE_VIRTUAL_TERMINAL_PROCESSING`); where it cannot, crossterm falls back
//! to direct WinAPI calls, and any escape byte written by hand around those calls
//! reaches the screen as literal garbage. Going through ratatui's
//! `CrosstermBackend` means every colour and attribute on this screen takes
//! whichever of those two paths the console actually supports.
//!
//! Drawing it here also means it shares the session's own [`Theme`] and the same
//! `hjkl_splash` logo animation the header uses, rather than a second copy that
//! could drift from it.
//!
//! It paints its own [`Terminal`], so it is outside `ui::draw`'s final pass and
//! applies that pass itself: every frame is sanitized for the resolved glyph set
//! and colour depth, and crossterm's colour gate is set from the same depth
//! before the first one. Without that, a terminal that cannot render the rich
//! forms would be asked the trust question in Unicode and truecolour.

use std::io::{
    Stdout,
    stdout,
};
use std::path::Path;
use std::time::{
    Duration,
    Instant,
};

use crossterm::event::{
    self,
    Event,
    KeyCode,
    KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen,
    LeaveAlternateScreen,
    disable_raw_mode,
    enable_raw_mode,
};
use hrdr_agent::trust::TrustChoice;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{
    Alignment,
    Rect,
};
use ratatui::style::{
    Modifier,
    Style,
};
use ratatui::text::{
    Line,
    Span,
};
use ratatui::widgets::Paragraph;

use crate::theme::Theme;

/// How long a frame waits for a key before repainting. Short enough that the
/// logo animates smoothly, long enough that an idle question is not a spin.
const FRAME: Duration = Duration::from_millis(80);

/// Left margin for every line on this screen, in columns.
const MARGIN: u16 = 2;

/// Columns between an option's label and its description.
const LABEL_GAP: usize = 3;

/// One option on a prompt's menu: the letter that picks it, its label, and the
/// blurb beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Item {
    /// The letter that chooses this row without walking to it.
    key: char,
    label: &'static str,
    blurb: &'static str,
}

/// The question's options, in order. Cancel is last, and is the default.
/// In a session whose sandbox is already `jail`, trust changes nothing about
/// this session — no instructions are loaded and the tool set stays jailed — so
/// the blurbs say only what it records for later sessions.
fn ask_items(session_jail: bool) -> [Item; 3] {
    let trust_blurb = if session_jail {
        "record this directory for future sessions (this session stays jailed)"
    } else {
        "load this directory's instructions, full tool set"
    };
    [
        Item {
            key: 't',
            label: "trust",
            blurb: trust_blurb,
        },
        Item {
            key: 'u',
            label: "untrusted",
            blurb: "open jailed: read the tree, run nothing from it",
        },
        Item {
            key: 'c',
            label: "cancel",
            blurb: "quit without opening",
        },
    ]
}

/// The confirmation's options. "No" is last, and is the default.
const CONFIRM: &[Item] = &[
    Item {
        key: 'y',
        label: "yes, I'm sure",
        blurb: "remember this directory as trusted",
    },
    Item {
        key: 'n',
        label: "no, go back",
        blurb: "return to the previous question",
    },
];

/// Ask whether `cwd` may steer this session, on the terminal, before any session
/// exists. `ui` is the launch config the TUI would use: the theme it names, and
/// the glyph and colour modes this screen has to draw in.
///
/// Returns [`TrustChoice::Cancel`] when there is no terminal to ask on — the same
/// answer as "I do not know what is being asked".
pub fn ask_trust(
    cwd: &Path,
    logo: &str,
    ui: &hrdr_app::UiConfig,
    unix_style_paths: bool,
    session_jail: bool,
) -> TrustChoice {
    let glyphs = ui.glyphs();
    let depth = ui.color_depth();
    let Ok(mut screen) = AskScreen::enter() else {
        return TrustChoice::Cancel;
    };
    // Before the first frame, and only once there is a screen to paint: an
    // explicit `color = "always"` must win over the `NO_COLOR` crossterm
    // memoised, and `never` must close the gate — the same call `hrdr_tui::run`
    // makes before the session's first draw. After `enter()`, because a failed
    // one draws nothing, and crossterm's gate is process-global: leaving it
    // flipped for a prompt that never appeared is a side effect nobody asked
    // for.
    crate::apply_color_policy(depth);
    let theme = Theme::load(ui.theme.as_deref(), depth);
    let menus = PromptMenus {
        logo,
        theme: &theme,
        glyphs,
        depth,
        unix_style_paths,
        session_jail,
    };
    let choice = run_menus(&mut screen.terminal, cwd, &menus);
    // `screen` drops here: alternate screen left, raw mode off, cursor back —
    // on every path out, including a panic in the loop.
    choice
}

/// The terminal this screen borrows, given back on drop.
///
/// A guard rather than paired calls: there are several ways out of a menu — a
/// choice, Esc, Ctrl-C, a panic — and a terminal left in raw mode on the
/// alternate screen is one the user has to `reset` by hand.
struct AskScreen {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl AskScreen {
    fn enter() -> std::io::Result<Self> {
        enable_raw_mode()?;
        if let Err(e) = execute!(stdout(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(e);
        }
        let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
        let _ = terminal.hide_cursor();
        Ok(Self { terminal })
    }
}

impl Drop for AskScreen {
    fn drop(&mut self) {
        let _ = self.terminal.show_cursor();
        let _ = execute!(stdout(), LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

fn trust_header(
    cwd: &Path,
    theme: &Theme,
    unix_style_paths: bool,
    session_jail: bool,
) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::raw(""),
        Line::styled(
            "hrdr has not been opened in this directory before:",
            Style::default().fg(theme.assistant),
        ),
        Line::raw(""),
        Line::styled(
            format!(
                "  {}",
                hrdr_editor::sanitize_for_terminal(&hrdr_tools::display_path(
                    cwd,
                    unix_style_paths
                ))
            ),
            Style::default().fg(theme.accent),
        ),
        Line::raw(""),
    ];
    if session_jail {
        for line in [
            "This session is already jailed: it loads none of this directory's",
            "instructions, and the agent runs none of its code. Trusting only",
            "records the directory for future, unjailed sessions.",
        ] {
            lines.push(Line::styled(line, Style::default().fg(theme.muted)));
        }
    } else {
        for line in [
            "Its AGENTS.md and command files are instructions that reach the model,",
            "and the agent runs commands in this directory without asking first.",
            "Trust it only if you know where it came from.",
        ] {
            lines.push(Line::styled(line, Style::default().fg(theme.muted)));
        }
    }
    lines.push(Line::raw(""));
    lines
}

/// The confirmation screen's head: what trusting a directory remembers. In a
/// jailed session trusting records the directory for future unjailed sessions.
fn confirm_header(theme: &Theme, session_jail: bool) -> Vec<Line<'static>> {
    let lines = if session_jail {
        [
            "Trusting is remembered — every future unjailed session here loads this",
            "directory's instructions without asking again.",
        ]
    } else {
        [
            "Trusting is remembered — every future session here loads this",
            "directory's instructions without asking again.",
        ]
    };
    let mut out = vec![Line::raw("")];
    for line in lines {
        out.push(Line::styled(line, Style::default().fg(theme.assistant)));
    }
    out.push(Line::raw(""));
    out
}

/// What the question needs that does not change between its screens: the logo
/// and the resolved display choices, the path style, and whether the session is
/// already jailed.
struct PromptMenus<'a> {
    logo: &'a str,
    theme: &'a Theme,
    glyphs: hrdr_app::Glyphs,
    depth: hrdr_app::ColorDepth,
    unix_style_paths: bool,
    session_jail: bool,
}

/// The question, then the confirmation, until one of them settles it.
fn run_menus(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    cwd: &Path,
    menus: &PromptMenus<'_>,
) -> TrustChoice {
    let head = trust_header(cwd, menus.theme, menus.unix_style_paths, menus.session_jail);
    let ask = ask_items(menus.session_jail);
    let confirm = confirm_header(menus.theme, menus.session_jail);

    loop {
        // Default: cancel, the last entry.
        match menu(
            terminal,
            menus.logo,
            menus.theme,
            &head,
            &ask,
            ask.len() - 1,
            menus.glyphs,
            menus.depth,
        ) {
            Some(0) => match menu(
                terminal,
                menus.logo,
                menus.theme,
                &confirm,
                CONFIRM,
                1,
                menus.glyphs,
                menus.depth,
            ) {
                Some(0) => return TrustChoice::Trusted,
                // "no, go back" and Esc both return to the first question.
                _ => continue,
            },
            Some(1) => return TrustChoice::Untrusted,
            _ => return TrustChoice::Cancel,
        }
    }
}

/// Draw `head` under the animated logo, then `items` as a selectable list
/// starting at `default`. Returns the chosen index, or `None` for Esc, `q` and
/// Ctrl-C.
#[allow(clippy::too_many_arguments)]
fn menu(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    logo: &str,
    theme: &Theme,
    head: &[Line<'static>],
    items: &[Item],
    default: usize,
    glyphs: hrdr_app::Glyphs,
    depth: hrdr_app::ColorDepth,
) -> Option<usize> {
    let mut sel = default;
    let anchor = Instant::now();
    // Measured from the labels, so adding an option cannot leave the list ragged.
    let label_w = items.iter().map(|i| i.label.chars().count()).max()? + LABEL_GAP;

    loop {
        let mut lines = crate::ui::splash_lines(logo, theme, anchor);
        lines.push(Line::raw(""));
        lines.extend(head.iter().cloned());
        for (i, item) in items.iter().enumerate() {
            let selected = i == sel;
            // Caret AND bold AND colour: the selection has to survive a terminal
            // with no truecolour and a theme that left the role unset, and the
            // caret survives both.
            let marker = if selected { "❯ " } else { "  " };
            let label_style = if selected {
                Style::default().fg(theme.user).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.muted)
            };
            lines.push(Line::from(vec![
                Span::styled(marker.to_string(), label_style),
                Span::styled(format!("{}) ", item.key), label_style),
                Span::styled(format!("{:label_w$}", item.label), label_style),
                Span::styled(item.blurb.to_string(), Style::default().fg(theme.muted)),
            ]));
        }
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            "↑/↓ or j/k to move · enter or a row's letter to choose · esc cancels",
            Style::default().fg(theme.muted),
        ));

        // A failed draw means the terminal is gone; treat it as no answer.
        if terminal
            .draw(|f| {
                let area = f.area();
                let inner = Rect {
                    x: area.x + MARGIN,
                    y: area.y,
                    width: area.width.saturating_sub(MARGIN),
                    height: area.height,
                };
                f.render_widget(
                    Paragraph::new(lines.clone()).alignment(Alignment::Left),
                    inner,
                );
                // The last statement of the draw, exactly as `ui::draw` does it:
                // the frame this screen paints is sanitized for the same glyph
                // set and colour depth the session would use.
                crate::glyphs::sanitize(f.buffer_mut(), glyphs, depth);
            })
            .is_err()
        {
            return None;
        }

        // Wake often enough to advance the animation whether or not a key came.
        match event::poll(FRAME) {
            Ok(true) => match event::read() {
                // `Release` and `Repeat` arrive too on terminals with keyboard
                // enhancement; acting on both edges would move two rows per press.
                Ok(Event::Key(k)) if k.kind == KeyEventKind::Press => {
                    match menu_key(k.code, k.modifiers, items, sel) {
                        MenuKey::Up => sel = sel.checked_sub(1).unwrap_or(items.len() - 1),
                        MenuKey::Down => sel = (sel + 1) % items.len(),
                        MenuKey::Pick(i) => return Some(i),
                        MenuKey::Cancel => return None,
                        MenuKey::Ignore => {}
                    }
                }
                Ok(_) => {}
                Err(_) => return None,
            },
            Ok(false) => {}
            Err(_) => return None,
        }
    }
}

/// What one key press does in a menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuKey {
    /// Highlight the row above, wrapping to the last.
    Up,
    /// Highlight the row below, wrapping to the first.
    Down,
    /// Choose the row at this index.
    Pick(usize),
    /// Answer nothing.
    Cancel,
    /// No meaning here.
    Ignore,
}

/// The action `code` has in a menu of `items`: the arrows and `j`/`k` move,
/// `Enter` chooses the highlighted row, `Esc`, `q` and Ctrl-C cancel, and a
/// row's own letter chooses it without walking there.
fn menu_key(code: KeyCode, modifiers: KeyModifiers, items: &[Item], sel: usize) -> MenuKey {
    if code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
        return MenuKey::Cancel;
    }
    match code {
        KeyCode::Up | KeyCode::Char('k') => MenuKey::Up,
        KeyCode::Down | KeyCode::Char('j') => MenuKey::Down,
        KeyCode::Enter => MenuKey::Pick(sel),
        KeyCode::Esc | KeyCode::Char('q') => MenuKey::Cancel,
        KeyCode::Char(c) => items
            .iter()
            .position(|item| item.key == c)
            .map_or(MenuKey::Ignore, MenuKey::Pick),
        _ => MenuKey::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn trust_path_header_renders_styles_and_sanitizes_controls() {
        let raw = "C:\\work/mixed\\name\u{1b}[2J\u{7f}\u{85}";
        for (style, windows_label) in [
            (true, "C:/work/mixed/name·[2J··"),
            (false, "C:\\work\\mixed\\name·[2J··"),
        ] {
            let head = trust_header(Path::new(raw), &Theme::default(), style, false);
            let label = if cfg!(windows) {
                windows_label
            } else {
                "C:\\work/mixed\\name·[2J··"
            };
            assert_eq!(head[3].to_string(), format!("  {label}"));
            let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
            terminal
                .draw(|frame| {
                    frame.render_widget(Paragraph::new(head), frame.area());
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let row: String = (0..100)
                .map(|x| buffer.cell((x, 3)).unwrap().symbol())
                .collect();
            assert_eq!(row.trim_end(), format!("  {label}"));
        }
    }

    /// The trust prompt in an already-jailed session does not promise what jail
    /// turns off: trust only records the directory for future sessions.
    #[test]
    fn a_jailed_trust_prompt_says_the_session_stays_jailed() {
        let items = ask_items(true);
        assert!(
            !items[0].blurb.contains("full tool set")
                && items[0].blurb.contains("stays jailed")
                && items[0].blurb.contains("record"),
            "jailed trust blurb records only: {:?}",
            items[0]
        );
        let joined = |lines: Vec<Line<'static>>| {
            lines
                .iter()
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let text = joined(trust_header(
            Path::new("/plain/dir"),
            &Theme::default(),
            true,
            true,
        ));
        assert!(
            text.contains("already jailed")
                && !text.contains("instructions that reach the model")
                && text.contains("records"),
            "jailed header does not claim instructions load: {text}"
        );
        let open = joined(trust_header(
            Path::new("/plain/dir"),
            &Theme::default(),
            true,
            false,
        ));
        assert!(
            open.contains("instructions that reach the model"),
            "non-jailed header keeps its warning: {open}"
        );
        let jailed_confirm = joined(confirm_header(&Theme::default(), true));
        assert!(
            jailed_confirm.contains("future unjailed session")
                && !jailed_confirm.contains("future session here"),
            "the jailed confirmation does not promise future sessions load it: {jailed_confirm}"
        );
    }

    /// Commands run without asking: the header says so, and does not put an
    /// approval step in front of a trust decision that has none.
    #[test]
    fn the_header_says_commands_run_without_asking() {
        let open = trust_header(Path::new("/plain/dir"), &Theme::default(), true, false)
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            open.contains("runs commands in this directory without asking"),
            "the header says commands run unasked: {open}"
        );
        assert!(
            !open.contains("approve"),
            "nothing is approved per command: {open}"
        );
    }

    /// Each row's letter chooses it without walking there, and the arrows, `j`/
    /// `k`, `Enter`, `Esc`, `q` and Ctrl-C keep the meanings they had.
    #[test]
    fn a_rows_letter_chooses_it_and_the_other_keys_keep_theirs() {
        let ask = ask_items(false);
        let none = KeyModifiers::NONE;
        for (key, picked) in [('t', 0), ('u', 1), ('c', 2)] {
            assert_eq!(
                menu_key(KeyCode::Char(key), none, &ask, 2),
                MenuKey::Pick(picked),
                "`{key}` picks row {picked} wherever the highlight is"
            );
        }
        for (key, picked) in [('y', 0), ('n', 1)] {
            assert_eq!(
                menu_key(KeyCode::Char(key), none, CONFIRM, 1),
                MenuKey::Pick(picked),
                "`{key}` picks confirm row {picked}"
            );
        }
        assert_eq!(menu_key(KeyCode::Up, none, &ask, 0), MenuKey::Up);
        assert_eq!(menu_key(KeyCode::Char('k'), none, &ask, 0), MenuKey::Up);
        assert_eq!(menu_key(KeyCode::Down, none, &ask, 2), MenuKey::Down);
        assert_eq!(menu_key(KeyCode::Char('j'), none, &ask, 2), MenuKey::Down);
        assert_eq!(menu_key(KeyCode::Enter, none, &ask, 1), MenuKey::Pick(1));
        for (code, modifiers) in [
            (KeyCode::Esc, none),
            (KeyCode::Char('q'), none),
            (KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            assert_eq!(
                menu_key(code, modifiers, CONFIRM, 0),
                MenuKey::Cancel,
                "{code:?} cancels on either menu"
            );
        }
        assert_eq!(
            menu_key(KeyCode::Char('z'), none, &ask, 0),
            MenuKey::Ignore,
            "a letter no row carries does nothing"
        );
    }

    /// Every row is reachable by its own letter: no two rows share one, and no
    /// row takes a letter `menu_key` answers to itself (`j`/`k` move, `q`
    /// cancels), which would leave that row unpickable.
    #[test]
    fn every_rows_letter_chooses_that_row() {
        for menu in [&ask_items(false)[..], &ask_items(true)[..], CONFIRM] {
            for (i, item) in menu.iter().enumerate() {
                assert_eq!(
                    menu_key(KeyCode::Char(item.key), KeyModifiers::NONE, menu, 0),
                    MenuKey::Pick(i),
                    "`{}` does not choose row {i} of {:?}",
                    item.key,
                    menu.iter().map(|i| i.key).collect::<Vec<_>>()
                );
            }
        }
    }
}
