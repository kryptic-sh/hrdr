use super::*;

#[cfg(test)]
mod block_tests {
    use super::*;
    use crate::ui::tests::text;

    /// The tool header always leads with a status mark that reflects the call's
    /// state: running (a SPINNER frame), succeeded, or failed.
    #[test]
    fn tool_header_mark_tracks_call_status() {
        let t = Theme::default();
        let head = |ok, done| {
            let lines = tool_lines(
                &t,
                true,
                "ls",
                r#"{"path":"src"}"#,
                "",
                ToolState {
                    ok,
                    done,
                    frame: "⠋",
                    detail_open: false,
                },
                80,
            );
            text(&lines[0])
        };
        assert!(
            head(false, false).starts_with('⠋'),
            "running with SPINNER frame"
        );
        assert!(head(true, true).starts_with('✓'), "succeeded");
        assert!(head(false, true).starts_with('✗'), "failed");
        // The headline follows the tool name on the same row.
        assert!(head(true, true).contains("ls src"));
    }

    #[test]
    fn edit_backlog_headline_uses_the_requested_path_style() {
        let t = Theme::default();
        for style in [true, false] {
            let lines = tool_lines(
                &t,
                style,
                "edit",
                r#"{"path":"docs/backlog.md"}"#,
                "",
                ToolState {
                    ok: true,
                    done: true,
                    frame: "",
                    detail_open: false,
                },
                80,
            );
            let expected = if cfg!(windows) && !style {
                r"✓ edit docs\backlog.md"
            } else {
                "✓ edit docs/backlog.md"
            };
            assert_eq!(text(&lines[0]), expected);
        }
    }

    /// A failed call's output is the error's text and wears the readable error
    /// colour, whatever body its tool would draw on success.
    #[test]
    fn a_failed_calls_output_wears_the_error_text_colour() {
        let t = Theme::load(Some("nord"), hrdr_app::ColorDepth::TrueColor);
        assert_ne!(t.error_text, t.error, "nord raises its red for text");
        for (name, args) in [
            ("write", r#"{"path":"a.txt","content":"body"}"#),
            ("shell", r#"{"command":"false"}"#),
            ("edit", r#"{"path":"a.txt"}"#),
        ] {
            let lines = tool_lines(
                &t,
                true,
                name,
                args,
                "Error: it broke",
                ToolState {
                    ok: false,
                    done: true,
                    frame: "",
                    detail_open: false,
                },
                80,
            );
            let output = lines
                .iter()
                .find(|line| text(line) == "Error: it broke")
                .unwrap_or_else(|| panic!("{name}: the output renders"));
            for span in &output.spans {
                assert_eq!(span.style.fg, Some(t.error_text), "{name}");
            }
        }
    }

    /// Ratatui measures a `\t` as one cell and draws nothing, so tab-indented
    /// text clumps against the margin. Every path that turns raw bytes into a
    /// block-body span must expand tabs first.
    ///
    /// Regression: only `text_lines` did, so a `read` of a tab-indented file,
    /// a `!command`'s output, and a diff all still clumped — the paths that
    /// carry the most tab-indented text of any in the app.
    #[test]
    fn every_body_path_expands_tabs() {
        let t = Theme::default();
        let indented = "fn main() {\n\tlet x = 1;\n}";

        // A finished tool result (a `read`, a shell run, a diff).
        let result = tool_lines(
            &t,
            true,
            "read",
            r#"{"path":"a.rs"}"#,
            indented,
            ToolState {
                ok: true,
                done: true,
                frame: "⠋",
                detail_open: false,
            },
            80,
        );
        let body = result.iter().map(text).collect::<Vec<_>>().join("\n");
        assert!(body.contains("    let x = 1;"), "result lines: {body}");
        assert!(!body.contains('\t'), "no raw tab survives: {body}");

        // A shell block's command rows.
        let shell = tool_lines(
            &t,
            true,
            "shell",
            "{\"command\":\"if true; then\\n\\techo hi\\nfi\"}",
            "",
            ToolState {
                ok: true,
                done: true,
                frame: "⠋",
                detail_open: false,
            },
            80,
        );
        let body = shell.iter().map(text).collect::<Vec<_>>().join("\n");
        assert!(body.contains("    echo hi"), "shell command rows: {body}");

        // A still-running call, whose live tail is a different loop.
        let live = tool_lines(
            &t,
            true,
            "shell",
            r#"{"command":"x"}"#,
            indented,
            ToolState {
                ok: false,
                done: false,
                frame: "⠋",
                detail_open: false,
            },
            80,
        );
        let body = live.iter().map(text).collect::<Vec<_>>().join("\n");
        assert!(body.contains("    let x = 1;"), "live tail: {body}");

        // A `write` body, which is syntax-highlighted rather than plain.
        let code = highlight_lines("rs", indented, Color::Reset);
        let body = code.iter().map(text).collect::<Vec<_>>().join("\n");
        assert!(body.contains("    let x = 1;"), "highlighted code: {body}");
        assert!(!body.contains('\t'), "no raw tab survives: {body}");
    }

    /// Shell calls render the command verbatim on its own rows, with the
    /// command's output below it. No `$ ` prompt — the block's header says
    /// `shell` already.
    #[test]
    fn shell_tool_shows_the_command_then_its_output() {
        let t = Theme::default();
        let lines = tool_lines(
            &t,
            true,
            "shell",
            r#"{"command":"ls\nwc -l"}"#,
            "a.rs\nb.rs",
            ToolState {
                ok: true,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        );
        let rows: Vec<String> = lines.iter().map(text).collect();
        assert_eq!(rows[0].trim(), "✓ shell", "no args preview on the header");
        assert_eq!(rows[1], "ls", "the command, verbatim");
        assert_eq!(rows[2], "wc -l", "its continuation lines too");
        assert_eq!(rows[3], "a.rs");
        assert_eq!(rows[4], "b.rs");
    }

    /// A shell description replaces the command on the header and folds the
    /// command behind the call until the call's detail is opened; the existing
    /// no-description test pins the always-visible command as before.
    #[test]
    fn shell_tool_shows_its_description_on_the_header_and_folds_the_command() {
        let t = Theme::default();
        let render = |detail_open: bool| -> Vec<String> {
            tool_lines(
                &t,
                true,
                "shell",
                r#"{"command":"ls\nwc -l","description":"Count files"}"#,
                "a.rs",
                ToolState {
                    ok: true,
                    done: true,
                    frame: "",
                    detail_open,
                },
                80,
            )
            .iter()
            .map(text)
            .collect()
        };
        let folded = render(false);
        assert_eq!(folded[0].trim(), "✓ shell Count files");
        assert_eq!(folded[1], "a.rs", "command hidden until opened: {folded:?}");
        assert_eq!(folded.len(), 2, "no command rows while folded: {folded:?}");
        let opened = render(true);
        assert_eq!(opened[0].trim(), "✓ shell Count files");
        assert_eq!(opened[1], "ls");
        assert_eq!(opened[2], "wc -l");
        assert_eq!(opened[3], "a.rs");
    }

    /// A `write` shows the file name and the contents it wrote — not the unified
    /// diff the tool returns, which would repeat them.
    #[test]
    fn write_tool_shows_the_path_and_the_file_contents() {
        let t = Theme::default();
        let args = r#"{"path":"a.rs","content":"fn main() {}\n"}"#;
        let diff_result = "--- a/a.rs\n+++ b/a.rs\n+fn main() {}";
        let rows: Vec<String> = tool_lines(
            &t,
            true,
            "write",
            args,
            diff_result,
            ToolState {
                ok: true,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        )
        .iter()
        .map(text)
        .collect();
        assert!(rows[0].contains("write a.rs"));
        // Contents render raw: no gutter, no width fill, no language bar. The
        // block's own padding is the only indent the reader sees.
        assert_eq!(rows[1], "fn main() {}", "raw contents: {rows:?}");
        assert!(
            !rows.iter().any(|r| r.trim() == "rs"),
            "no language tag bar: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.contains("+++ b/a.rs")),
            "the result diff is not repeated: {rows:?}"
        );
    }

    /// Indented file contents keep their own indentation exactly — the renderer
    /// must not add to it, or every written file reads as over-indented.
    #[test]
    fn write_tool_preserves_the_files_own_indentation() {
        let t = Theme::default();
        let args = r#"{"path":"a.rs","content":"fn main() {\n    let x = 1;\n}"}"#;
        let rows: Vec<String> = tool_lines(
            &t,
            true,
            "write",
            args,
            "",
            ToolState {
                ok: true,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        )
        .iter()
        .map(text)
        .collect();
        assert_eq!(rows[1], "fn main() {");
        assert_eq!(rows[2], "    let x = 1;", "4 spaces, not 5 or 6");
        assert_eq!(rows[3], "}");
    }

    /// `agent` (and any MCP tool) renders its args as aligned `key  value` rows
    /// under the tool's name — the header carries no JSON.
    ///
    /// Regression: the header line was `✓ agent {"agent": "explorer", …}`.
    #[test]
    fn a_task_call_shows_aligned_detail_rows_under_its_name() {
        let t = Theme::default();
        let args = r#"{"agent":"explorer","description":"Explore hrdr-editor","prompt":"line one\nline two"}"#;
        let rows: Vec<String> = tool_lines(
            &t,
            true,
            "agent",
            args,
            "",
            ToolState {
                ok: true,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        )
        .iter()
        .map(text)
        .collect();

        assert_eq!(rows[0], "✓ agent", "no args on the header line");
        // Keys padded to the widest ("description"), values aligned after it.
        assert_eq!(rows[1], "agent        explorer");
        assert_eq!(rows[2], "description  Explore hrdr-editor");
        assert_eq!(rows[3], "prompt       line one line two", "one row per arg");
        assert_eq!(rows.len(), 4);
    }

    /// An `agent` call's long prompt renders in full — a tool call is either its
    /// group's summary or fully expanded, never a clipped preview.
    #[test]
    fn a_long_detail_value_renders_in_full() {
        let t = Theme::default();
        let prompt = "x".repeat(150);
        let args = format!(r#"{{"prompt":"{prompt}"}}"#);

        let rows: Vec<String> = tool_lines(
            &t,
            true,
            "agent",
            &args,
            "",
            ToolState {
                ok: true,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        )
        .iter()
        .map(text)
        .collect();
        assert!(
            rows.iter().any(|r| r.contains(&prompt)),
            "the value row is whole: {rows:?}"
        );
    }

    /// A failed `write` still surfaces the error the tool returned.
    #[test]
    fn failed_write_shows_the_error_result() {
        let t = Theme::default();
        let args = r#"{"path":"a.rs","content":"x"}"#;
        let rows: Vec<String> = tool_lines(
            &t,
            true,
            "write",
            args,
            "Error: denied",
            ToolState {
                ok: false,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        )
        .iter()
        .map(text)
        .collect();
        assert!(rows.iter().any(|r| r.contains("Error: denied")), "{rows:?}");
    }

    /// `edit` colors its result as a unified diff: additions in success green,
    /// deletions in error red. Nord, where the readable error text differs
    /// from the mark's error colour — Tokyo Night's two are one colour.
    #[test]
    fn edit_tool_colors_the_patch() {
        let t = Theme::load(Some("nord"), hrdr_app::ColorDepth::TrueColor);
        assert_ne!(
            t.error_text, t.error,
            "nord's error text is raised off the error colour"
        );
        let args = r#"{"path":"a.rs","old_string":"a","new_string":"b"}"#;
        let lines = tool_lines(
            &t,
            true,
            "edit",
            args,
            "@@ -1 +1 @@\n-a\n+b",
            ToolState {
                ok: true,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        );
        assert!(text(&lines[0]).contains("edit a.rs"));
        let color = |i: usize| lines[i].spans[0].style.fg;
        assert_eq!(color(2), Some(t.error_text), "deletion is red");
        assert_eq!(color(3), Some(t.success), "addition is green");
    }

    /// `replace` gets the same always-full treatment as `edit`: its patch
    /// renders even while the block is collapsed, colored as a unified diff.
    #[test]
    fn replace_tool_renders_its_patch_while_collapsed() {
        let t = Theme::load(Some("nord"), hrdr_app::ColorDepth::TrueColor);
        assert_ne!(
            t.error_text, t.error,
            "nord's error text is raised off the error colour"
        );
        let lines = tool_lines(
            &t,
            true,
            "replace",
            r#"{"pattern":"a","replace":"b"}"#,
            "@@ -1 +1 @@\n-a\n+b",
            ToolState {
                ok: true,
                done: true,
                frame: "",
                detail_open: false,
            },
            80,
        );
        let rows: Vec<String> = lines.iter().map(text).collect();
        assert!(rows.len() > 1, "not collapsed to one line: {rows:?}");
        assert!(rows[0].contains("replace"), "the name leads: {rows:?}");
        assert_eq!(rows[2], "-a", "the deletion is shown: {rows:?}");
        assert_eq!(
            lines[2].spans[0].style.fg,
            Some(t.error_text),
            "deletion red"
        );
        assert_eq!(
            lines[3].spans[0].style.fg,
            Some(t.success),
            "addition green"
        );
    }

    /// The `+++`/`---` file headers carry the file's own side: green for the
    /// new file, red for the old — no longer both dim. And the edit summary's
    /// `+N/-N` pair splits so the two counts read at a glance.
    #[test]
    fn diff_headers_and_summary_are_colored_by_side() {
        let t = Theme::load(Some("nord"), hrdr_app::ColorDepth::TrueColor);
        assert_ne!(
            t.error_text, t.error,
            "nord's error text is raised off the error colour"
        );
        assert_eq!(
            diff_line_color("--- a/x.rs", &t),
            t.error_text,
            "old file red"
        );
        assert_eq!(
            diff_line_color("+++ b/x.rs", &t),
            t.success,
            "new file green"
        );
        assert_eq!(diff_line_color(" context", &t), t.muted, "context is muted");

        let spans = split_add_remove(
            "edit applied: +131/-0 lines across 1 hunks",
            t.muted,
            &t,
            Color::Reset,
        );
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "edit applied: +131/-0 lines across 1 hunks");
        assert_eq!(
            spans[0].style.fg,
            Some(t.muted),
            "the lead is the line color"
        );
        assert_eq!(spans[1].style.fg, Some(t.success), "+131 is green");
        assert_eq!(
            spans[2].style.fg,
            Some(t.muted),
            "the slash is the line color"
        );
        assert_eq!(spans[3].style.fg, Some(t.error_text), "-0 is red");

        // A hunk header's `-1,2 +3,4` has no slash between counts: whole line.
        let hunk = split_add_remove("@@ -1,2 +3,4 @@", t.user, &t, Color::Reset);
        assert_eq!(hunk.len(), 1, "no split: {hunk:?}");
        assert_eq!(hunk[0].style.fg, Some(t.user));
    }

    /// The `[lsp]` diagnostics block of an edit result renders in the error
    /// color — header and indented rows — and ends where the diff resumes.
    #[test]
    fn lsp_diagnostics_block_renders_in_error_color() {
        let t = Theme::load(Some("nord"), hrdr_app::ColorDepth::TrueColor);
        assert_ne!(
            t.error_text, t.error,
            "nord's error text is raised off the error colour"
        );
        let result = concat!(
            "Replaced 1 occurrence(s) in a.rs\n",
            "[lsp] 1 error in a.rs:\n",
            "  a.rs:3:5 expected &mut [u8], found &mut [u8; 32]\n",
            "--- a/a.rs\n",
            "+++ b/a.rs\n",
        );
        let mut in_lsp = false;
        let lines: Vec<Vec<Span>> = result
            .lines()
            .map(|l| diff_line_spans(l, &t, Color::Reset, &mut in_lsp))
            .collect();
        let fg = |i: usize| lines[i][0].style.fg;
        assert_eq!(fg(0), Some(t.muted), "the replaced line is muted");
        assert_eq!(
            fg(1),
            Some(t.error_text),
            "the [lsp] header is error-colored"
        );
        assert_eq!(fg(2), Some(t.error_text), "a diagnostic row is too");
        assert_eq!(fg(3), Some(t.error_text), "the --- header resumes red");
        assert_eq!(fg(4), Some(t.success), "the +++ header is green");
        assert_eq!(lines[4].len(), 1, "the resumed diff is not lsp-colored");
    }

    /// A running tool shows the live tail of its output, flagged as such.
    #[test]
    fn running_tool_shows_the_live_tail() {
        let t = Theme::default();
        let result: String = (0..TOOL_RESULT_PREVIEW_MAX_ROWS + 2)
            .map(|i| format!("line {i}\n"))
            .collect();
        let rows: Vec<String> = tool_lines(
            &t,
            true,
            "bash",
            r#"{"command":"x"}"#,
            &result,
            ToolState {
                ok: false,
                done: false,
                frame: "⠋",
                detail_open: false,
            },
            80,
        )
        .iter()
        .map(text)
        .collect();
        // 10 result lines, 8 shown live: the 2 oldest are summarized instead.
        assert!(rows[2].contains("live · 2 earlier line(s)"), "{rows:?}");
        assert_eq!(rows[3], "line 2", "{rows:?}");
        assert_eq!(rows.last().unwrap(), "line 9", "newest is last: {rows:?}");
    }

    /// The display rows a running `bash` call's block occupies at a terminal
    /// `width` columns wide, laid out the way the transcript lays it out.
    fn running_block_rows(result: &str, width: usize) -> Vec<String> {
        let t = Theme::default();
        let body = tool_lines(
            &t,
            true,
            "bash",
            r#"{"command":"x"}"#,
            result,
            ToolState {
                ok: false,
                done: false,
                frame: "⠋",
                detail_open: false,
            },
            inner_width(width) as usize,
        );
        render_block(body, width, Color::Reset, None)
            .iter()
            .map(text)
            .collect()
    }

    /// Output lines of varying length, some of which wrap at a narrow width.
    fn ragged_output(lines: usize) -> Vec<String> {
        (0..lines)
            .map(|i| format!("line {i} {}", "word ".repeat(i * 7 % 13)))
            .collect()
    }

    /// While output streams, the live tail never changes the block's height on
    /// a narrow terminal, however the newest lines happen to wrap.
    ///
    /// Regression: the tail kept a fixed count of *logical* lines, so a long
    /// line arriving or leaving the tail grew or shrank the wrapped block by a
    /// row or two and jiggled everything below it.
    #[test]
    fn a_running_tail_keeps_its_height_as_wrapping_lines_arrive() {
        let output = ragged_output(40);
        let heights: Vec<usize> = (TOOL_RESULT_PREVIEW_MAX_ROWS * 2..output.len())
            .map(|n| running_block_rows(&output[..n].join("\n"), 30).len())
            .collect();
        assert!(
            heights.windows(2).all(|pair| pair[0] == pair[1]),
            "the block height is constant: {heights:?}"
        );
    }

    /// The row budget is in display rows, so a wider terminal — where fewer
    /// lines wrap — shows more of the tail's lines in the same height.
    #[test]
    fn a_wider_terminal_shows_more_tail_lines_in_the_same_rows() {
        let output: Vec<String> = (0..20)
            .map(|i| format!("line {i:02} {}", "x".repeat(40)))
            .collect();
        let output = output.join("\n");
        let shown = |rows: &[String]| {
            (0..20)
                .filter(|i| rows.iter().any(|row| row.contains(&format!("line {i:02}"))))
                .count()
        };
        let (narrow, wide) = (
            running_block_rows(&output, 30),
            running_block_rows(&output, 120),
        );
        assert_eq!(narrow.len(), wide.len(), "same height: {narrow:?} {wide:?}");
        assert!(
            shown(&wide) > shown(&narrow),
            "more lines fit when wide: {narrow:?} {wide:?}"
        );
        assert_eq!(shown(&wide), TOOL_RESULT_PREVIEW_MAX_ROWS, "{wide:?}");
    }

    /// One line far longer than the budget is cut from the top: the tail shows
    /// its newest rows, ending with the line's end, under the live marker.
    #[test]
    fn a_single_long_running_line_is_clipped_to_the_budget_from_the_top() {
        let output = format!("{}END", "y".repeat(1000));
        let rows = running_block_rows(&output, 30);
        // Pad row, header, command row, marker, the tail rows, pad row.
        assert_eq!(rows.len(), 4 + TOOL_RESULT_PREVIEW_MAX_ROWS + 1, "{rows:?}");
        // The marker is cut to its one row at this width.
        assert!(rows[3].contains("live · 1 earlier"), "{rows:?}");
        let tail: String = rows[4..rows.len() - 1]
            .iter()
            .map(|row| row.trim())
            .collect();
        assert!(
            tail.ends_with("END") && output.ends_with(&tail),
            "the newest rows of the line, in order: {rows:?}"
        );
    }
}
