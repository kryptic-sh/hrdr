use super::panels::pack_loader_segments;
use super::status::{
    logo_path,
    logo_size,
};
use super::*;

/// The rendered text of a line, padding included.
pub(super) fn text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

#[cfg(test)]
mod clamp_tests {
    use super::clamp_u16;

    /// The transcript's cumulative wrapped-row count is kept in `usize` to
    /// avoid overflow, but the handful of places it crosses into ratatui's
    /// `u16`-only scroll APIs must saturate at `u16::MAX`, not truncate — a
    /// raw `as u16` on a session taller than 65535 rows wraps back down
    /// (mod 65536) to a small, unrelated number, which would snap the
    /// scrollbar/offset math to somewhere near the top instead of the bottom.
    #[test]
    fn clamp_u16_saturates_instead_of_wrapping() {
        assert_eq!(clamp_u16(0), 0);
        assert_eq!(clamp_u16(65_535), u16::MAX);
        assert_eq!(clamp_u16(65_536), u16::MAX, "one past the max still clamps");
        assert_eq!(clamp_u16(100_000), u16::MAX);
        // What the bug actually did: `100_000 as u16` truncates to
        // `100_000 % 65_536 = 34_464` — nowhere near u16::MAX.
        assert_ne!(clamp_u16(100_000), (100_000usize % 65_536) as u16);
    }
}

#[cfg(test)]
mod selection_tests {
    use super::{
        Buffer,
        HitRect,
        Modifier,
        Position,
        Rect,
        paint_selection,
    };

    /// A buffer with `rows` written left-aligned, one per line.
    fn buffer(rows: &[&str], width: u16) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, width, rows.len() as u16));
        for (y, row) in rows.iter().enumerate() {
            for (x, ch) in row.chars().enumerate() {
                if let Some(cell) = buf.cell_mut(Position::new(x as u16, y as u16)) {
                    cell.set_symbol(&ch.to_string());
                }
            }
        }
        buf
    }

    /// A selection inside one row copies just that run of cells, and marks them.
    #[test]
    fn a_one_row_selection_copies_the_run_under_it() {
        let mut buf = buffer(&["hello world"], 20);
        let rect = HitRect {
            x: 0,
            y: 0,
            w: 20,
            h: 1,
        };

        assert_eq!(paint_selection(&mut buf, rect, ((6, 0), (10, 0))), "world");
        assert!(
            buf.cell(Position::new(6, 0))
                .expect("cell")
                .style()
                .add_modifier
                .contains(Modifier::REVERSED),
            "the selected cells are highlighted"
        );
        assert!(
            !buf.cell(Position::new(5, 0))
                .expect("cell")
                .style()
                .add_modifier
                .contains(Modifier::REVERSED),
            "and only those"
        );
    }

    /// A selection across rows flows through the ends of the rows it crosses —
    /// it is a terminal-style selection, not a rectangular block — and each row
    /// loses its trailing blanks.
    #[test]
    fn a_multi_row_selection_flows_through_the_row_ends() {
        let mut buf = buffer(&["first line", "second", "third line"], 20);
        let rect = HitRect {
            x: 0,
            y: 0,
            w: 20,
            h: 3,
        };

        assert_eq!(
            paint_selection(&mut buf, rect, ((6, 0), (4, 2))),
            "line\nsecond\nthird"
        );
    }

    /// Trailing blanks are trimmed per row, so a selection dragged past the end
    /// of the text doesn't copy the padding it swept over.
    #[test]
    fn trailing_blanks_are_trimmed() {
        let mut buf = buffer(&["short"], 20);
        let rect = HitRect {
            x: 0,
            y: 0,
            w: 20,
            h: 1,
        };

        assert_eq!(paint_selection(&mut buf, rect, ((0, 0), (19, 0))), "short");
    }
}

/// Block chrome + tool detail routing — the parts of the transcript renderer
/// that don't need a live `App`.
#[cfg(test)]
mod block_tests {
    use super::*;

    use crate::app::LayoutStyle;
    use crate::ui::tool_group::summary_lines;
    use crate::ui::working_line::section_live_phrase;

    /// Total display width of a rendered line.
    fn w(line: &Line<'_>) -> usize {
        line.spans.iter().map(Span::width).sum()
    }

    /// Every block is padded on all four sides: a blank row above and below, one
    /// column of background either side of the content, and every row filled to
    /// the full block width so the background paints a solid rectangle.
    ///
    /// Regression: dropping the top/bottom rows (or the right-hand fill) makes
    /// user prompts and tool blocks bleed into the terminal background — the
    /// visual separation between transcript entries disappears.
    #[test]
    fn render_block_pads_all_four_sides() {
        let body = vec![Line::from(Span::raw("hi"))];
        let lines = render_block(body, 10, Color::Blue, None, LayoutStyle::Comfy);

        assert_eq!(lines.len(), 3, "1 body row + a blank row above and below");
        assert_eq!(text(&lines[0]).trim(), "", "top pad row is blank");
        assert_eq!(text(&lines[2]).trim(), "", "bottom pad row is blank");
        let body_row = text(&lines[1]);
        assert!(
            body_row.starts_with(&" ".repeat(BLOCK_PAD_X)),
            "BLOCK_PAD_X columns of left padding: {body_row:?}"
        );
        assert_eq!(body_row.trim(), "hi");
        assert!(
            body_row.ends_with(&" ".repeat(BLOCK_PAD_X)),
            "at least BLOCK_PAD_X columns on the right: {body_row:?}"
        );
        for line in &lines {
            assert_eq!(w(line), 10, "every row fills the block width");
            for span in &line.spans {
                assert_eq!(
                    span.style.bg,
                    Some(Color::Blue),
                    "every span carries the bg"
                );
            }
        }
    }

    /// A body line that names its own background paints its whole row — the
    /// padding columns and the left bar included — so a selected panel row
    /// reads as a full-width highlight; a span keeps its own background over
    /// the line's, and the pad rows above and below keep the block's.
    #[test]
    fn a_body_line_background_dresses_the_whole_row() {
        let row = Line::from(Span::styled("hi", Style::default().fg(Color::Red)))
            .style(Style::default().bg(Color::Blue));
        let lines = render_block(
            vec![row],
            10,
            Color::Green,
            Some(Color::Yellow),
            LayoutStyle::Comfy,
        );
        let body = &lines[1];
        assert_eq!(w(body), 10, "the row fills the block width");
        for span in &body.spans {
            assert_eq!(span.style.bg, Some(Color::Blue), "row bg over {span:?}");
        }
        let bar = &body.spans[0];
        assert_eq!(bar.content, "┃");
        assert_eq!(
            bar.style.fg,
            Some(Color::Yellow),
            "the bar keeps its colour"
        );
        assert_eq!(lines[0].spans[0].style.bg, Some(Color::Green), "top pad");
        assert_eq!(lines[2].spans[0].style.bg, Some(Color::Green), "bottom pad");
        // The line's style sits under the span's: the span keeps its own fg
        // while the line supplies the background.
        let label = body
            .spans
            .iter()
            .find(|span| span.content == "hi")
            .expect("the label span");
        assert_eq!(label.style.fg, Some(Color::Red), "the span keeps its fg");

        // A span with no style of its own inherits the line's fg and modifier,
        // and takes the block background when neither names one.
        let plain = Line::from(Span::raw("xy")).style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::ITALIC),
        );
        let lines = render_block(vec![plain], 10, Color::Green, None, LayoutStyle::Comfy);
        let span = lines[1]
            .spans
            .iter()
            .find(|span| span.content == "xy")
            .expect("the unstyled span");
        assert_eq!(span.style.fg, Some(Color::Cyan), "line fg inherited");
        assert!(
            span.style.add_modifier.contains(Modifier::ITALIC),
            "line modifier inherited: {:?}",
            span.style
        );
        assert_eq!(span.style.bg, Some(Color::Green), "block bg inherited");

        // An inline span with its own background keeps it; the rest of the row
        // and the pads take the line's.
        let mixed = Line::from(vec![
            Span::styled("ab", Style::default().bg(Color::Magenta)),
            Span::raw("cd"),
        ])
        .style(Style::default().bg(Color::Blue));
        let lines = render_block(vec![mixed], 10, Color::Green, None, LayoutStyle::Comfy);
        let cells: Vec<(char, Style)> = lines[1]
            .spans
            .iter()
            .flat_map(|span| {
                let style = span.style;
                span.content.chars().map(move |ch| (ch, style))
            })
            .collect();
        assert_eq!(cells[2].1.bg, Some(Color::Magenta), "inline span bg");
        assert_eq!(cells[3].1.bg, Some(Color::Magenta), "inline span bg");
        assert_eq!(cells[4].1.bg, Some(Color::Blue), "rest of the row");
        assert_eq!(cells[0].1.bg, Some(Color::Blue), "left pad");
        assert_eq!(cells[9].1.bg, Some(Color::Blue), "right pad");
    }

    /// The flush variant keeps the side padding and drops the blank rows: the
    /// snug status line's own chrome.
    #[test]
    fn render_block_flush_keeps_only_the_side_padding() {
        let body = vec![Line::from(Span::raw("hi"))];
        let lines = render_block_flush(body, 10, Color::Blue, None);

        assert_eq!(
            lines.len(),
            1,
            "the body row alone, no blank row above or below"
        );
        let row = text(&lines[0]);
        assert!(
            row.starts_with(&" ".repeat(BLOCK_PAD_X)),
            "BLOCK_PAD_X columns of left padding: {row:?}"
        );
        assert_eq!(row.trim(), "hi");
        assert_eq!(w(&lines[0]), 10, "still filled to the block width");
        for span in &lines[0].spans {
            assert_eq!(
                span.style.bg,
                Some(Color::Blue),
                "every span carries the bg"
            );
        }

        // A long line wraps inside the block here too, keeping the padding.
        let lines = render_block_flush(
            vec![Line::from(Span::raw("aaa bbb ccc ddd"))],
            12,
            Color::Blue,
            None,
        ); // content width 8
        assert_eq!(lines.len(), 2, "the wrapped body rows only: {lines:?}");
        assert_eq!(
            text(&lines[0]).trim_end(),
            format!("{}aaa bbb", " ".repeat(BLOCK_PAD_X)),
            "breaks at whitespace, padding intact"
        );
        for line in &lines {
            assert_eq!(w(line), 12, "every row still fills the block width");
            assert!(text(line).starts_with(&" ".repeat(BLOCK_PAD_X)));
        }

        // An empty body renders nothing, exactly as `render_block` does.
        assert!(render_block_flush(Vec::new(), 10, Color::Blue, None).is_empty());
    }

    /// The compact layout style's chrome is the flush one: `render_block_padded`
    /// under `layout_pad(Compact)` is `render_block_flush` row for row, and
    /// under `layout_pad(Comfy)` it is the padded `render_block` — the two
    /// names a style change moves, with nothing else between them.
    #[test]
    fn the_compact_chrome_is_the_flush_chrome() {
        let body = || {
            vec![
                Line::from(Span::raw("a line that wraps at ten")),
                Line::from(Span::raw("tail")),
            ]
        };
        let (width, bg, border) = (10, Color::Blue, Some(Color::Yellow));
        assert_eq!(layout_pad(LayoutStyle::Comfy), VerticalPad::FULL);
        assert_eq!(layout_pad(LayoutStyle::Compact), VerticalPad::NONE);
        assert_eq!(
            render_block_padded(body(), width, bg, border, layout_pad(LayoutStyle::Compact)),
            render_block_flush(body(), width, bg, border),
            "the compact style keeps only the side padding"
        );
        assert_eq!(
            render_block_padded(body(), width, bg, border, layout_pad(LayoutStyle::Comfy)),
            render_block(body(), width, bg, border, LayoutStyle::Comfy),
            "the comfy style is the padded chrome"
        );
        assert_ne!(
            render_block_flush(body(), width, bg, border),
            render_block(body(), width, bg, border, LayoutStyle::Comfy),
            "the two styles differ — the comparison above is not vacuous"
        );
    }

    /// A body line longer than the content width wraps *inside* the block: every
    /// continuation row keeps the left padding and the background.
    ///
    /// Regression: letting ratatui re-wrap the padded line put continuation rows
    /// at column 0 with no background — the stats line visibly broke out of its
    /// block.
    #[test]
    fn render_block_wraps_long_lines_inside_the_block() {
        let body = vec![Line::from(Span::raw("aaa bbb ccc ddd"))];
        let lines = render_block(body, 12, Color::Blue, None, LayoutStyle::Comfy); // content width 8
        assert!(lines.len() > 3, "the long line wrapped: {lines:?}");
        let pad = " ".repeat(BLOCK_PAD_X);
        for line in &lines {
            assert_eq!(w(line), 12, "every row still fills the block width");
            assert!(text(line).starts_with(&pad), "left padding on every row");
            for span in &line.spans {
                assert_eq!(span.style.bg, Some(Color::Blue));
            }
        }
        let rows: Vec<String> = lines.iter().map(text).collect();
        assert_eq!(
            rows[1].trim_end(),
            format!("{pad}aaa bbb"),
            "breaks at whitespace"
        );
    }

    /// Wrapping prefers a whitespace break, hard-breaks a word too long to fit,
    /// and measures in display columns so wide glyphs don't overshoot the row.
    #[test]
    fn wrap_spans_breaks_on_words_then_falls_back_to_a_hard_break() {
        let row_text =
            |r: &Vec<Span<'static>>| -> String { r.iter().map(|s| s.content.as_ref()).collect() };

        // Short enough: one row, untouched.
        assert_eq!(wrap_spans(vec![Span::raw("abc")], 8).len(), 1);

        // Word break.
        let rows = wrap_spans(vec![Span::raw("aaa bbb ccc")], 8);
        let texts: Vec<String> = rows.iter().map(row_text).collect();
        assert_eq!(texts, vec!["aaa bbb ", "ccc"]);

        // No whitespace to break on → hard break at the row width.
        let rows = wrap_spans(vec![Span::raw("aaaaaaaaaaaa")], 4);
        let texts: Vec<String> = rows.iter().map(row_text).collect();
        assert_eq!(texts, vec!["aaaa", "aaaa", "aaaa"]);

        // CJK glyphs are two columns wide: 2 per 4-column row, not 4.
        let rows = wrap_spans(vec![Span::raw("日本語だ")], 4);
        let texts: Vec<String> = rows.iter().map(row_text).collect();
        assert_eq!(texts, vec!["日本", "語だ"]);
        for r in &rows {
            assert!(r.iter().map(Span::width).sum::<usize>() <= 4);
        }
    }

    /// Wrapping preserves each span's style across the break, and coalesces
    /// same-style runs rather than emitting one span per character.
    #[test]
    fn wrap_spans_preserves_styles_across_the_break() {
        let red = Style::default().fg(Color::Red);
        let blue = Style::default().fg(Color::Blue);
        let rows = wrap_spans(
            vec![Span::styled("aaaa", red), Span::styled("bbbb", blue)],
            4,
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].len(), 1, "one coalesced span, not four");
        assert_eq!(rows[0][0].style.fg, Some(Color::Red));
        assert_eq!(rows[1][0].style.fg, Some(Color::Blue));
    }

    /// An empty body renders nothing at all — no stray padded rows for entries
    /// that produced no content (e.g. an assistant message before its first token).
    #[test]
    fn render_block_of_an_empty_body_is_empty() {
        assert!(render_block(Vec::new(), 20, Color::Reset, None, LayoutStyle::Comfy).is_empty());
    }

    /// A chunk of `n` rows, each naming its own index.
    fn rows_chunk(tag: &str, n: usize) -> Chunk<'static> {
        let rows: Vec<Line<'static>> = (0..n)
            .map(|i| Line::from(Span::raw(format!("{tag}{i}"))))
            .collect();
        Chunk::plain(ChunkRows::Ready(Rc::new(rows)), None)
    }

    fn row_text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// The viewport copies a SCREENFUL, never a blockful. A block is not bounded
    /// by the screen — one large `read` result or diff is tens of thousands of
    /// rows — and copying all of them per frame is what made a big block on
    /// screen lag every keystroke.
    #[test]
    fn the_viewport_copies_one_screen_of_rows_not_the_whole_block() {
        let chunks = vec![rows_chunk("a", 20_000)];
        let rows = viewport_rows(&chunks, 5_000, 30);
        assert_eq!(rows.len(), 30, "copied more than the viewport holds");
        assert_eq!(
            row_text(&rows[0]),
            "a5000",
            "window started at the wrong row"
        );
        assert_eq!(row_text(&rows[29]), "a5029");
    }

    /// The window spans blocks: it starts partway into the first and stops
    /// partway into the last, which is what scrolling between two blocks does.
    #[test]
    fn the_viewport_window_spans_consecutive_blocks() {
        let chunks = vec![rows_chunk("a", 4), rows_chunk("b", 4)];
        let rows = viewport_rows(&chunks, 3, 3);
        let text: Vec<String> = rows.iter().map(row_text).collect();
        assert_eq!(text, vec!["a3", "b0", "b1"]);
    }

    /// Fewer rows available than the viewport holds — a short transcript — is
    /// not an error and must not pad or loop.
    #[test]
    fn the_viewport_takes_what_there_is_when_the_rows_run_out() {
        let chunks = vec![rows_chunk("a", 2)];
        assert_eq!(viewport_rows(&chunks, 0, 30).len(), 2);
        // Skipping past the end yields nothing rather than underflowing.
        assert!(viewport_rows(&chunks, 99, 30).is_empty());
    }

    /// Content is laid out at width minus one padding column per side, so a body
    /// line that exactly fills `inner_width` still leaves both margins intact.
    #[test]
    fn inner_width_reserves_the_padding_on_each_side() {
        assert_eq!(inner_width(12) as usize, 12 - BLOCK_PAD_X * 2);
        // Degenerate widths must not underflow or produce a zero-width layout.
        assert_eq!(inner_width(BLOCK_PAD_X * 2), 1);
        assert_eq!(inner_width(0), 1);

        // A body line that exactly fills the content width still leaves both
        // margins intact.
        let inner = inner_width(12) as usize;
        let body = vec![Line::from(Span::raw("x".repeat(inner)))];
        let lines = render_block(body, 12, Color::Reset, None, LayoutStyle::Comfy);
        let pad = " ".repeat(BLOCK_PAD_X);
        assert_eq!(
            text(&lines[1]),
            format!("{pad}{}{pad}", "x".repeat(inner)),
            "BLOCK_PAD_X bg columns either side"
        );
    }

    /// `truncate_spans` cuts by display columns: a span that ends exactly on the
    /// boundary is kept whole, one that would straddle it is dropped rather than
    /// split, and a character is never cut in half.
    #[test]
    fn truncate_spans_cuts_at_column_boundaries() {
        let joined = |spans: Vec<Span<'static>>| -> String {
            spans.iter().map(|span| span.content.as_ref()).collect()
        };

        // Exactly at the boundary: nothing is dropped and nothing more is taken.
        assert_eq!(joined(truncate_spans(vec![Span::raw("abcd")], 4)), "abcd");
        // A wide glyph needs two columns, so the one that would straddle the
        // boundary is dropped whole instead of half-painted.
        assert_eq!(
            joined(truncate_spans(vec![Span::raw("ab界")], 3)),
            "ab",
            "a two-column glyph does not fit in the last column"
        );
        assert_eq!(
            joined(truncate_spans(vec![Span::raw("ab界")], 4)),
            "ab界",
            "and it fits whole when there is room"
        );
        // The cut is per character, never per byte: a multi-byte one-column char
        // is kept or dropped as a unit.
        assert_eq!(joined(truncate_spans(vec![Span::raw("aé")], 1)), "a");

        // Degenerate inputs draw nothing rather than panicking.
        assert!(truncate_spans(Vec::new(), 5).is_empty());
        assert!(truncate_spans(vec![Span::raw("text")], 0).is_empty());
    }

    /// The failure marker keeps its own columns even when the line fills the row:
    /// truncating the pair afterwards would cut exactly what has to be visible.
    #[test]
    fn the_failure_marker_is_not_truncated_away_by_a_full_width_line() {
        let inner = 60;
        let line = vec![Span::raw("y".repeat(inner))];
        let spans = custom_status_spans(&line, Some("exited with 3"), inner, Color::Reset);
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert!(
            text.ends_with(" status line failed (exited with 3)"),
            "the marker survives a full row: {text:?}"
        );
        assert!(
            text.starts_with('y'),
            "the line keeps what is left: {text:?}"
        );
        assert_eq!(spans.iter().map(Span::width).sum::<usize>(), inner);
    }

    /// A command that never produced a line still says why: the marker is the
    /// whole row, in place of the native bar.
    #[test]
    fn without_a_line_the_failure_is_the_whole_row() {
        let spans = custom_status_spans(&[], Some("no output"), 40, Color::Reset);
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, " status line failed (no output)");
    }

    /// A row too narrow for the marker cuts it to fit rather than writing past
    /// the row.
    #[test]
    fn a_failure_marker_wider_than_the_row_is_cut_to_it() {
        let spans = custom_status_spans(&[], Some("timed out after 2s"), 10, Color::Reset);
        assert_eq!(spans.iter().map(Span::width).sum::<usize>(), 10);
    }

    /// Backgrounds by kind: the model's voice (output + thinking) sits on the
    /// terminal background, a tool call shares the prompt's, and the remaining
    /// surfaces are mutually distinct so a reader can see where blocks start and
    /// stop.
    #[test]
    fn block_kinds_have_the_right_backgrounds() {
        let t = Theme::default();

        // No override for the banner, the model's output, or its thinking.
        assert_eq!(BlockKind::Header.bg(&t), Color::Reset);
        assert_eq!(BlockKind::Assistant.bg(&t), Color::Reset);
        assert_eq!(BlockKind::Reasoning.bg(&t), Color::Reset);

        // A tool call is part of the user's turn, so it shares that background.
        assert_eq!(BlockKind::Tool.bg(&t), t.user_bg);
        assert_eq!(BlockKind::Queued.bg(&t), t.user_bg);
        assert_eq!(BlockKind::User.bg(&t), t.user_bg);

        assert_eq!(BlockKind::Command.bg(&t), t.command_bg);
        assert_eq!(BlockKind::Stats.bg(&t), t.stats_bg);
        assert_eq!(BlockKind::ActivityBody.bg(&t), t.activity_bg);
        assert_eq!(BlockKind::PeerSent.bg(&t), t.peer_sent_bg);
        assert_eq!(BlockKind::PeerReceived.bg(&t), t.peer_received_bg);

        // Peer blocks wear their own left bar, distinct per direction and from
        // the prompt bar the user's own surfaces carry.
        assert_eq!(BlockKind::PeerSent.border(&t), Some(t.peer_sent_border));
        assert_eq!(
            BlockKind::PeerReceived.border(&t),
            Some(t.peer_received_border)
        );
        assert_ne!(
            BlockKind::PeerSent.border(&t),
            BlockKind::PeerReceived.border(&t)
        );
        assert_ne!(BlockKind::PeerSent.border(&t), BlockKind::User.border(&t));
        assert_ne!(
            BlockKind::PeerReceived.border(&t),
            BlockKind::User.border(&t)
        );

        // The tinted surfaces differ from each other and from the terminal.
        let bgs = [
            BlockKind::User.bg(&t),
            BlockKind::Command.bg(&t),
            BlockKind::Stats.bg(&t),
            BlockKind::ActivityBody.bg(&t),
            BlockKind::PeerSent.bg(&t),
            BlockKind::PeerReceived.bg(&t),
        ];
        for (i, a) in bgs.iter().enumerate() {
            assert_ne!(*a, Color::Reset, "tinted blocks carry their own bg");
            for b in &bgs[i + 1..] {
                assert_ne!(a, b, "block backgrounds must differ: {bgs:?}");
            }
        }
    }

    /// **Every row a block emits is exactly one screen row.**
    ///
    /// `render_block` wraps each body line to the block's inner width and pads it
    /// out to the full render width, so nothing it produces can wrap again at that
    /// width. The frame leans on this: it places the viewport by *counting* rows
    /// (`cum` in `draw_transcript`) instead of re-wrapping the transcript, which is
    /// what keeps a long session's frame cost flat. If a block ever emitted a row
    /// wider than the render width, that row would wrap on screen, every row below
    /// it would sit one line lower than the scroll math believes, and clicks on
    /// tool blocks would land on the wrong entry.
    #[test]
    fn every_block_row_is_exactly_one_screen_row() {
        let theme = Theme::default();
        let width = 24usize;
        // A long unbroken word, a long sentence, a CJK run (two columns per glyph)
        // and an empty line — every way a body line could overshoot the width.
        let body = vec![
            Line::from(Span::raw("supercalifragilisticexpialidocious")),
            Line::from(Span::raw("the quick brown fox jumps over the lazy dog")),
            Line::from(Span::raw("日本語のテキストは全角です")),
            Line::raw(""),
        ];
        for kind in [
            BlockKind::User,
            BlockKind::Assistant,
            BlockKind::Command,
            BlockKind::PeerSent,
            BlockKind::PeerReceived,
        ] {
            for style in [LayoutStyle::Comfy, LayoutStyle::Compact] {
                let rows = render_block(
                    body.clone(),
                    width,
                    kind.bg(&theme),
                    kind.border(&theme),
                    style,
                );
                for line in &rows {
                    let w: usize = line.spans.iter().map(Span::width).sum();
                    assert_eq!(
                        w, width,
                        "{style:?}/{kind:?}: every block row must fill exactly the render \
                         width: {line:?}"
                    );
                }
            }
        }
    }

    /// The shared activity summary counts the settled tool calls and breaks
    /// them down by tool name in the order they appear, in the past tense; a
    /// call still in flight is left out until it settles, and a failed settled
    /// call marks the section ✗.
    #[test]
    fn activity_summary_counts_settled_calls_and_marks_the_outcome() {
        let entry = |id: &str, name: &str, ok: bool, done: bool| {
            Entry::now(EntryKind::Tool {
                id: id.into(),
                name: name.into(),
                args: "{}".into(),
                result: String::new(),
                ok,
                done,
            })
        };
        let settled = vec![
            entry("a", "shell", true, true),
            entry("b", "read", true, true),
            entry("c", "shell", false, true),
        ];
        let section = hrdr_transcript::activity_section_at(&settled, 0).expect("one section");
        assert_eq!(
            section.summary.sections(),
            vec!["Ran 2 commands", "Read 1 file"],
            "verb phrases in first-seen order, no tool total"
        );
        assert!(!section.summary.all_ok, "a failed call fails the section");
        assert_eq!(
            section.summary.mark(),
            hrdr_transcript::ActivityMark::Failed
        );

        let running = vec![
            entry("a", "shell", true, false),
            entry("b", "read", true, true),
            entry("c", "grep", true, true),
            entry("d", "ls", true, true),
        ];
        let section = hrdr_transcript::activity_section_at(&running, 0).expect("one section");
        assert_eq!(
            section.summary.sections(),
            vec![
                "Read 1 file",
                "Searched for 1 pattern",
                "Listed 1 directory",
            ],
            "the call in flight is left out until it settles"
        );
        assert_eq!(
            section.summary.mark(),
            hrdr_transcript::ActivityMark::Ok,
            "three members settled without a failure"
        );

        // A lone command call reads `Loaded 1 command`, not a bare tool name.
        let solo = vec![entry("s", "command", true, true)];
        let section = hrdr_transcript::activity_section_at(&solo, 0).expect("one section");
        assert_eq!(section.summary.sections(), vec!["Loaded 1 command"]);

        // Pluralization: 2 of each, and `directory` → `directories`.
        let plural = vec![
            entry("a", "shell", true, true),
            entry("b", "ls", true, true),
            entry("c", "ls", true, true),
        ];
        let section = hrdr_transcript::activity_section_at(&plural, 0).expect("one section");
        assert_eq!(
            section.summary.sections(),
            vec!["Ran 1 command", "Listed 2 directories"]
        );

        // Nothing settled yet: no counts, and no outcome to mark.
        let unsettled = vec![entry("a", "shell", true, false)];
        let section = hrdr_transcript::activity_section_at(&unsettled, 0).expect("one section");
        assert!(section.summary.sections().is_empty());
        assert_eq!(
            section.summary.mark(),
            hrdr_transcript::ActivityMark::NothingSettled
        );
    }

    /// A tool entry for the summary-line tests: `done` false is a call in
    /// flight.
    fn tool_entry(id: &str, name: &str, args: &str, done: bool) -> Entry {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: args.into(),
            result: String::new(),
            ok: true,
            done,
        })
    }

    /// A closed section's summary line is the settled mark, then the muted
    /// past-tense segments joined by faint ` · ` dots — no live tail.
    #[test]
    fn a_closed_summary_line_is_the_marked_plain_list() {
        let theme = Theme::default();
        let transcript = vec![
            tool_entry("a", "shell", r#"{"command":"ls"}"#, true),
            tool_entry("b", "read", r#"{"path":"x"}"#, true),
        ];
        let section = hrdr_transcript::activity_section_at(&transcript, 0).expect("one section");
        let live = section_live_phrase(&transcript, &section, true);
        assert_eq!(live, None, "a closed section has no member in flight");
        let lines = summary_lines(&section.summary, live.as_deref(), &theme, 80);
        assert_eq!(lines.len(), 1);
        assert_eq!(text(&lines[0]), "✓ Ran 1 command · Read 1 file");
        let spans = &lines[0].spans;
        assert_eq!(spans[0].content.as_ref(), "✓ ");
        assert_eq!(spans[0].style.fg, Some(theme.success));
        assert_eq!(spans[1].content.as_ref(), "Ran 1 command");
        assert_eq!(spans[1].style.fg, Some(theme.muted));
        assert_eq!(spans[2].content.as_ref(), " · ");
        assert_eq!(spans[2].style.fg, Some(theme.faint));
        assert_eq!(spans[3].content.as_ref(), "Read 1 file");
        assert_eq!(spans[3].style.fg, Some(theme.muted));
    }

    /// An updating section's summary line is that settled list plus one final
    /// live tail segment in the accent colour and bold; when the member settles
    /// the live tail is replaced by its past-tense count.
    #[test]
    fn an_updating_summary_line_ends_with_the_live_tail_in_accent() {
        let theme = Theme::default();
        let transcript = vec![
            tool_entry("a", "shell", r#"{"command":"ls"}"#, true),
            tool_entry("m", "memory_edit", "{}", false),
        ];
        let section = hrdr_transcript::activity_section_at(&transcript, 0).expect("one section");
        let live = section_live_phrase(&transcript, &section, true);
        assert_eq!(live.as_deref(), Some("▸ Editing a memory…"));
        let lines = summary_lines(&section.summary, live.as_deref(), &theme, 80);
        assert_eq!(lines.len(), 1);
        assert_eq!(text(&lines[0]), "✓ Ran 1 command · ▸ Editing a memory…");
        let spans = &lines[0].spans;
        let last = spans.last().expect("the live span");
        assert_eq!(last.content.as_ref(), "▸ Editing a memory…");
        assert_eq!(last.style.fg, Some(theme.accent));
        assert!(
            last.style.add_modifier.contains(Modifier::BOLD),
            "the live tail is bold: {:?}",
            last.style
        );
        let separator = spans
            .iter()
            .rev()
            .nth(1)
            .expect("the separator before the live tail");
        assert_eq!(separator.content.as_ref(), " · ");
        assert_eq!(separator.style.fg, Some(theme.faint));

        // Settled: the live tail is gone and its past-tense count is in the
        // muted settled style instead.
        let mut settled = transcript;
        if let EntryKind::Tool { done, .. } = &mut settled[1].kind {
            *done = true;
        }
        let section = hrdr_transcript::activity_section_at(&settled, 0).expect("one section");
        assert_eq!(section_live_phrase(&settled, &section, true), None);
        let lines = summary_lines(&section.summary, None, &theme, 80);
        assert_eq!(text(&lines[0]), "✓ Ran 1 command · Updated 1 memory");
        assert!(
            lines[0]
                .spans
                .iter()
                .all(|span| span.style.fg != Some(theme.accent)),
            "nothing on a closed summary wears the live accent: {:?}",
            lines[0]
        );
    }

    /// Nothing settled yet and a member in flight: the live tail follows the
    /// neutral mark directly, with no separator before it.
    #[test]
    fn an_updating_section_with_nothing_settled_shows_only_its_live_tail() {
        let theme = Theme::default();
        let transcript = vec![tool_entry("m", "memory_edit", "{}", false)];
        let section = hrdr_transcript::activity_section_at(&transcript, 0).expect("one section");
        let live = section_live_phrase(&transcript, &section, true);
        assert_eq!(live.as_deref(), Some("▸ Editing a memory…"));
        let lines = summary_lines(&section.summary, live.as_deref(), &theme, 80);
        assert_eq!(text(&lines[0]), "· ▸ Editing a memory…");
        assert_eq!(
            lines[0].spans[0].style.fg,
            Some(theme.muted),
            "the neutral settled mark stays"
        );
        assert_eq!(lines[0].spans[1].style.fg, Some(theme.accent));
    }

    /// A thought streaming at the tail is a member in flight, so the summary
    /// line reads `▸ Thinking…`; settling it closes the line to its count.
    #[test]
    fn a_streaming_thought_reads_as_thinking_and_closes_when_it_settles() {
        let mut transcript = vec![Entry::now(EntryKind::Reasoning {
            text: "hmm".into(),
            took_ms: None,
        })];
        let section = hrdr_transcript::activity_section_at(&transcript, 0).expect("one section");
        assert_eq!(
            section_live_phrase(&transcript, &section, true).as_deref(),
            Some("▸ Thinking…")
        );
        if let EntryKind::Reasoning { took_ms, .. } = &mut transcript[0].kind {
            *took_ms = Some(1_500);
        }
        let section = hrdr_transcript::activity_section_at(&transcript, 0).expect("one section");
        assert_eq!(
            section_live_phrase(&transcript, &section, true),
            None,
            "a settled thought has no live tail"
        );
        assert_eq!(section.text(), "Thought for 2s");
    }

    /// A closed section stays mode 1 even while another section further down
    /// is updating.
    #[test]
    fn a_closed_section_before_an_updating_one_has_no_live_tail() {
        let transcript = vec![
            tool_entry("a", "shell", r#"{"command":"ls"}"#, true),
            Entry::assistant("between"),
            tool_entry("m", "memory_edit", "{}", false),
        ];
        let closed = hrdr_transcript::activity_section_at(&transcript, 0).expect("one section");
        assert_eq!(section_live_phrase(&transcript, &closed, true), None);
        let updating = hrdr_transcript::activity_section_at(&transcript, 2).expect("one section");
        assert_eq!(
            section_live_phrase(&transcript, &updating, true).as_deref(),
            Some("▸ Editing a memory…")
        );
    }

    /// A member still marked `done: false` in a section closed by a later
    /// breaker — a tool parked in the background by Esc Esc, then a notice or a
    /// reply — has no live tail: a closed section renders its settled list.
    #[test]
    fn a_running_member_in_a_closed_section_has_no_live_tail() {
        let theme = Theme::default();
        let transcript = vec![
            tool_entry("a", "shell", r#"{"command":"ls"}"#, true),
            tool_entry("e", "memory_edit", "{}", false),
            Entry::assistant("after"),
        ];
        let closed = hrdr_transcript::activity_section_at(&transcript, 0).expect("one section");
        assert_eq!(closed.end, 2, "the breaker closes the section");
        assert_eq!(
            section_live_phrase(&transcript, &closed, true),
            None,
            "a closed section has no live tail, even over a parked running call"
        );
        let lines = summary_lines(&closed.summary, None, &theme, 80);
        assert_eq!(text(&lines[0]), "✓ Ran 1 command");
        assert!(
            !text(&lines[0]).contains('▸'),
            "no live segment on the closed list: {:?}",
            lines[0]
        );

        // While it is the transcript's last section the same call is in flight.
        let last = transcript[..2].to_vec();
        let updating = hrdr_transcript::activity_section_at(&last, 0).expect("one section");
        assert_eq!(
            section_live_phrase(&last, &updating, true).as_deref(),
            Some("▸ Editing a memory…"),
            "the transcript's last section still names its running member"
        );
    }

    /// The live tail is never dropped: it wraps to a row of its own when the
    /// settled rows leave no room, and on a row too narrow for the whole phrase
    /// its tail is cut rather than its verb.
    #[test]
    fn the_live_tail_wraps_to_its_own_row_and_keeps_its_verb_when_cut() {
        let theme = Theme::default();
        let transcript = vec![
            tool_entry("a", "shell", r#"{"command":"ls"}"#, true),
            tool_entry("b", "read", r#"{"path":"x"}"#, true),
            tool_entry("m", "memory_edit", "{}", false),
        ];
        let section = hrdr_transcript::activity_section_at(&transcript, 0).expect("one section");
        let live = section_live_phrase(&transcript, &section, true);
        let live = live.as_deref().expect("a live tail");

        // 30 columns: the settled list fits with its mark, the live tail does
        // not, so it wraps to its own indented row.
        let lines = summary_lines(&section.summary, Some(live), &theme, 30);
        assert!(lines.len() > 1, "the live tail wraps: {lines:?}");
        for line in &lines {
            assert!(w(line) <= 30, "every row fits: {line:?}");
        }
        let last = lines.last().expect("a last row");
        assert_eq!(text(last), " ▸ Editing a memory…");
        assert_eq!(
            last.spans.last().expect("the live span").style.fg,
            Some(theme.accent)
        );

        // 16 columns: the live tail's own row is too narrow for the phrase, so
        // its tail is cut and its leading verb stays.
        let lines = summary_lines(&section.summary, Some(live), &theme, 16);
        for line in &lines {
            assert!(w(line) <= 16, "every row fits: {line:?}");
        }
        let last = text(lines.last().expect("a last row"));
        assert!(
            last.starts_with(" ▸ Editing"),
            "the cut row keeps its verb: {last:?}"
        );
        assert!(
            last.ends_with('…'),
            "the cut row ends in an ellipsis: {last:?}"
        );
    }

    /// The folded thinking summary reads `{mark} Thinking for 1m 32s` while
    /// the block streams and `{mark} Thought for 1m 32s` once it settles —
    /// mark and verb changing on one line, no age.
    #[test]
    fn thinking_summary_lines_settled_and_running() {
        let theme = Theme::default();
        let entry = Entry::now(EntryKind::Reasoning {
            text: "secret".into(),
            took_ms: Some(92_000),
        });
        let now = jiff::Timestamp::now();
        let settled = thinking_summary_lines(&entry, Some(92_000), false, now, "⠋", &theme, 80);
        assert_eq!(settled.len(), 1, "one line, however the clock ticks");
        let line = settled[0].to_string();
        assert_eq!(
            line, "✓ Thought for 1m 32s",
            "the settled summary is exactly mark + verb + duration, no age: {line:?}"
        );

        // While streaming: the loader mark, the progressive verb, no age.
        let running = thinking_summary_lines(&entry, None, true, now, "⠋", &theme, 80);
        let line = running[0].to_string();
        assert!(
            line.starts_with('⠋'),
            "the loader marks a running thought: {line:?}"
        );
        assert!(line.contains("Thinking for"), "progressive verb: {line:?}");
        assert!(!line.contains("Thought"), "not the settled verb: {line:?}");
    }

    /// A tool run spans consecutive collapsible calls AND the invisible entries
    /// between them — an empty assistant turn or an empty thinking block — so a
    /// call that arrives after one merges into the section already open. A
    /// visible entry (`edit`/`replace`, a user prompt, text, stats) ends the
    /// run; non-empty thinking joins it instead of splitting it.
    #[test]
    fn a_tool_run_spans_calls_and_absorbs_turn_markers() {
        let entry = |id: &str, name: &str| {
            Entry::now(EntryKind::Tool {
                id: id.into(),
                name: name.into(),
                args: "{}".into(),
                result: String::new(),
                ok: true,
                done: true,
            })
        };
        let section_end = |t: &[Entry], i: usize| {
            hrdr_transcript::activity_section_at(t, i).map(|section| section.end)
        };
        // [shell][read] — one run of two.
        let mut t = vec![entry("a", "shell"), entry("b", "read")];
        assert_eq!(section_end(&t, 0), Some(2), "the run spans both calls");
        assert_eq!(section_end(&t, 1), Some(2), "a member ends the same run");

        // [shell][empty assistant turn][read][empty assistant turn][bash]
        // — the empty turns are invisible, so all five fold into one section.
        t.push(Entry::assistant("")); // a tool-only turn's marker
        t.push(entry("c", "read"));
        t.push(Entry::assistant(""));
        t.push(entry("d", "bash"));
        assert_eq!(
            section_end(&t, 0),
            Some(6),
            "empty turn markers merge the runs"
        );
        assert_eq!(
            section_end(&t, 2),
            Some(6),
            "a mid-run member ends the same run"
        );

        // Non-empty thinking joins the same section.
        t.push(Entry::reasoning("thinking"));
        t.push(entry("h", "shell"));
        assert_eq!(
            section_end(&t, 0),
            Some(8),
            "a thought joins the section between calls"
        );

        // An `edit`/`replace` call ends the run — it never groups.
        t.push(entry("e", "edit"));
        assert_eq!(section_end(&t, 0), Some(8), "edit breaks the section");
        assert_eq!(section_end(&t, 8), None, "edit has no section");
        t.push(entry("f", "replace"));
        assert_eq!(section_end(&t, 9), None, "replace has no section");
        // The tool after the edit/replace opens a fresh section.
        t.push(entry("g", "shell"));
        assert_eq!(
            section_end(&t, 10),
            Some(11),
            "a fresh section after replace"
        );
    }

    /// Loader stats pack into width-bounded lines, breaking between ` · `-joined
    /// segments so a wrapped line never leads with the `·` separator, with the
    /// full content preserved in order — and every wrapped line indented one
    /// cell so it lines up under the spinner instead of starting flush.
    #[test]
    fn loader_segments_pack_between_separators() {
        let segments = vec![
            " ⠦ generating".to_string(),
            "ctx 454016 tok · in/out 454016/85 (5341.4:1)".to_string(),
            "128.2 tok/s (88631 out)".to_string(),
            "ttft 3.70s".to_string(),
            "1074.7s".to_string(),
            "started 20m ago".to_string(),
        ];
        let joined = segments.join(" · ");

        // Wide enough: everything on one line — the first line keeps no indent.
        assert_eq!(pack_loader_segments(&segments, 200), vec![joined.clone()]);

        // Narrow: breaks between segments, each line fits and none starts with
        // the separator, and stripping the indent from the wrapped rows
        // reproduces the original content in order.
        let lines = pack_loader_segments(&segments, 60);
        assert!(lines.len() > 1, "a narrow width must wrap: {lines:?}");
        assert!(
            lines[0].starts_with(" ⠦"),
            "the first line keeps the spinner's own space, nothing added: {:?}",
            lines[0]
        );
        for (i, line) in lines.iter().enumerate() {
            assert!(line.chars().count() <= 60, "each line fits: {line}");
            assert!(
                !line.trim_start().starts_with('·'),
                "no wrapped line starts with the separator: {line}"
            );
            if i > 0 {
                assert!(
                    line.starts_with(' '),
                    "a wrapped line is indented one cell: {line:?}"
                );
            }
        }
        let unindented: Vec<&str> = lines
            .iter()
            .enumerate()
            .map(|(i, l)| {
                if i == 0 {
                    l.as_str()
                } else {
                    l.strip_prefix(' ').unwrap_or(l)
                }
            })
            .collect();
        assert_eq!(
            unindented.join(" · "),
            joined,
            "no content lost or reordered"
        );

        // Empty segments (a missing ttft/started) are dropped, not rendered bare.
        assert_eq!(
            pack_loader_segments(&[" ⠦ inferring".into(), "".into(), "3.0s".into()], 200),
            vec![" ⠦ inferring · 3.0s"]
        );
    }

    /// Rows are measured in display cells: a segment of wide characters (a CJK
    /// session name, say) takes two cells per char, so packing by char count
    /// would run past the row.
    #[test]
    fn loader_segments_pack_by_display_width() {
        let segments = vec![
            " ⠦ generating".to_string(),
            "会话名称很长的会话".to_string(),
        ];
        // " ⠦ generating · " is 16 cells, the name 18: 34 in all, but 25 chars.
        let lines = pack_loader_segments(&segments, 30);
        assert_eq!(
            lines.len(),
            2,
            "34 cells cannot share a 30-cell row: {lines:?}"
        );
        for line in &lines {
            assert!(line.width() <= 30, "each row fits its cells: {line:?}");
        }
    }

    /// Reasoning uses the same markdown roles as assistant output, only dimmer —
    /// same hue, lower brightness.
    #[test]
    fn reasoning_markdown_is_a_dimmer_assistant() {
        let t = Theme::default();
        let (bright, dim) = (t.md_theme(), t.reasoning_md.clone());
        assert_ne!(bright.text, dim.text, "reasoning text is dimmed");
        let (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) = (bright.text, dim.text) else {
            panic!("default theme resolves to RGB");
        };
        assert!(r2 < r1 && g2 < g1 && b2 < b1, "every channel is darkened");
    }

    /// The rendered span carrying `content`, so a test can read the style an
    /// inline element was painted with.
    fn span_content<'a>(lines: &'a [Line<'static>], content: &str) -> &'a Span<'static> {
        lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|s| s.content.as_ref() == content)
            .unwrap_or_else(|| panic!("no span {content:?} in {lines:?}"))
    }

    /// Inline code is the block's normal text colour on a slightly lighter
    /// version of the block's background — not hjkl's default reverse video,
    /// which paints the block background behind the glyph and a colour of its
    /// own as the glyph.
    #[test]
    fn inline_code_wears_the_text_colour_on_a_lighter_block_surface() {
        let t = Theme::default();
        let md = t.md_theme();
        let bg = BlockKind::Tool.bg(&t);
        let lines = markdown_lines("run `cargo test` now", &md, bg, 40);
        let span = span_content(&lines, "cargo test");

        assert_eq!(
            span.style.fg,
            Some(md.text),
            "the block's normal text colour"
        );
        // The tool block sits on #1e2030; lifted ~8% toward white.
        assert_eq!(
            span.style.bg,
            Some(Color::Rgb(48, 50, 65)),
            "lighter surface"
        );
        assert!(
            !span.style.add_modifier.contains(Modifier::REVERSED),
            "no reverse video: {:?}",
            span.style
        );
    }

    /// A block background with no channels to blend — the terminal's own
    /// background, or a named/indexed colour — still gets a code surface.
    #[test]
    fn a_non_rgb_block_background_falls_back_to_the_fixed_code_surface() {
        let t = Theme::default();
        let md = t.md_theme();
        for bg in [Color::Reset, Color::Blue] {
            let lines = markdown_lines("a `x` b", &md, bg, 40);
            let span = span_content(&lines, "x");
            assert_eq!(
                span.style.bg,
                Some(Color::Rgb(0x32, 0x34, 0x3c)),
                "fixed surface for {bg:?}"
            );
            assert_eq!(span.style.fg, Some(md.text), "text colour for {bg:?}");
        }
    }

    /// Each block background lifts to its own code surface, so the span always
    /// looks a step lighter than the block it is painted on.
    #[test]
    fn two_block_backgrounds_lighten_to_two_code_surfaces() {
        let t = Theme::default();
        let md = t.md_theme();
        let (tool, command) = (BlockKind::Tool.bg(&t), BlockKind::Command.bg(&t));
        assert_ne!(tool, command, "the two blocks really do differ");

        let code_bg = |bg| {
            let lines = markdown_lines("a `x` b", &md, bg, 40);
            span_content(&lines, "x").style.bg
        };

        let (from_tool, from_command) = (code_bg(tool), code_bg(command));
        assert_ne!(
            from_tool, from_command,
            "one surface for every block: {from_tool:?} vs {from_command:?}"
        );
        // #1e2030 and #24283b, each lifted ~8% toward white.
        assert_eq!(from_tool, Some(Color::Rgb(48, 50, 65)));
        assert_eq!(from_command, Some(Color::Rgb(54, 57, 75)));
    }

    /// Fenced code blocks keep the block's own background — the lighter surface
    /// is inline code's alone.
    #[test]
    fn a_fenced_code_block_keeps_the_block_background() {
        let t = Theme::default();
        let bg = BlockKind::Tool.bg(&t);
        let lines = markdown_lines("```\nlet x = 1;\n```\n", &t.md_theme(), bg, 40);
        assert!(!lines.is_empty(), "the block rendered");
        for span in lines.iter().flat_map(|line| &line.spans) {
            assert_ne!(
                span.style.bg,
                Some(lighten_block_bg(bg)),
                "inline code's surface on a fenced block: {:?}",
                span.content
            );
        }
        assert!(
            lines
                .iter()
                .flat_map(|line| &line.spans)
                .any(|s| s.style.bg == Some(bg)),
            "the fenced block paints the block background: {lines:?}"
        );
    }

    /// The animation path covers every glyph cell of whatever art it's given, so
    /// changing the art can't leave the cursor tracing cells that aren't there.
    #[test]
    fn the_logo_path_is_derived_from_the_art() {
        const ART: &str = "█ █\n███\n█ █";
        let (rows, cols) = logo_size(ART);
        let glyphs = ART.chars().filter(|c| !c.is_whitespace()).count();
        let path = logo_path(ART);
        assert_eq!(path.len(), glyphs, "one path cell per glyph");
        for (row, col, _) in &path {
            assert!((*row as u16) < rows && (*col as u16) < cols, "in bounds");
        }
    }

    #[test]
    fn activity_section_head_returns_none_for_out_of_bounds_index() {
        assert_eq!(hrdr_transcript::activity_section_head(&[], 0), None);
        let one = [Entry::now(EntryKind::Tool {
            id: "a".into(),
            name: "shell".into(),
            args: "{}".into(),
            result: String::new(),
            ok: true,
            done: true,
        })];
        assert_eq!(hrdr_transcript::activity_section_head(&one, 0), Some(0));
        assert_eq!(hrdr_transcript::activity_section_head(&one, 1), None);
        assert_eq!(hrdr_transcript::activity_section_head(&one, 501), None);
    }
}

/// The transcript scrollbar's row-to-scroll mapping.
#[cfg(test)]
mod scrollbar_tests {
    use super::{
        HitRect,
        scrollbar_scroll_for_row,
    };

    /// The scrollbar's arrow rows jump to the ends and its track rows map in
    /// order across `0..=max_scroll`; out-of-range rows clamp, and a transcript
    /// with nothing to scroll stays at the top.
    #[test]
    fn scrollbar_rows_map_to_scroll_positions() {
        let rect = HitRect {
            x: 10,
            y: 5,
            w: 1,
            h: 12,
        };
        assert_eq!(scrollbar_scroll_for_row(rect, 5, 100), 0, "top arrow");
        assert_eq!(scrollbar_scroll_for_row(rect, 16, 100), 100, "bottom arrow");
        assert_eq!(
            scrollbar_scroll_for_row(rect, 6, 100),
            0,
            "first track row is the top"
        );
        assert_eq!(
            scrollbar_scroll_for_row(rect, 15, 100),
            100,
            "last track row is the bottom"
        );
        // Concrete mid-track positions, rather than a mirror of the formula.
        assert_eq!(scrollbar_scroll_for_row(rect, 8, 100), 22, "row 8");
        assert_eq!(scrollbar_scroll_for_row(rect, 11, 100), 56, "row 11");
        let track: Vec<usize> = (6..=15)
            .map(|row| scrollbar_scroll_for_row(rect, row, 100))
            .collect();
        assert!(
            track.windows(2).all(|pair| pair[0] < pair[1]),
            "track rows scroll in order: {track:?}"
        );
        assert_eq!(
            scrollbar_scroll_for_row(rect, 0, 100),
            0,
            "above the strip clamps to the top"
        );
        assert_eq!(
            scrollbar_scroll_for_row(rect, 40, 100),
            100,
            "below the strip clamps to the bottom"
        );
        assert_eq!(
            scrollbar_scroll_for_row(rect, 8, 0),
            0,
            "with nothing to scroll the top stands"
        );
    }
}

/// Where the session name lands on the input pane's top padding row.
#[cfg(test)]
mod pad_row_name_tests {
    use super::{
        Rect,
        pad_row_name,
    };

    fn band_of(width: u16) -> Rect {
        Rect {
            x: 2,
            y: 7,
            width,
            height: 1,
        }
    }

    /// With no bits on the left the name owns the band and hangs off its right
    /// edge: its right edge is the band's, and the row is the top padding row.
    #[test]
    fn a_bare_name_sits_at_the_band_right_edge() {
        let band = band_of(36);
        let (rect, text) = pad_row_name(band, 0, "release checks").expect("the name fits");
        assert_eq!(text, "release checks");
        assert_eq!(rect.y, 7, "on the padding row");
        assert_eq!(rect.height, 1);
        assert_eq!(rect.width, 14);
        assert_eq!(
            rect.x + rect.width,
            band.x + band.width,
            "right edge flush with the band"
        );
        assert_eq!(rect.x, 24);
    }

    /// With bits on the left the name keeps its own width and stays right of
    /// them, with at least one blank column between the two.
    #[test]
    fn left_bits_keep_their_columns_and_the_name_takes_the_rest() {
        let band = band_of(36);
        let bits_w = 15; // as wide as "1 draft stashed"
        let (rect, text) = pad_row_name(band, bits_w, "release checks").expect("the name fits");
        assert_eq!(text, "release checks");
        assert_eq!(rect.x, 24, "still flush with the band's right edge");
        assert!(
            rect.x > band.x + bits_w as u16,
            "a blank column separates the bits from the name: {rect:?}"
        );
    }

    /// A narrow band shortens the name with `…` to the columns the bits leave
    /// it, never the bits: the name is cut to exactly the remaining budget and
    /// still ends at the band's right edge.
    #[test]
    fn a_narrow_band_truncates_the_name_to_what_the_bits_leave() {
        let band = band_of(20);
        let bits_w = 15; // 15 + 1 gap + 4 = 20
        let (rect, text) = pad_row_name(band, bits_w, "release checks").expect("4 columns left");
        assert_eq!(text, "rel…");
        assert_eq!(rect.width, 4);
        assert_eq!(rect.x, band.x + 16);
        assert_eq!(rect.x + rect.width, band.x + band.width);
    }

    /// The bits plus their blank column are the name's whole budget: at zero
    /// columns nothing is drawn, and one column buys just the ellipsis.
    #[test]
    fn a_name_with_no_columns_left_is_not_drawn() {
        let band = band_of(16);
        let bits_w = 15; // 15 + 1 gap fills the band
        assert_eq!(pad_row_name(band, bits_w, "release checks"), None);
        assert_eq!(
            pad_row_name(band_of(1), 1, "release checks"),
            None,
            "bits wider than the band leave nothing either"
        );
        let (rect, text) = pad_row_name(band_of(17), bits_w, "release checks").expect("one column");
        assert_eq!(text, "…");
        assert_eq!(rect.x, band.x + 16);
    }

    /// An unnamed — or blank-named — session draws nothing on the right.
    #[test]
    fn an_unnamed_session_draws_no_name() {
        assert_eq!(pad_row_name(band_of(36), 0, ""), None);
        assert_eq!(
            pad_row_name(band_of(36), 0, "   "),
            None,
            "blank is unnamed too"
        );
        assert_eq!(
            pad_row_name(band_of(36), 15, ""),
            None,
            "bits alone draw no name"
        );
    }

    /// A name wider than its columns is cut by display width, not char count:
    /// the ellipsis stays inside the band and a wide glyph costs two columns.
    #[test]
    fn a_long_name_is_truncated_to_the_band_by_display_width() {
        let band = band_of(10);
        let (rect, text) = pad_row_name(band, 0, "release-checks-and-more").expect("truncated");
        assert_eq!(text, "release-c…");
        assert_eq!(rect.x, band.x, "fills the band");
        assert_eq!(rect.width, 10);

        let (rect, text) = pad_row_name(band, 0, "セッション名テスト").expect("truncated");
        assert_eq!(text, "セッショ…", "four wide glyphs plus the ellipsis");
        assert_eq!(rect.width, 9);
        assert_eq!(rect.x, band.x + 1, "still right-aligned in the band");
    }
}
