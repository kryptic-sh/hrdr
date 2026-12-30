//! Secondary text (`muted`) and decoration (`faint`) as the frame actually
//! paints them: the split has to survive the whole render path, not just the
//! style functions that build the lines.

use super::*;

/// One frame's rows as a plain string per row, for failure messages.
fn rows(buf: &ratatui::buffer::Buffer, width: u16) -> Vec<String> {
    (0..buf.area.height)
        .map(|y| {
            (0..width)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect()
        })
        .collect()
}

/// The first cell of the row holding `needle`, as `(column, row)`.
fn find_text(buf: &ratatui::buffer::Buffer, width: u16, needle: &str) -> Option<(u16, u16)> {
    rows(buf, width).iter().enumerate().find_map(|(y, row)| {
        let at = row.find(needle)?;
        Some((row[..at].chars().count() as u16, y as u16))
    })
}

/// The painted pair held to the AA line: the cell's own background where the
/// frame painted one, the theme's page where the cell sits on the terminal's
/// (hrdr paints no page of its own — see `docs/tui-guide.md`). The harness
/// pins `color = "always"`, so every colour here is RGB and measurable.
fn assert_clears(cell: &ratatui::buffer::Cell, theme: &crate::theme::Theme, what: &str) {
    let rgb = |c: Color| match c {
        Color::Rgb(r, g, b) => Some((r, g, b)),
        _ => None,
    };
    let on = match cell.bg {
        Color::Reset => theme.background.and_then(rgb),
        other => rgb(other),
    };
    let (Some(fg), Some(bg)) = (rgb(cell.fg), on) else {
        panic!(
            "{what}: the painted pair is measurable, got {:?} on {:?}",
            cell.fg, cell.bg
        );
    };
    let ratio = crate::contrast::contrast_ratio(fg, bg);
    assert!(
        ratio >= crate::contrast::MIN_TEXT_CONTRAST,
        "{what}: {fg:?} on {bg:?} is {ratio:.2}"
    );
}

/// Secondary text and decoration, each read off the buffer the renderer
/// wrote: a pending todo and a finished tool's output are text, the scrollbar
/// down the right edge is decoration, and the ask modal's key hint is text
/// again — none of them sharing a style with the other kind.
#[tokio::test]
async fn secondary_text_is_muted_and_decoration_is_faint() {
    let mut h = Harness::new(vec![]).await;
    for i in 0..30 {
        h.app.push_entry(Entry::system(format!("filler {i}")));
    }
    // A finished, successful shell call — its output is secondary text.
    let mut tool = Entry::tool_running("c1", "shell", r#"{"command":"echo hi"}"#);
    if let EntryKind::Tool {
        result, ok, done, ..
    } = &mut tool.kind
    {
        *result = "secondary output line".to_string();
        *ok = true;
        *done = true;
    }
    h.app.push_entry(tool);
    // A pending todo: secondary text as well.
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "pending work".to_string(),
        id: 0,
        status: "pending".to_string(),
        evidence: None,
        waits_on: None,
    }];
    // The lone call still groups (a group of one folds to its summary), so
    // open it up — the output is what the test reads.
    h.app.verbose = true;

    const W: u16 = 60;
    let mut term = Terminal::new(TestBackend::new(W, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let theme = h.app.theme.clone();
    {
        let buf = term.backend().buffer();
        let cell = |x: u16, y: u16| buf.cell(Position::new(x, y)).unwrap().clone();

        let (x, y) = find_text(buf, W, "pending work")
            .unwrap_or_else(|| panic!("the todo renders:\n{}", rows(buf, W).join("\n")));
        let todo = cell(x, y);
        assert_eq!(todo.fg, theme.muted, "a pending todo is muted");
        assert_clears(&todo, &theme, "a pending todo");

        let (x, y) = find_text(buf, W, "secondary output line")
            .unwrap_or_else(|| panic!("the tool output renders:\n{}", rows(buf, W).join("\n")));
        let output = cell(x, y);
        assert_eq!(output.fg, theme.muted, "tool output is muted");
        assert_clears(&output, &theme, "tool output");

        // The scrollbar's track is the border down the transcript's right edge.
        let track_y = (0..25)
            .find(|&y| cell(W - 1, y).symbol() == "│")
            .unwrap_or_else(|| panic!("the scrollbar track draws:\n{}", rows(buf, W).join("\n")));
        assert_eq!(
            cell(W - 1, track_y).fg,
            theme.faint,
            "the scrollbar is faint"
        );
    }

    // The ask modal's key hint, on the modal drawn over the same frame. The
    // page only owns the draw with a live request behind it (`ask_open`), so
    // queue one.
    h.app
        .pending_asks
        .lock()
        .unwrap()
        .push_back(hrdr_agent::PendingAsk {
            id: hrdr_agent::AskId::new(1),
            agent: hrdr_agent::AgentRef::Main,
            kind: hrdr_agent::AskKind::Question,
            question: "which one?".to_string(),
            options: vec!["first".to_string()],
        });
    h.app.ask = Some(crate::app::ask::AskModal::new(
        hrdr_agent::AskId::new(1),
        "which one?".to_string(),
        vec!["first".to_string()],
    ));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let (x, y) = find_text(buf, W, "Enter to pick")
        .unwrap_or_else(|| panic!("the ask hint renders:\n{}", rows(buf, W).join("\n")));
    let hint = buf.cell(Position::new(x, y)).unwrap().clone();
    assert_eq!(hint.fg, theme.muted, "a hint is muted");
    assert_clears(&hint, &theme, "a hint");
}
