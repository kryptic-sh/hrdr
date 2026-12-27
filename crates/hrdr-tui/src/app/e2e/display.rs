//! ASCII mode and colour depth.

use super::*;

// ---------------------------------------------------------------------------
// ASCII mode and colour depth
// ---------------------------------------------------------------------------

/// Seed a transcript that carries the runes a tool's own text writes into it
/// (`↳`), the notice prose the app writes, and a wide rune. `/verbose` makes the
/// tool result visible; a collapsed group would only draw its summary.
fn seed_glyph_inventory(h: &mut Harness) {
    h.app.verbose = true;
    h.app.transcript_mut().push(Entry::now(EntryKind::User(
        "plain user text: /tmp/notes.txt".into(),
    )));
    h.app.transcript_mut().push(Entry::now(EntryKind::System(
        "⚠ warning — check this · now".into(),
    )));
    h.app.transcript_mut().push(Entry::now(EntryKind::Tool {
        id: "call-1".into(),
        name: "agent".into(),
        args: "{}".into(),
        result: "↳ delegated to sub #1\n    ↳ cargo test: 155 passed\n⏸ paused\n≥ $1.24\n−1 slack\n🔑 wide rune".into(),
        ok: true,
        done: true,
    }));
}

/// An ASCII frame carries no rune from the pass's inventory — the tool-written
/// `↳` included — while ASCII user text is untouched and the geometry is the
/// Unicode frame's.
#[tokio::test]
async fn ascii_mode_removes_every_inventory_rune_and_keeps_the_geometry() {
    let mut unicode = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |_| {},
    )
    .await;
    seed_glyph_inventory(&mut unicode);
    let unicode_frame = unicode.frame();
    let unicode_text = buffer_to_string(&unicode_frame);
    assert!(
        unicode_text.contains('↳'),
        "the Unicode frame draws the tool's rune: {unicode_text:?}"
    );
    assert!(
        unicode_text.contains('🔑'),
        "the Unicode frame draws the wide rune: {unicode_text:?}"
    );
    assert!(
        unicode_text.contains('⚠'),
        "the Unicode frame draws the notice prose: {unicode_text:?}"
    );
    let mut unchanged = unicode_frame.clone();
    crate::glyphs::sanitize(
        &mut unchanged,
        hrdr_app::Glyphs::Unicode,
        hrdr_app::ColorDepth::TrueColor,
    );
    assert_eq!(
        unchanged, unicode_frame,
        "Unicode and truecolour are a no-op on a real frame"
    );

    let mut ascii = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.glyph_mode = Some("ascii".to_string()),
    )
    .await;
    seed_glyph_inventory(&mut ascii);
    let ascii_frame = ascii.frame();
    let ascii_text = buffer_to_string(&ascii_frame);

    for rune in crate::glyphs::inventory() {
        assert!(
            !ascii_text.contains(rune),
            "{rune:?} survived the ASCII pass: {ascii_text:?}"
        );
    }
    assert!(
        ascii_text.contains("plain user text: /tmp/notes.txt"),
        "user-supplied ASCII text is unchanged: {ascii_text:?}"
    );
    assert!(
        ascii_text.contains("> delegated to sub #1"),
        "the tool's ↳ became >: {ascii_text:?}"
    );
    assert!(
        ascii_text.contains("> cargo test: 155 passed"),
        "the todo evidence echo's ↳ became >: {ascii_text:?}"
    );
    assert!(
        ascii_text.contains("| paused"),
        "the goal list's ⏸ became |: {ascii_text:?}"
    );
    assert!(
        ascii_text.contains("> $1.24"),
        "the cost floor's ≥ became >: {ascii_text:?}"
    );
    assert!(
        ascii_text.contains("-1 slack"),
        "a config warning's − became -: {ascii_text:?}"
    );
    assert!(
        ascii_text.contains("*  wide rune"),
        "the wide rune's first cell became *: {ascii_text:?}"
    );
    assert!(
        ascii_text.contains("! warning - check this | now"),
        "the notice prose's ⚠, em dash and · are mapped: {ascii_text:?}"
    );
    assert!(
        !private_use_glyph(&ascii_text),
        "no private-use glyph survives, hudr's own bar included: {ascii_text:?}"
    );
    // hudr's own bar: the Unicode frame draws its Nerd-Font private-use icons
    // there, and an ASCII frame must get the bar's own ASCII icons rather than
    // the `?` the glyph fallback leaves for a rune it does not know.
    let bar = |text: &str| -> String {
        text.lines()
            .find(|line| line.contains("local://test-model"))
            .expect("the hudr bar carries the model")
            .to_string()
    };
    let unicode_bar = bar(&unicode_text);
    let ascii_bar = bar(&ascii_text);
    assert!(
        private_use_glyph(&unicode_bar),
        "the Unicode bar draws hudr's Nerd icons: {unicode_bar:?}"
    );
    assert!(
        !ascii_bar.contains('?'),
        "the ASCII bar draws hudr's own ASCII icons, not the ? fallback: {ascii_bar:?}"
    );

    // Geometry: the pass substitutes a cell's symbol, never a column. Compare
    // the mapped frame with the frame it was mapped from, so the pass is the
    // only difference between them; the ASCII harness's own rows are not
    // comparable column-for-column, because its tempdir and session name differ.
    let mut mapped = unicode_frame.clone();
    crate::glyphs::sanitize(
        &mut mapped,
        hrdr_app::Glyphs::Ascii,
        hrdr_app::ColorDepth::TrueColor,
    );
    assert_geometry_holds(&unicode_frame, &mapped);
}

/// Whether `text` holds a private-use glyph — the range the Nerd Font icon set
/// lives in, and the one hudr's default bar draws.
fn private_use_glyph(text: &str) -> bool {
    text.chars().any(|c| matches!(c, '\u{e000}'..='\u{f8ff}'))
}

/// One row of a frame as its cells' symbols, in column order.
fn row_cells(buf: &Buffer) -> Vec<Vec<&str>> {
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| {
                    buf.cell(Position::new(x, y))
                        .expect("every cell of the area")
                        .symbol()
                })
                .collect()
        })
        .collect()
}

/// The pass substitutes one cell's symbol for ASCII, never a column: every row
/// keeps its drawn width, a `↳` a tool wrote keeps its own cell, and a row with
/// nothing to map is untouched. The row carrying a wide rune is the one place a
/// two-column glyph becomes one column, and its continuation cell stays as the
/// renderer laid it out.
fn assert_geometry_holds(unicode: &Buffer, ascii: &Buffer) {
    let unicode_rows = row_cells(unicode);
    let ascii_rows = row_cells(ascii);
    assert_eq!(
        unicode_rows.len(),
        ascii_rows.len(),
        "a mapped frame has the rows it was mapped from"
    );

    let mut tool_runes = 0;
    let mut wide_rows = 0;
    for (y, (u, a)) in unicode_rows.iter().zip(&ascii_rows).enumerate() {
        for (x, symbol) in u.iter().enumerate() {
            if *symbol == "↳" {
                tool_runes += 1;
                assert_eq!(
                    a[x], ">",
                    "row {y} column {x}: the tool's ↳ stays in its own cell"
                );
            }
        }
        let unicode_text = u.concat();
        let ascii_text = a.concat();
        if unicode_text.is_ascii() {
            assert_eq!(
                ascii_text, unicode_text,
                "row {y} has no rune to map, so it is untouched"
            );
            continue;
        }
        // A cell whose symbol draws two columns (a wide rune) is the only cell
        // whose replacement can change its row's drawn width.
        let wide: Vec<usize> = (0..u.len())
            .filter(|&x| unicode_width::UnicodeWidthStr::width(u[x]) == 2)
            .collect();
        if wide.is_empty() {
            assert_eq!(
                unicode_width::UnicodeWidthStr::width(ascii_text.trim_end()),
                unicode_width::UnicodeWidthStr::width(unicode_text.trim_end()),
                "row {y} keeps its column count: {unicode_text:?} -> {ascii_text:?}"
            );
            continue;
        }
        wide_rows += 1;
        let wide_count = wide.len();
        for x in wide {
            assert_eq!(
                unicode_width::UnicodeWidthStr::width(a[x]),
                1,
                "row {y} column {x}: the wide rune became one column"
            );
            if let Some(continuation) = u.get(x + 1) {
                assert_eq!(
                    a[x + 1],
                    *continuation,
                    "row {y} column {x}: its continuation cell is untouched"
                );
            }
        }
        // The wide rune's two columns are one glyph now; every other cell keeps
        // its own column, so the row loses exactly one column per wide rune.
        assert_eq!(
            unicode_width::UnicodeWidthStr::width(ascii_text.trim_end()) + wide_count,
            unicode_width::UnicodeWidthStr::width(unicode_text.trim_end()),
            "row {y} keeps its column count apart from the wide rune: \
             {unicode_text:?} -> {ascii_text:?}"
        );
    }
    assert!(
        tool_runes > 0,
        "the frame carries the tool-written ↳ this compares"
    );
    assert!(wide_rows > 0, "the frame carries a wide rune this compares");
}

/// No colour depth leaves every cell on the terminal's own foreground and
/// background; the default frame is proven to have colour to reset first.
#[tokio::test]
async fn color_never_resets_every_cell() {
    let mut rich = Harness::new(vec![]).await;
    let rich_frame = rich.frame();
    assert!(
        rich_frame
            .content
            .iter()
            .any(|cell| cell.fg != Color::Reset || cell.bg != Color::Reset),
        "the truecolour frame really paints colour"
    );

    let mut plain = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.color = Some("never".to_string()),
    )
    .await;
    let plain_frame = plain.frame();
    assert!(
        plain_frame
            .content
            .iter()
            .all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset),
        "never leaves no cell with a colour"
    );
}

fn is_base16(color: Color) -> bool {
    !matches!(color, Color::Rgb(..) | Color::Indexed(..))
}

/// At 16 colours no RGB or 256-colour index survives — hudr's own 256-colour
/// bar included — while the theme's RGB is quantized to named base-16 colours
/// rather than reset.
#[tokio::test]
async fn color_16_maps_every_cell_to_a_base_16_colour() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| {
            ui.color = Some("16".to_string());
            // hudr keeps its own depth at 16; its cells are the double
            // quantization the final pass has to cover.
            ui.hudr = Some(toml::from_str("color = \"256\"").expect("a valid hudr override table"));
        },
    )
    .await;
    let frame = h.frame();

    for cell in &frame.content {
        assert!(
            is_base16(cell.fg),
            "a foreground escaped the base-16 palette: {:?}",
            cell.fg
        );
        assert!(
            is_base16(cell.bg),
            "a background escaped the base-16 palette: {:?}",
            cell.bg
        );
    }
    assert!(
        frame
            .content
            .iter()
            .any(|cell| is_base16(cell.fg) && cell.fg != Color::Reset),
        "the theme's RGB was quantized to named base-16 colours, not merely reset"
    );
}

/// An ASCII decision draws hudr's row with ASCII icons even where the `[hudr]`
/// table asks for nerd ones: the frame's decisions are applied to hudr's
/// config at render time, last of all — and the table itself reaches the
/// renderer exactly as written, with no pin folded into it.
#[tokio::test]
async fn ascii_mode_limits_the_hudr_row_and_keeps_the_table_as_written() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| {
            ui.glyph_mode = Some("ascii".to_string());
            ui.color = Some("never".to_string());
            ui.icons = Some("nerd".to_string());
            ui.hudr = Some(
                toml::from_str("icons = \"nerd\"\ncolor = \"always\"")
                    .expect("a valid hudr override table"),
            );
        },
    )
    .await;

    assert_eq!(h.app.glyphs, hrdr_app::Glyphs::Ascii);
    assert_eq!(h.app.color_depth, hrdr_app::ColorDepth::None);
    assert_eq!(h.app.icon_mode, hjkl_icons::IconMode::Ascii);

    let table = h
        .app
        .hudr_overrides
        .as_ref()
        .expect("the existing table survives")
        .as_table()
        .expect("a table");
    assert_eq!(table["icons"].as_str(), Some("nerd"));
    assert_eq!(table["color"].as_str(), Some("always"));

    let painted = h.render();
    assert!(
        painted.contains("mdl:"),
        "the frame's ASCII limit draws the model icon: {painted:?}"
    );
    assert!(
        !painted.contains('\u{f525}'),
        "no nerd glyph reaches an ASCII frame: {painted:?}"
    );
}

/// A reload resolves the glyph set, colour depth and icon mode again, closes
/// crossterm's colour gate when the depth is `None`, and asks the driver for a
/// full repaint.
#[tokio::test]
async fn a_reload_re_resolves_glyphs_colour_and_icon_set() {
    // Hold the process-global (reentrant) gate across the reload and assertions; data home first.
    let mut h = Harness::new(vec![]).await;
    let _gate = crate::color_gate::lock();
    assert_eq!(h.app.glyphs, hrdr_app::Glyphs::Unicode);
    assert_eq!(h.app.color_depth, hrdr_app::ColorDepth::TrueColor);
    assert!(!h.app.take_repaint(), "the first frame needs no clearing");

    let ui = hrdr_app::UiConfig {
        glyph_mode: Some("ascii".to_string()),
        color: Some("never".to_string()),
        icons: Some("nerd".to_string()),
        ..Default::default()
    };
    let cfg = h.app.cfg.clone();
    // The gate is process-global: this test closes it, so it puts it back. It is
    // primed open first, because on a captured stdout crossterm memoises
    // "disabled" by itself — a gate that was never opened would satisfy the
    // assertion below whether or not the reload applies the policy.
    let was_disabled = crossterm::style::Colored::ansi_color_disabled_memoized();
    crate::apply_color_policy(hrdr_app::ColorDepth::TrueColor);
    h.app.apply_runtime_config(&cfg, &ui);

    assert_eq!(h.app.glyphs, hrdr_app::Glyphs::Ascii);
    assert_eq!(h.app.color_depth, hrdr_app::ColorDepth::None);
    assert_eq!(h.app.icon_mode, hjkl_icons::IconMode::Ascii);
    assert!(
        crossterm::style::Colored::ansi_color_disabled_memoized(),
        "the reload closed crossterm's gate, so `never` takes effect without a restart"
    );
    assert!(
        h.app.take_repaint(),
        "a changed glyph set and depth clear the screen before the next frame"
    );

    // The same decisions a second time are not a change.
    h.app.apply_runtime_config(&cfg, &ui);
    assert!(
        !h.app.take_repaint(),
        "an unchanged reload leaves the frame as it is"
    );

    // No table is fabricated for the frame's decisions: they reach hudr's
    // config at render time, so a reload carries the user's table — none here
    // — through untouched.
    assert!(
        h.app.hudr_overrides.is_none(),
        "nothing is synthesised where the user wrote no table"
    );

    // Put the process-global gate back where this test found it.
    crate::apply_color_policy(if was_disabled {
        hrdr_app::ColorDepth::None
    } else {
        hrdr_app::ColorDepth::TrueColor
    });
}

/// The `ui` a reload applies to drop a truecolour session to 16 colours.
fn sixteen_colors() -> hrdr_app::UiConfig {
    hrdr_app::UiConfig {
        color: Some("16".to_string()),
        ..Default::default()
    }
}

/// The derived colours are calculated for one depth, so a reload that changes
/// it makes the theme again.
#[tokio::test]
async fn a_reload_to_16_colours_makes_the_theme_again() {
    let mut h = Harness::new(vec![]).await;
    let _gate = crate::color_gate::lock();
    assert_ne!(h.app.theme.muted, Color::Gray, "truecolour derives an RGB");

    let cfg = h.app.cfg.clone();
    h.app.apply_runtime_config(&cfg, &sixteen_colors());

    assert_eq!(h.app.color_depth, hrdr_app::ColorDepth::Ansi16);
    assert_eq!(h.app.theme.muted, Color::Gray);
}

/// `/theme` previews nothing until a key is pressed, so a reload in that moment
/// shows the reloaded theme, not the highlighted row.
#[tokio::test]
async fn a_reload_before_the_first_preview_shows_the_users_theme() {
    let mut h = Harness::new(vec![]).await;
    let _gate = crate::color_gate::lock();
    let nord = crate::theme::Theme::load(Some("nord"), h.app.color_depth).user;
    assert_ne!(h.app.theme.user, nord, "the reload changes the theme");
    h.submit("/theme").await;

    let cfg = h.app.cfg.clone();
    let ui = hrdr_app::UiConfig {
        theme: Some("nord".to_string()),
        ..Default::default()
    };
    h.app.apply_runtime_config(&cfg, &ui);
    assert_eq!(h.app.theme.user, nord);

    h.press(KeyCode::Esc);
    assert_eq!(h.app.theme.user, nord, "nothing to restore over it");
}

/// With a `/theme` preview on screen, a reload that changes the depth remakes
/// both the preview and the theme Esc restores.
#[tokio::test]
async fn a_reload_under_the_theme_picker_remakes_what_esc_restores() {
    let mut h = Harness::new(vec![]).await;
    let _gate = crate::color_gate::lock();
    let original_user = h.app.theme.user;
    h.submit("/theme").await;
    h.type_str("dracula");
    let preview_user = h.app.theme.user;
    assert_ne!(preview_user, original_user, "dracula is previewed");

    let cfg = h.app.cfg.clone();
    h.app.apply_runtime_config(&cfg, &sixteen_colors());
    assert_eq!(h.app.theme.user, preview_user, "the preview stays");
    assert_eq!(h.app.theme.muted, Color::Gray, "made for 16 colours");

    h.press(KeyCode::Esc);
    assert_eq!(h.app.theme.user, original_user, "the original comes back");
    assert_eq!(h.app.theme.muted, Color::Gray, "made for 16 colours");
}

/// The repaint flag a reload raises has to reach the *terminal*, not just the
/// `App`: the frame painted before the reload is cleared before the next one, so
/// no substituted cell from it survives.
///
/// The test above proves the flag is raised; this drives the production step that
/// takes it ([`crate::tui::begin_frame`]) against a `TestBackend` that still holds
/// the old frame.
#[tokio::test]
async fn a_reload_clears_the_terminal_before_the_next_frame() {
    use ratatui::widgets::Paragraph;

    // Hold the process-global gate across the reload; the Harness takes data home first.
    let mut h = Harness::new(vec![]).await;
    let _gate = crate::color_gate::lock();
    let mut terminal = Terminal::new(TestBackend::new(20, 3)).unwrap();
    terminal
        .draw(|frame| frame.render_widget(Paragraph::new("OLD FRAME"), frame.area()))
        .unwrap();
    let painted = |terminal: &Terminal<TestBackend>| -> String {
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    };
    assert!(
        painted(&terminal).contains('O'),
        "the previous frame is on the terminal before the reload"
    );

    let was_disabled = crossterm::style::Colored::ansi_color_disabled_memoized();
    crate::apply_color_policy(hrdr_app::ColorDepth::TrueColor);
    let ui = hrdr_app::UiConfig {
        glyph_mode: Some("ascii".to_string()),
        color: Some("never".to_string()),
        ..Default::default()
    };
    let cfg = h.app.cfg.clone();
    h.app.apply_runtime_config(&cfg, &ui);
    crate::tui::begin_frame(&mut h.app, &mut terminal).expect("a test backend cannot fail");
    assert_eq!(
        painted(&terminal),
        " ".repeat(20 * 3),
        "the taken repaint flag cleared the terminal before the next frame"
    );

    // An unchanged reload takes no flag, so a frame painted after it survives.
    terminal
        .draw(|frame| frame.render_widget(Paragraph::new("NEW FRAME"), frame.area()))
        .unwrap();
    h.app.apply_runtime_config(&cfg, &ui);
    crate::tui::begin_frame(&mut h.app, &mut terminal).expect("a test backend cannot fail");
    assert!(
        painted(&terminal).contains('N'),
        "a reload that changed no decision leaves the frame as it is"
    );

    crate::apply_color_policy(if was_disabled {
        hrdr_app::ColorDepth::None
    } else {
        hrdr_app::ColorDepth::TrueColor
    });
}
