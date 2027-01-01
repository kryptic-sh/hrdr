use super::*;

/// Test 5 — render-cache equivalence and invalidation.
///
/// `draw_chunks()` cannot be called in unit tests (requires a live `App` and a
/// ratatui `Frame`), so `test_transcript_chunks!` lines its chunks up through
/// `materialize_transcript` and `queued_chunks`, and these tests exercise the
/// pure building blocks those are made of: `entry_content_hash`, `cached_body`,
/// and `cached_block`. Each test targets a distinct failure mode:
///
/// * **wrong-content-served**: a warm cache hit returns different bytes than
///   the closure that originally populated it (caught by `cached_body_warm_hit_equals_cold_render`).
/// * **cross-entry contamination**: two entries share a cache slot and entry B's
///   render is served for entry A (caught by
///   `cached_body_different_entries_do_not_collide`).
/// * **stale rows after an edit**: an entry's content changes but its slot still
///   holds the old render (caught by `a_changed_key_replaces_the_slot`).
/// * **stale chrome**: the *body* is unchanged but the rows around it are not —
///   a timestamp ticked over, a following turn lent the block its `#N` label — and
///   the block is served with the old chrome (caught by
///   `cached_block_keys_on_the_chrome_around_the_body`).
#[cfg(test)]
mod cache_tests {
    use super::{
        BLOCK_CACHE,
        BODY_CACHE,
        BlockChrome,
        BlockKind,
        BlockRole,
        BodySource,
        Chunk,
        ChunkRows,
        DynamicBody,
        DynamicFrame,
        FinalizedBlock,
        Lent,
        Neighbours,
        PendingBlock,
        Rc,
        SPINNER,
        SPINNER_FRAME_MS,
        TranscriptAssembly,
        VerticalPad,
        assembly_entry_visits,
        block_cache_ptr,
        block_clones,
        cached_assembly,
        cached_block,
        cached_body,
        chrome_key,
        clear_transcript_cache,
        entry_content_hash,
        flush,
        materialize_transcript,
        queued_chunks,
        reset_assembly_entry_visits,
        reset_block_clones,
        summary_block_slot,
        summary_body_slot,
    };

    use super::super::panels::Above;
    use crate::app::{
        App,
        Entry,
        EntryKind,
        LayoutStyle,
    };
    use crate::ui::tool_render::{
        reset_tool_lines_renders,
        tool_lines_renders,
    };

    use hrdr_agent::AgentConfig;
    use ratatui::text::{
        Line,
        Span,
    };

    macro_rules! test_transcript_chunks {
        ($app:expr, $width:expr) => {{
            let app = $app;
            let queued = app.panes.active_pane().pending.clone();
            let assembly = cached_assembly(app, $width, !queued.is_empty());
            let (mut chunks, msg_at, panel_above) = materialize_transcript(&assembly, app, $width);
            // The queued prompts the frame draws below the transcript, with no
            // working status row above them (the assembly tests never run a
            // turn).
            chunks.extend(queued_chunks(app, $width, &queued, Above::Nothing));
            (chunks, msg_at, panel_above)
        }};
    }

    fn test_app() -> (tempfile::TempDir, App) {
        let tmp = tempfile::tempdir().expect("temporary cwd");
        let app = App::new(
            AgentConfig {
                base_url: "http://127.0.0.1:1/v1".to_string(),
                model: "local://test-model".parse().expect("test model"),
                cwd: tmp.path().to_path_buf(),
                sandbox: hrdr_tools::SandboxMode::None,
                ..Default::default()
            },
            hrdr_app::UiConfig {
                auto_resume: false,
                ..Default::default()
            },
            "logo",
        )
        .expect("test app");
        (tmp, app)
    }

    type ChunkSnapshot = (
        Vec<String>,
        usize,
        Option<super::ChunkTarget>,
        Vec<(usize, super::RowHit)>,
    );

    fn chunk_snapshot(chunks: Vec<Chunk<'_>>) -> Vec<ChunkSnapshot> {
        chunks
            .into_iter()
            .map(|chunk| {
                (
                    chunk.rows.rows().iter().map(ToString::to_string).collect(),
                    chunk.rows.height(),
                    chunk.hit_target,
                    chunk.row_hits,
                )
            })
            .collect()
    }

    /// A backend that numbers tool-call ids per request (llama.cpp's `call_0`,
    /// …) reuses them every turn. Expanding one turn's group opens that group,
    /// not every later group that happens to reuse its id.
    #[test]
    fn expanding_a_group_does_not_open_a_later_group_reusing_its_call_id() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        let call = |command: &str| {
            Entry::now(EntryKind::Tool {
                id: "call_0".into(),
                name: "shell".into(),
                args: serde_json::json!({ "command": command }).to_string(),
                result: "done".into(),
                ok: true,
                done: true,
            })
        };
        let first = call("echo FIRST_TURN");
        let opened = first.id();
        app.transcript_mut().push(first);
        app.transcript_mut().push(Entry::user("next turn"));
        app.transcript_mut().push(call("echo SECOND_TURN"));
        app.active_tool_groups_mut().insert(opened);

        let (chunks, _, _) = test_transcript_chunks!(&mut app, 80);
        let screen = format!("{:?}", chunk_snapshot(chunks));
        assert!(
            screen.contains("FIRST_TURN"),
            "the opened group shows its call: {screen}"
        );
        assert!(
            !screen.contains("SECOND_TURN"),
            "the later group stays folded: {screen}"
        );
    }

    #[test]
    fn interleaved_apps_do_not_share_transcript_assemblies() {
        clear_transcript_cache();
        let (_tmp_a, mut app_a) = test_app();
        let (_tmp_b, mut app_b) = test_app();
        app_b.dir.clone_from(&app_a.dir);
        app_a.transcript_mut().clear();
        app_b.transcript_mut().clear();
        app_a.transcript_mut().push(Entry::assistant("only app A"));
        app_b.transcript_mut().push(Entry::assistant("only app B"));

        let (chunks, _, _) = test_transcript_chunks!(&mut app_a, 80);
        let first = chunk_snapshot(chunks);
        let (chunks, _, _) = test_transcript_chunks!(&mut app_b, 80);
        let second = chunk_snapshot(chunks);
        let first_text = format!("{first:?}");
        let second_text = format!("{second:?}");
        assert!(first_text.contains("only app A"));
        assert!(second_text.contains("only app B"));
        assert!(!second_text.contains("only app A"));
    }

    #[test]
    fn unchanged_assembly_skips_entry_scan_and_preserves_chunks() {
        const ENTRY_COUNT: usize = 12;
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        for index in 0..ENTRY_COUNT {
            app.transcript_mut()
                .push(Entry::assistant(format!("static entry {index}")));
        }

        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(assembly_entry_visits(), ENTRY_COUNT);
        let first = (chunk_snapshot(chunks), msg_at, panel_above);

        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        let second = (chunk_snapshot(chunks), msg_at, panel_above);
        assert_eq!(
            assembly_entry_visits(),
            0,
            "unchanged frame must not scan transcript entries"
        );
        assert_eq!(second, first);
    }

    /// The materialise walk reads every assembled block on every frame, but a
    /// block it lays out from the cache is borrowed, not copied: the rows come
    /// back as an `Rc`. Only a block whose rows the frame has to rebuild on
    /// demand (the animated header, an open thought) owns a copy.
    #[test]
    fn an_unchanged_frame_clones_no_assembled_block() {
        for with_section in [false, true] {
            clear_transcript_cache();
            let (_tmp, mut app) = test_app();
            app.transcript_mut().clear();
            for index in 0..10 {
                app.transcript_mut()
                    .push(Entry::user(format!("prompt {index}")));
                app.transcript_mut()
                    .push(Entry::assistant(format!("reply {index}")));
                if with_section {
                    app.transcript_mut().push(Entry::now(EntryKind::Reasoning {
                        text: format!("thinking about {index}"),
                        took_ms: Some(250),
                    }));
                    app.transcript_mut().push(Entry::now(EntryKind::Tool {
                        id: format!("call_{index}"),
                        name: "shell".to_string(),
                        args: serde_json::json!({ "command": "cargo test" }).to_string(),
                        result: "ok".to_string(),
                        ok: true,
                        done: true,
                    }));
                }
            }
            let _ = test_transcript_chunks!(&mut app, 80);

            reset_block_clones();
            let _ = test_transcript_chunks!(&mut app, 80);
            assert_eq!(
                block_clones(),
                0,
                "an unchanged frame must not copy the assembled blocks (section: {with_section})"
            );
        }
    }

    /// A section's summary line is cached like every other block. Nothing on
    /// it moves between frames, so an unchanged frame reuses both the body and
    /// the laid-out rows; it used to be the one dynamic block, rebuilding its
    /// rows and a fresh boxed lazy builder on every frame.
    #[test]
    fn an_unchanged_frame_reuses_the_section_summary_rows() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::user("run the tests"));
        app.transcript_mut().push(Entry::now(EntryKind::Reasoning {
            text: "running the tests first".to_string(),
            took_ms: Some(250),
        }));
        app.transcript_mut().push(Entry::now(EntryKind::Tool {
            id: "call_1".to_string(),
            name: "shell".to_string(),
            args: serde_json::json!({ "command": "cargo test" }).to_string(),
            result: "ok".to_string(),
            ok: true,
            done: true,
        }));
        let head = 1;
        let cache_id = app.render_cache_id;

        let (chunks, _, _) = test_transcript_chunks!(&mut app, 80);
        assert!(
            chunks
                .iter()
                .any(|c| matches!(c.hit_target, Some(super::ChunkTarget::SectionSummary(_)))),
            "the section renders its summary block"
        );
        drop(chunks);
        assert!(
            BODY_CACHE.with(|c| c
                .borrow()
                .contains_key(&(cache_id, summary_body_slot(head)))),
            "the summary's body is cached under its own slot"
        );
        let first = block_cache_ptr(cache_id, summary_block_slot(head));
        assert!(
            first.is_some(),
            "the summary's block is laid out once, into its own block-cache slot"
        );

        let _ = test_transcript_chunks!(&mut app, 80);
        assert_eq!(
            block_cache_ptr(cache_id, summary_block_slot(head)),
            first,
            "an idle frame hands back the same summary rows"
        );
    }

    /// A section's summary line and the block of its head member are both keyed
    /// by the section head's transcript index, and they are two different
    /// blocks: without a slot of its own the summary's rows would share the head
    /// member's and the two would evict each other every frame. Three states put
    /// both on that index: a listed section with the head member's body open, a
    /// `/verbose` section, and a thought `/thinking` holds open beside a tool
    /// member.
    #[test]
    fn a_section_summary_and_its_head_member_keep_their_own_cache_slots() {
        for state in ["listed", "verbose", "thinking"] {
            clear_transcript_cache();
            let (_tmp, mut app) = test_app();
            app.transcript_mut().clear();
            app.transcript_mut().push(Entry::user("go"));
            if state == "thinking" {
                app.transcript_mut().push(Entry::now(EntryKind::Reasoning {
                    text: "first thought".to_string(),
                    took_ms: Some(1_500),
                }));
            }
            app.transcript_mut().push(Entry::now(EntryKind::Tool {
                id: "call_1".to_string(),
                name: "shell".to_string(),
                args: serde_json::json!({ "command": "ls" }).to_string(),
                result: "RESULT-SHELL".to_string(),
                ok: true,
                done: true,
            }));
            let head = 1;
            let head_id = app.transcript()[head].id();
            match state {
                "listed" => {
                    // List the section and open the head member's body under
                    // its row.
                    app.open_entries.insert(head_id);
                    app.active_tool_groups_mut().insert(head_id);
                }
                "verbose" => app.verbose = true,
                _ => app.thinking = true,
            }
            app.invalidate_transcript_view();
            let cache_id = app.render_cache_id;

            let _ = test_transcript_chunks!(&mut app, 100);
            let summary = block_cache_ptr(cache_id, summary_block_slot(head));
            let member = block_cache_ptr(cache_id, head);
            assert!(
                summary.is_some(),
                "the summary's rows are cached under their own slot ({state})"
            );
            assert!(
                member.is_some(),
                "the head member's rows are cached under the entry's slot ({state})"
            );
            assert_ne!(
                summary, member,
                "the two blocks never share one slot ({state})"
            );

            let _ = test_transcript_chunks!(&mut app, 100);
            assert_eq!(
                block_cache_ptr(cache_id, summary_block_slot(head)),
                summary,
                "an idle frame reuses the summary's rows ({state})"
            );
            assert_eq!(
                block_cache_ptr(cache_id, head),
                member,
                "an idle frame reuses the head member's rows ({state})"
            );
        }
    }

    #[test]
    fn cached_assembly_shares_allocation_on_unchanged_frames() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::assistant("static entry"));

        reset_assembly_entry_visits();
        let first = cached_assembly(&mut app, 80, false);
        assert_eq!(assembly_entry_visits(), 1);
        reset_assembly_entry_visits();
        let second = cached_assembly(&mut app, 80, false);
        assert!(Rc::ptr_eq(&first, &second));
        assert_eq!(assembly_entry_visits(), 0);
    }

    #[test]
    fn tail_append_rebuilds_only_the_predecessor_and_tail() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        for index in 0..12 {
            app.transcript_mut()
                .push(Entry::assistant(format!("static entry {index}")));
        }
        let _ = test_transcript_chunks!(&mut app, 80);

        app.panes
            .main_mut()
            .append_transcript(Entry::assistant("tail append"));
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        let warm = (chunk_snapshot(chunks), msg_at, panel_above);
        assert_eq!(assembly_entry_visits(), 2);

        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(warm, (chunk_snapshot(chunks), msg_at, panel_above));
    }

    #[test]
    fn tail_streaming_mutation_rebuilds_only_the_predecessor_and_tail() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        for index in 0..12 {
            app.transcript_mut()
                .push(Entry::assistant(format!("static entry {index}")));
        }
        let _ = test_transcript_chunks!(&mut app, 80);

        app.panes.main_mut().apply(&hrdr_agent::StampedEvent::from(
            hrdr_agent::AgentEvent::Text(" coalesced".to_string()),
        ));
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        let warm = (chunk_snapshot(chunks), msg_at, panel_above);
        assert_eq!(assembly_entry_visits(), 2);

        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(warm, (chunk_snapshot(chunks), msg_at, panel_above));
    }

    #[test]
    fn group_tail_growth_rebuilds_from_the_predecessor() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        let tool = |id: &str| {
            Entry::now(EntryKind::Tool {
                id: id.to_string(),
                name: "shell".to_string(),
                args: "{}".to_string(),
                result: "done".to_string(),
                ok: true,
                done: true,
            })
        };
        app.transcript_mut().clear();
        for index in 0..9 {
            app.transcript_mut()
                .push(Entry::assistant(format!("static prefix {index}")));
        }
        app.transcript_mut().push(tool("first"));
        app.transcript_mut().push(Entry::assistant(""));
        let entry = app.active_tool_entry("first");
        app.active_tool_groups_mut().insert(entry);
        let _ = test_transcript_chunks!(&mut app, 80);

        app.panes.main_mut().append_transcript(tool("second"));
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        let warm = (chunk_snapshot(chunks), msg_at, panel_above);
        assert_eq!(assembly_entry_visits(), 4);

        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(warm, (chunk_snapshot(chunks), msg_at, panel_above));
    }

    #[test]
    fn appended_stats_rebuilds_only_the_predecessor_and_tail() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        for index in 0..12 {
            app.transcript_mut()
                .push(Entry::assistant(format!("static entry {index}")));
        }
        let _ = test_transcript_chunks!(&mut app, 80);

        app.panes
            .main_mut()
            .append_transcript(Entry::now(EntryKind::Stats("stats".to_string())));
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        let warm = (chunk_snapshot(chunks), msg_at, panel_above);
        assert_eq!(assembly_entry_visits(), 2);
        assert!(
            warm.0
                .last()
                .expect("predecessor block")
                .0
                .iter()
                .any(|row| row.contains("stats"))
        );

        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(warm, (chunk_snapshot(chunks), msg_at, panel_above));
    }

    #[test]
    fn appended_empty_assistant_rebuilds_only_the_predecessor_and_tail() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        for index in 0..12 {
            app.transcript_mut()
                .push(Entry::assistant(format!("static entry {index}")));
        }
        let _ = test_transcript_chunks!(&mut app, 80);

        app.panes.main_mut().append_transcript(Entry::assistant(""));
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        let warm = (chunk_snapshot(chunks), msg_at, panel_above);
        assert_eq!(assembly_entry_visits(), 2);
        assert_eq!(warm.1.len(), 13);

        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(warm, (chunk_snapshot(chunks), msg_at, panel_above));
    }

    #[test]
    fn header_state_changes_rebuild_assembly_and_height() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        let width = 24;
        let _ = test_transcript_chunks!(&mut app, width);

        app.dir = "/a/long/working/directory/that/wraps/the/session/header".to_string();
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, width);
        assert!(
            assembly_entry_visits() > 0,
            "cwd header change must rebuild assembly"
        );
        let warm = chunk_snapshot(chunks);
        assert_eq!(warm[0].1, warm[0].0.len());
        clear_transcript_cache();
        let (chunks, cold_msg_at, cold_panel_above) = test_transcript_chunks!(&mut app, width);
        assert_eq!(
            (warm, msg_at, panel_above),
            (chunk_snapshot(chunks), cold_msg_at, cold_panel_above)
        );

        let _ = test_transcript_chunks!(&mut app, width);
        app.set_active_model_ref("local://a-much-longer-model-name".parse().expect("model"));
        reset_assembly_entry_visits();
        let _ = test_transcript_chunks!(&mut app, width);
        assert!(
            assembly_entry_visits() > 0,
            "active pane model/provider header change must rebuild assembly"
        );

        let _ = test_transcript_chunks!(&mut app, width);
        app.panes.active_pane_mut().effort = Some("high".to_string());
        reset_assembly_entry_visits();
        let _ = test_transcript_chunks!(&mut app, width);
        assert!(
            assembly_entry_visits() > 0,
            "active pane effort header change must rebuild assembly"
        );
    }

    #[test]
    fn assembly_cache_rebuilds_for_transcript_width_queue_and_clear_changes() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.panes
            .main_mut()
            .append_transcript(Entry::assistant("first static entry"));
        let _ = test_transcript_chunks!(&mut app, 80);

        app.panes
            .main_mut()
            .append_transcript(Entry::assistant("tail append"));
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert!(
            assembly_entry_visits() > 0,
            "tail append must rebuild assembly"
        );
        let appended = (chunk_snapshot(chunks), msg_at, panel_above);
        assert!(
            appended
                .0
                .iter()
                .flat_map(|(rows, _, _, _)| rows)
                .any(|line| line.contains("tail append"))
        );
        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(appended, (chunk_snapshot(chunks), msg_at, panel_above));

        let _ = test_transcript_chunks!(&mut app, 80);
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 48);
        assert!(
            assembly_entry_visits() > 0,
            "width change must rebuild assembly"
        );
        let narrow = (chunk_snapshot(chunks), msg_at, panel_above);
        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 48);
        assert_eq!(narrow, (chunk_snapshot(chunks), msg_at, panel_above));

        let _ = test_transcript_chunks!(&mut app, 80);
        app.panes
            .main_mut()
            .pending
            .push(hrdr_agent::PendingMessage {
                text: "queued message".to_string(),
                origin: hrdr_agent::Origin::User,
            });
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert!(
            assembly_entry_visits() > 0,
            "queued transition must rebuild final chrome"
        );
        let queued = (chunk_snapshot(chunks), msg_at, panel_above);
        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(queued, (chunk_snapshot(chunks), msg_at, panel_above));

        let _ = test_transcript_chunks!(&mut app, 80);
        clear_transcript_cache();
        reset_assembly_entry_visits();
        let _ = test_transcript_chunks!(&mut app, 80);
        assert!(
            assembly_entry_visits() > 0,
            "global cache clear must rebuild assembly"
        );
    }

    #[test]
    fn assembly_cache_rebuilds_for_expansion_view_state() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::now(EntryKind::Tool {
            id: "tool-1".to_string(),
            name: "shell".to_string(),
            args: "{}".to_string(),
            result: "tool result".to_string(),
            ok: true,
            done: true,
        }));
        app.transcript_mut().push(Entry::now(EntryKind::Reasoning {
            text: "reasoning detail".to_string(),
            took_ms: Some(1),
        }));
        let reasoning_id = app.transcript_mut()[1].id();
        let _ = test_transcript_chunks!(&mut app, 80);

        let entry = app.active_tool_entry("tool-1");
        app.active_tool_groups_mut().insert(entry);
        app.invalidate_transcript_view();
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert!(
            assembly_entry_visits() > 0,
            "group expansion must rebuild assembly"
        );
        let group_open = (chunk_snapshot(chunks), msg_at, panel_above);
        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(group_open, (chunk_snapshot(chunks), msg_at, panel_above));

        app.open_entries.insert(reasoning_id);
        app.invalidate_transcript_view();
        reset_assembly_entry_visits();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert!(
            assembly_entry_visits() > 0,
            "reasoning expansion must rebuild assembly"
        );
        let reasoning_open = (chunk_snapshot(chunks), msg_at, panel_above);
        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(
            reasoning_open,
            (chunk_snapshot(chunks), msg_at, panel_above)
        );
    }

    #[test]
    fn assembly_preserves_leading_and_group_absorbed_message_positions() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::assistant(""));
        app.transcript_mut().push(Entry::assistant(""));

        let (chunks, msg_at, _) = test_transcript_chunks!(&mut app, 80);
        assert!(chunks.is_empty());
        assert_eq!(msg_at, vec![0, 0]);
        drop(chunks);

        app.transcript_mut().push(Entry::user("visible"));
        let (_, msg_at, _) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(msg_at, vec![0, 0, 0]);

        let tool = |id: &str| {
            Entry::now(EntryKind::Tool {
                id: id.to_string(),
                name: "shell".to_string(),
                args: "{}".to_string(),
                result: "done".to_string(),
                ok: true,
                done: true,
            })
        };
        app.transcript_mut().clear();
        app.transcript_mut().push(tool("first"));
        app.transcript_mut().push(Entry::assistant(""));
        app.transcript_mut().push(tool("second"));

        let (_, collapsed_msg_at, _) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(collapsed_msg_at, vec![0]);
        let entry = app.active_tool_entry("first");
        app.active_tool_groups_mut().insert(entry);
        app.invalidate_transcript_view();
        let (_, expanded_msg_at, _) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(expanded_msg_at, vec![0]);
    }

    #[test]
    fn queued_state_preserves_trailing_block_chrome_and_panel_background() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::user("visible"));

        let user_bg = BlockKind::User.bg(&app.theme);
        let (plain_chunks, _, plain_panel) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(plain_panel, Some(user_bg));
        let plain_len = plain_chunks.len();
        drop(plain_chunks);

        app.panes
            .main_mut()
            .pending
            .push(hrdr_agent::PendingMessage {
                text: "queued".to_string(),
                origin: hrdr_agent::Origin::User,
            });
        let (queued_chunks, _, queued_panel) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(queued_panel, Some(ratatui::style::Color::Reset));
        assert_eq!(
            queued_chunks.len(),
            plain_len + 3,
            "queued prompt adds the inter-block separator, prompt, and trailing separator"
        );
        drop(queued_chunks);

        app.transcript_mut().clear();
        let (_, _, empty_queued_panel) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(
            empty_queued_panel, None,
            "no block above the queued prompt to sit off: the prompt draws its own \
             pad rows, and nothing trailing above it gets a separator stacked on one"
        );
    }

    /// The queued prompt blocks take a separator above them only when the
    /// working status row leads them: that row has no bottom pad, where a
    /// transcript block above already leaves the blank row. Each prompt keeps
    /// its trailing separator in the comfy style; the compact style draws none.
    #[test]
    fn a_queued_prompt_takes_a_separator_below_the_working_row() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        let queued = [hrdr_agent::PendingMessage {
            text: "queued".to_string(),
            origin: hrdr_agent::Origin::User,
        }];

        let under_working = queued_chunks(&app, 80, &queued, Above::WorkingRow);
        assert_eq!(
            under_working.len(),
            3,
            "separator, prompt, trailing separator"
        );
        assert_eq!(
            under_working[0].rows.height(),
            1,
            "the separator above the prompt is a single row"
        );
        assert!(
            under_working[0]
                .rows
                .rows()
                .iter()
                .all(|line| line.to_string().trim().is_empty()),
            "and that row is blank"
        );

        let under_block = queued_chunks(
            &app,
            80,
            &queued,
            Above::Block(ratatui::style::Color::Reset),
        );
        assert_eq!(
            under_block.len(),
            2,
            "no separator above the prompt: the block above already left the blank row"
        );

        app.layout = LayoutStyle::Compact;
        let compact = queued_chunks(&app, 80, &queued, Above::WorkingRow);
        assert_eq!(compact.len(), 1, "the compact style draws no separator");
    }

    /// A pending user message keeps the prompt styling; every special delivery
    /// (peer, tool report, orchestrator instruction, harness note) takes the
    /// notice surface with a badge naming its provenance — never the
    /// user-prompt styling.
    #[test]
    fn pending_messages_render_by_origin_not_as_user_prompts() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        let user_bg = BlockKind::Queued.bg(&app.theme);
        let command_bg = BlockKind::Command.bg(&app.theme);
        let warn = app.theme.warn;
        assert_ne!(
            user_bg, command_bg,
            "the fixture must distinguish the user and notice surfaces"
        );

        let peer_identity = hrdr_agent::PeerIdentity {
            session_id: "peer-session".into(),
            session_name: "reviewer".into(),
            cwd: "repo".into(),
            agent: "reviewer".into(),
            machine: None,
            fingerprint: None,
            harness: None,
        };
        app.panes.main_mut().pending = vec![
            hrdr_agent::PendingMessage {
                text: "typed".into(),
                origin: hrdr_agent::Origin::User,
            },
            hrdr_agent::PendingMessage {
                text: "peer text".into(),
                origin: hrdr_agent::Origin::Peer(peer_identity, hrdr_agent::PeerKind::MainToMain),
            },
            hrdr_agent::PendingMessage {
                text: "tool text".into(),
                origin: hrdr_agent::Origin::Tool(7),
            },
            hrdr_agent::PendingMessage {
                text: "orchestrated".into(),
                origin: hrdr_agent::Origin::Orchestrator,
            },
            hrdr_agent::PendingMessage {
                text: "harness note".into(),
                origin: hrdr_agent::Origin::System,
            },
        ];

        let (chunks, _, _) = test_transcript_chunks!(&mut app, 80);
        assert_eq!(
            chunks.len(),
            10,
            "five pending blocks, each followed by its separator"
        );
        let block = |index: usize| {
            let rows = chunks[index].rows.rows();
            let first = rows[0].spans.first().expect("a padded row");
            let badge_spans: Vec<(String, Option<ratatui::style::Color>)> = rows
                .iter()
                .flat_map(|line| line.spans.iter())
                .filter(|span| span.content.trim().starts_with("Queued"))
                .map(|span| (span.content.to_string(), span.style.bg))
                .collect();
            (first.content.to_string(), first.style.bg, badge_spans)
        };

        // User input: prompt surface, prompt border bar and plain "Queued".
        let (bar, bg, badges) = block(0);
        assert_eq!(
            bar,
            crate::ui::BORDER_BAR,
            "the user block keeps its border"
        );
        assert_eq!(bg, Some(user_bg), "the user block keeps its prompt surface");
        assert_eq!(badges, vec![(" Queued ".to_string(), Some(warn))]);

        // Peer delivery: notice surface, no border, provenance badge.
        let (bar, bg, badges) = block(2);
        assert_ne!(
            bar,
            crate::ui::BORDER_BAR,
            "a special pending block has no prompt border"
        );
        assert_eq!(
            bg,
            Some(command_bg),
            "a peer block takes the notice surface, not the user prompt's"
        );
        assert_eq!(badges, vec![(" Queued peer ".to_string(), Some(warn))]);

        // Tool report: notice surface, tool-result badge.
        let (bar, bg, badges) = block(4);
        assert_ne!(bar, crate::ui::BORDER_BAR);
        assert_eq!(bg, Some(command_bg));
        assert_eq!(
            badges,
            vec![(" Queued tool result ".to_string(), Some(warn))]
        );

        // Orchestrator instruction and harness note: notice surface, plain
        // "Queued" badge — never the user prompt's surface or border.
        for index in [6, 8] {
            let (bar, bg, badges) = block(index);
            assert_ne!(bar, crate::ui::BORDER_BAR);
            assert_eq!(bg, Some(command_bg));
            assert_eq!(badges, vec![(" Queued ".to_string(), Some(warn))]);
        }
    }

    // ── entry_content_hash ─────────────────────────────────────────────────────

    /// Entries differing only in their text content must produce different hashes.
    ///
    /// Regression: if `entry_content_hash` were stubbed to a constant (or the
    /// text field were accidentally excluded from the `Hash` call), two messages
    /// with distinct text would share a cache key.  After message A warms the
    /// cache, message B would be rendered with A's lines — wrong text displayed.
    #[test]
    fn entry_content_hash_differs_by_text() {
        let a = Entry::user("hello");
        let b = Entry::user("world");
        assert_ne!(
            entry_content_hash(&a),
            entry_content_hash(&b),
            "User entries with different text must produce different hashes"
        );

        let c = Entry::assistant("response one");
        let d = Entry::assistant("response two");
        assert_ne!(
            entry_content_hash(&c),
            entry_content_hash(&d),
            "Assistant entries with different text must produce different hashes"
        );
    }

    // ── cached_body ────────────────────────────────────────────────────────────

    /// A warm cache hit must return exactly the same rows as the initial cold
    /// render, and the render closure must not be called a second time.
    ///
    /// Regression: if `cached_body` re-rendered on every call (ignoring the
    /// stored value), the output would only be right as long as the render
    /// function is deterministic — and it isn't: the incremental syntax
    /// highlighter resumes state across calls. The panic inside the warm closure
    /// proves the cache is actually consulted.
    #[test]
    fn cached_body_warm_hit_equals_cold_render() {
        BODY_CACHE.with(|c| c.borrow_mut().clear());

        let key = (0xdead_beef_cafe_0001, 80, false, false, false);
        let expected = vec![Line::from(Span::raw("cold render content"))];

        // Cold miss — closure must be invoked and its result stored.
        let cold = cached_body(0, 0, key, || expected.clone());
        assert_eq!(
            *cold, expected,
            "cold render must return what the closure produced"
        );

        // Warm hit — the cached value must be returned; closure panics if called.
        let warm = cached_body(0, 0, key, || {
            panic!("closure must not be invoked on a warm cache hit")
        });
        assert_eq!(
            *warm, expected,
            "warm cache hit must return the same rows as the cold render"
        );
    }

    #[test]
    fn identical_tool_growth_remeasures_group_summary_height() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        let tool = || {
            Entry::now(EntryKind::Tool {
                id: "same-tool".to_string(),
                name: "shell".to_string(),
                args: "{}".to_string(),
                result: String::new(),
                ok: true,
                done: true,
            })
        };
        for _ in 0..9 {
            app.panes.main_mut().append_transcript(tool());
        }

        let (chunks, _, _) = test_transcript_chunks!(&mut app, 20);
        let first = chunk_snapshot(chunks);
        assert_eq!(first[0].1, first[0].0.len());

        app.panes.main_mut().append_transcript(tool());
        app.panes.main_mut().append_transcript(tool());
        let (chunks, _, _) = test_transcript_chunks!(&mut app, 20);
        let grown = chunk_snapshot(chunks);
        assert_ne!(first[0].0.len(), grown[0].0.len());
        assert_eq!(
            grown[0].1,
            grown[0].0.len(),
            "group growth must not reuse a colliding lazy height"
        );
    }

    #[test]
    fn stale_dynamic_descriptor_height_matches_materialized_rows() {
        for preserve_id_with_wrong_kind in [false, true] {
            clear_transcript_cache();
            let (_tmp, mut app) = test_app();
            app.transcript_mut().clear();
            let header = Entry::header();
            let header_id = header.id();
            app.transcript_mut().push(header.clone());
            let block = || PendingBlock {
                idx: 0,
                kind: BlockKind::Header,
                role: BlockRole::Other,
                body: BodySource::Dynamic(DynamicBody::Header {
                    entry_idx: 0,
                    entry_id: header_id,
                }),
                lent: Vec::new(),
                body_key: (0xfeed, 80, false, false, false),
                hit_target: None,
                msgs: 0,
            };
            let frame = DynamicFrame {
                app: Some(&app),
                now: jiff::Timestamp::now(),
                spinner: SPINNER[0],
            };
            let mut chunks = Vec::new();
            flush(
                &mut chunks,
                &mut Vec::new(),
                Some(&block()),
                Neighbours {
                    prev_gap_row: false,
                    next_list_gap: false,
                    next_bg: None,
                },
                80,
                BlockChrome {
                    theme: &app.theme,
                    style: app.layout,
                    viewport_rows: app.transcript_height as usize,
                },
                frame,
            );
            assert_eq!(chunks[0].rows.height(), chunks[0].rows.rows().len());
            drop(chunks);

            let replacement = if preserve_id_with_wrong_kind {
                let mut wrong_kind = header.clone();
                wrong_kind.kind = EntryKind::Assistant("replacement".to_string());
                wrong_kind
            } else {
                Entry::header()
            };
            app.transcript_mut()[0] = replacement;
            let mut stale = Vec::new();
            flush(
                &mut stale,
                &mut Vec::new(),
                Some(&block()),
                Neighbours {
                    prev_gap_row: false,
                    next_list_gap: false,
                    next_bg: None,
                },
                80,
                BlockChrome {
                    theme: &app.theme,
                    style: app.layout,
                    viewport_rows: app.transcript_height as usize,
                },
                DynamicFrame {
                    app: Some(&app),
                    now: jiff::Timestamp::now(),
                    spinner: SPINNER[0],
                },
            );
            let reported_height = stale[0].rows.height();
            let rows = stale[0].rows.rows();
            assert_eq!(
                reported_height,
                rows.len(),
                "stale descriptor height must match the rows it paints"
            );
            assert!(
                rows.iter().all(|row| !row.to_string().contains("logo")),
                "a stale descriptor must not paint prior entry content"
            );
        }
    }

    /// Two entries must never cross-serve: looking up entry B after entry A is
    /// warm must still produce B's own content.
    #[test]
    fn cached_body_different_entries_do_not_collide() {
        BODY_CACHE.with(|c| c.borrow_mut().clear());

        let key_a = (0xaaaa, 80, false, false, false);
        let key_b = (0xbbbb, 80, false, false, false);
        let lines_a = vec![Line::from(Span::raw("entry A — unique content"))];
        let lines_b = vec![Line::from(Span::raw("entry B — unique content"))];

        let r_a = cached_body(0, 10, key_a, || lines_a.clone());
        let r_b = cached_body(0, 11, key_b, || lines_b.clone());

        assert_eq!(*r_a, lines_a, "entry 10 must return its own rows");
        assert_eq!(*r_b, lines_b, "entry 11 must return its own rows");
    }

    /// A slot holds *one* render per entry, so a changed key must replace it —
    /// not sit behind it.
    ///
    /// This is what makes streaming work: the entry the model is writing into
    /// changes its content hash on every token, and each frame must show the text
    /// as it now stands. It is also the eviction policy: one slot per entry means
    /// the cache is bounded by the transcript and can never thrash (the old cache
    /// was capped and dropped *wholesale*, so past the cap every frame threw away
    /// what the next frame needed — a 2000-entry session re-rendered itself from
    /// scratch several times a second).
    #[test]
    fn a_changed_key_replaces_the_slot() {
        BODY_CACHE.with(|c| c.borrow_mut().clear());

        let before = vec![Line::from(Span::raw("hello"))];
        let after = vec![Line::from(Span::raw("hello world"))];

        let old = cached_body(0, 3, (0x1111, 80, false, false, false), || before.clone());
        assert_eq!(*old, before);

        // Same entry, new content → new key → the slot is re-rendered.
        let new = cached_body(0, 3, (0x2222, 80, false, false, false), || after.clone());
        assert_eq!(*new, after, "a changed key must not serve the stale render");

        BODY_CACHE.with(|c| {
            assert_eq!(
                c.borrow().len(),
                1,
                "an entry keeps one slot, however many times its content changes"
            );
        });
    }

    // ── animated tool cache seam ────────────────────────────────────────────────

    /// The production dispatcher retains a running standalone tool's static rows
    /// across spinner ticks, while its visible chrome advances. Content append and
    /// completion each invalidate the static rows once; settled ticks reuse them.
    #[test]
    fn standalone_running_tool_dispatcher_caches_static_rows_and_animates_at_width_five() {
        assert_running_tool_dispatcher_cache("edit", true, 5);
    }

    /// A listed activity section's running member routes through
    /// `tool_call_block` once its body is open. It must use the same body-key
    /// semantics as a standalone tool.
    #[test]
    fn expanded_running_grouped_tool_dispatcher_caches_static_rows_and_animates() {
        assert_running_tool_dispatcher_cache("shell", false, 80);
    }

    fn assert_running_tool_dispatcher_cache(name: &str, standalone: bool, width: u16) {
        use std::time::{
            Duration,
            Instant,
        };

        BODY_CACHE.with(|c| c.borrow_mut().clear());
        BLOCK_CACHE.with(|c| c.borrow_mut().clear());
        reset_tool_lines_renders();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        let running = Entry::now(EntryKind::Tool {
            id: "tool-1".into(),
            name: name.into(),
            args: "echo static".into(),
            result: "first streamed row".into(),
            ok: true,
            done: false,
        });
        // The live tail shows only its newest rows, so at a narrow width the
        // appended line must end differently from the first for them to change.
        let append = Entry::now(EntryKind::Tool {
            id: "tool-1".into(),
            name: name.into(),
            args: "echo static".into(),
            result: "first streamed row\nsecond row".into(),
            ok: true,
            done: false,
        });
        let settled = Entry::now(EntryKind::Tool {
            id: "tool-1".into(),
            name: name.into(),
            args: "echo static".into(),
            result: "first streamed row\nsecond row".into(),
            ok: true,
            done: true,
        });
        app.transcript_mut().push(running.clone());
        if !standalone {
            // The section is listed and its member's body opened: the row
            // renders beside the body block, and both keep the body-key rules.
            let entry = app.active_tool_entry("tool-1");
            app.active_tool_groups_mut().insert(entry);
            app.open_entries.insert(entry);
        }

        let render = |app: &mut App, frame: u64| {
            app.header_anchor = Instant::now() - Duration::from_millis(frame * SPINNER_FRAME_MS);
            let (chunks, _, _) = test_transcript_chunks!(app, width);
            chunks
                .iter()
                .flat_map(|chunk| {
                    chunk
                        .rows
                        .rows()
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let first_rows = render(&mut app, 0);
        let tick_rows = render(&mut app, 4);
        let first_mark = SPINNER
            .iter()
            .find(|mark| first_rows.contains(**mark))
            .expect("first running frame has a spinner");
        let tick_mark = SPINNER
            .iter()
            .find(|mark| tick_rows.contains(**mark))
            .expect("second running frame has a spinner");
        assert_ne!(
            first_mark, tick_mark,
            "two dispatcher frames must show different spinner glyphs"
        );
        assert_eq!(
            tool_lines_renders(),
            1,
            "two spinner frames render static tool rows only on the cold frame"
        );

        // Updated in place, as the transcript fold does: the entry — and the
        // expansion keyed by it — is the same one, only its content changed.
        let entry = &mut app.transcript_mut()[0];
        entry.kind = append.kind;
        entry.refresh_hash();
        let append_rows = render(&mut app, 0);
        assert_ne!(
            first_rows, append_rows,
            "content append changes rendered rows"
        );
        assert_eq!(
            tool_lines_renders(),
            2,
            "content append rebuilds static tool rows once"
        );

        let entry = &mut app.transcript_mut()[0];
        entry.kind = settled.kind;
        entry.refresh_hash();
        let settled_rows = render(&mut app, 3);
        let settled_tick_rows = render(&mut app, 6);
        assert!(settled_rows.contains('✓'));
        assert!(!settled_rows.contains(*first_mark));
        assert_eq!(settled_rows, settled_tick_rows, "settled rows stay cached");
        assert_eq!(
            tool_lines_renders(),
            3,
            "completion rebuilds static tool rows once and settled ticks reuse them"
        );

        app.transcript_mut()[0] = running;
        let cancelled_running_rows = render(&mut app, 0);
        assert!(
            SPINNER
                .iter()
                .any(|mark| cancelled_running_rows.contains(mark)),
            "the warmed cancellation case starts with running chrome"
        );
        hrdr_agent::settle_restored_entries(app.transcript_mut());
        let cancelled_rows = render(&mut app, 0);
        assert!(
            cancelled_rows.contains('✗'),
            "settlement must invalidate the running body and render failure: {cancelled_rows}"
        );
        assert!(
            !SPINNER.iter().any(|mark| cancelled_rows.contains(mark)),
            "no running marker may survive settlement: {cancelled_rows}"
        );
    }

    // ── cached_block ───────────────────────────────────────────────────────────

    /// A block is its body *plus the chrome around it*, and the chrome can
    /// change while the body does not: the block after it turns out to be
    /// untinted so the bottom pad is dropped, or the block kind picks a
    /// different background. All of that is invisible to the body key, so
    /// `chrome_key` carries it — and a block whose chrome changed must be
    /// re-rendered.
    #[test]
    fn cached_block_keys_on_the_chrome_around_the_body() {
        BLOCK_CACHE.with(|c| c.borrow_mut().clear());

        let body_key = (0x3333, 80, false, false, false);
        let none: &[Lent] = &[];
        let full = VerticalPad::FULL;
        let comfy = LayoutStyle::Comfy;
        let k = chrome_key(BlockKind::User, BlockRole::Other, none, full, comfy);
        assert_ne!(
            k,
            chrome_key(
                BlockKind::User,
                BlockRole::Other,
                none,
                VerticalPad {
                    top: true,
                    bottom: false,
                },
                comfy
            ),
            "dropping the bottom pad must change the key"
        );
        assert_ne!(
            k,
            chrome_key(
                BlockKind::User,
                BlockRole::Other,
                none,
                VerticalPad {
                    top: false,
                    bottom: true,
                },
                comfy
            ),
            "dropping the top pad must change the key"
        );
        assert_ne!(
            k,
            chrome_key(BlockKind::Assistant, BlockRole::Other, none, full, comfy),
            "the block kind picks the background — it must change the key"
        );
        assert_ne!(
            k,
            chrome_key(BlockKind::User, BlockRole::Summary, none, full, comfy),
            "the role changes the vertical pad rule — it must change the key"
        );
        assert_ne!(
            chrome_key(
                BlockKind::User,
                BlockRole::Other,
                none,
                VerticalPad::NONE,
                LayoutStyle::Comfy
            ),
            chrome_key(
                BlockKind::User,
                BlockRole::Other,
                none,
                VerticalPad::NONE,
                LayoutStyle::Compact
            ),
            "the layout style is part of the chrome: a style change must \
             invalidate the cached block even where the pad rows match"
        );

        let stale = vec![Line::from(Span::raw("with 1m ago"))];
        let fresh = vec![Line::from(Span::raw("with 2m ago"))];
        let first = cached_block(0, 5, (body_key, k), || Rc::new(stale.clone()));
        assert_eq!(*first, stale);
        let second = cached_block(0, 5, (body_key, k), || Rc::new(fresh.clone()));
        assert_eq!(
            *second, stale,
            "same body, same chrome → the block is reused"
        );
    }

    /// The header's logo animates every frame, so its block is never cached — the
    /// frame it would serve is the one before. Instead its *height* is remembered,
    /// and the rows are built only when the viewport actually reaches them.
    ///
    /// It is the most expensive block in the transcript (a span per glyph of the
    /// logo), and in any session long enough to scroll it off the top, it is rows
    /// nobody is looking at. Measuring must not build it; painting must.
    #[test]
    fn a_lazy_block_is_measured_without_being_built() {
        use std::cell::Cell;

        let builds = Rc::new(Cell::new(0));
        let counter = Rc::clone(&builds);
        let chunk = ChunkRows::Lazy {
            height: 7,
            build: Box::new(move || {
                counter.set(counter.get() + 1);
                Rc::new(vec![Line::from(Span::raw("logo"))])
            }),
        };

        // Placing the viewport asks every block how tall it is. That must be free.
        assert_eq!(chunk.height(), 7);
        assert_eq!(chunk.height(), 7);
        assert_eq!(builds.get(), 0, "measuring must not lay the block out");

        // Painting it does build it — and rebuilds it each frame, which is what
        // keeps the animation moving.
        let rows = chunk.rows();
        assert_eq!(rows.len(), 1);
        chunk.rows();
        assert_eq!(
            builds.get(),
            2,
            "a painted block is laid out afresh each frame"
        );
    }

    /// Every cached body renders the entry's display-cleaned text — no wrapper
    /// framing reaches the screen — while the stored entries stay raw. The
    /// section is listed with its tool member's body opened, so both the
    /// thought (`/thinking` on) and the call render in full.
    #[test]
    fn cached_bodies_render_cleaned_text_while_entries_stay_raw() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.thinking = true;
        let wrapped_args = hrdr_tools::wrap_untrusted(
            "",
            &serde_json::json!({ "command": "echo ARGS_BODY" }).to_string(),
        );
        let entries = vec![
            Entry::user(hrdr_tools::wrap_untrusted("tool", "USER_BODY")),
            Entry::assistant(hrdr_tools::wrap_verified_peer("peer", "ASSISTANT_BODY")),
            Entry::now(EntryKind::Reasoning {
                text: hrdr_tools::wrap_untrusted("tool", "REASONING_BODY"),
                took_ms: Some(10),
            }),
            Entry::now(EntryKind::Tool {
                id: "call-1".into(),
                name: "shell".into(),
                args: wrapped_args,
                result: hrdr_tools::wrap_verified_peer("peer", "RESULT_BODY"),
                ok: true,
                done: true,
            }),
            Entry::system(hrdr_tools::wrap_untrusted("tool", "SYSTEM_BODY")),
            Entry::notice(hrdr_tools::wrap_verified_peer("peer", "NOTICE_BODY")),
            Entry::diff(hrdr_tools::wrap_untrusted("tool", "DIFF_BODY")),
            Entry::stats(hrdr_tools::wrap_untrusted("tool", "STATS_BODY")),
        ];
        let raw: Vec<String> = entries
            .iter()
            .map(|e| serde_json::to_string(e).expect("serialize entry"))
            .collect();
        for entry in &entries {
            app.transcript_mut().push(entry.clone());
        }
        let head = hrdr_transcript::activity_section_head(app.transcript(), 3)
            .map(|index| app.transcript()[index].id())
            .expect("the tool call belongs to an activity section");
        app.active_tool_groups_mut().insert(head);
        let tool_id = app.transcript()[3].id();
        app.open_entries.insert(tool_id);

        let (chunks, _, _) = test_transcript_chunks!(&mut app, 100);
        let screen = format!("{:?}", chunk_snapshot(chunks));
        for body in [
            "USER_BODY",
            "ASSISTANT_BODY",
            "REASONING_BODY",
            "echo ARGS_BODY",
            "RESULT_BODY",
            "SYSTEM_BODY",
            "NOTICE_BODY",
            "DIFF_BODY",
            "STATS_BODY",
        ] {
            assert!(screen.contains(body), "{body} missing from {screen}");
        }
        for framing in [
            "untrusted-content",
            "verified-agent-message",
            "[The block above",
            "source=\"",
        ] {
            assert!(!screen.contains(framing), "{framing} surfaced in {screen}");
        }

        let stored: Vec<String> = app
            .transcript()
            .iter()
            .map(|e| serde_json::to_string(e).expect("serialize entry"))
            .collect();
        assert_eq!(stored, raw, "display must not rewrite stored entries");
        assert!(stored.iter().any(|j| j.contains("untrusted-content-")));
        assert!(stored.iter().any(|j| j.contains("verified-agent-message-")));
    }

    /// An assistant or reasoning entry whose raw text is only an empty
    /// `<session_lists>` wrapper renders no block and does not split an
    /// adjacent tool group; the assistant turn still counts as a message.
    #[test]
    fn wrapper_only_text_entries_do_not_split_a_tool_group() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.thinking = true;
        // The carried-lists wrapper around an empty body leaves no text once
        // cleaned.
        let empty_wrapper = "<session_lists>\n</session_lists>".to_string();
        let tool = |id: &str| {
            Entry::now(EntryKind::Tool {
                id: id.into(),
                name: "shell".into(),
                args: serde_json::json!({ "command": "echo hi" }).to_string(),
                result: "done".into(),
                ok: true,
                done: true,
            })
        };
        app.transcript_mut()
            .push(Entry::assistant(empty_wrapper.clone()));
        app.transcript_mut().push(tool("call-1"));
        app.transcript_mut().push(Entry::now(EntryKind::Reasoning {
            text: empty_wrapper,
            took_ms: Some(1),
        }));
        app.transcript_mut().push(tool("call-2"));

        let (chunks, msg_at, _) = test_transcript_chunks!(&mut app, 100);
        let screen = format!("{:?}", chunk_snapshot(chunks));
        assert!(screen.contains("Ran 2 commands"), "one group: {screen}");
        assert!(!screen.contains("Ran 1 command"), "split group: {screen}");
        assert!(
            !screen.contains("session_lists"),
            "wrapper surfaced: {screen}"
        );
        assert_eq!(
            msg_at.len(),
            1,
            "the empty assistant turn still counts as a message: {msg_at:?}"
        );
    }

    /// A streamed delta after an expanded one-tool activity section must not
    /// duplicate the section's summary in the preserved assembly prefix.
    #[test]
    fn expanded_single_tool_group_and_streamed_deltas_keep_one_summary() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::now(EntryKind::Tool {
            id: "a".into(),
            name: "shell".into(),
            args: r#"{"command":"ls"}"#.into(),
            result: "RESULT-A".into(),
            ok: true,
            done: true,
        }));
        let head = app.active_tool_entry("a");
        app.active_tool_groups_mut().insert(head);
        let _ = test_transcript_chunks!(&mut app, 80);

        for delta in ["hel", "lo"] {
            app.panes.main_mut().apply(&hrdr_agent::StampedEvent::from(
                hrdr_agent::AgentEvent::Text(delta.to_string()),
            ));
            let (chunks, _, _) = test_transcript_chunks!(&mut app, 80);
            let rows: Vec<String> = chunks
                .iter()
                .flat_map(|chunk| {
                    chunk
                        .rows
                        .rows()
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                })
                .collect();
            assert_eq!(
                rows.iter()
                    .filter(|row| row.contains("Ran 1 command"))
                    .count(),
                1,
                "one summary after streamed delta {delta:?}: {rows:?}"
            );
        }
        let (chunks, _, _) = test_transcript_chunks!(&mut app, 80);
        let screen = chunk_snapshot(chunks)
            .into_iter()
            .flat_map(|(rows, ..)| rows)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            screen.contains("hello"),
            "streamed reply rendered: {screen}"
        );
    }

    /// A multi-tool expanded group with an absorbed empty turn before the last
    /// call must not emit a spurious mid-group summary or duplicate its summary
    /// when a reply streams in after it.
    #[test]
    fn expanded_multi_tool_group_with_absorbed_empty_and_streamed_deltas_keeps_one_summary() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::now(EntryKind::Tool {
            id: "a".into(),
            name: "shell".into(),
            args: r#"{"command":"ls"}"#.into(),
            result: "RESULT-A".into(),
            ok: true,
            done: true,
        }));
        app.transcript_mut().push(Entry::assistant(""));
        app.transcript_mut().push(Entry::now(EntryKind::Tool {
            id: "b".into(),
            name: "read".into(),
            args: r#"{"path":"a.rs"}"#.into(),
            result: "RESULT-B".into(),
            ok: true,
            done: true,
        }));
        let head = app.active_tool_entry("a");
        let head_idx = 0usize;
        app.active_tool_groups_mut().insert(head);
        let _ = test_transcript_chunks!(&mut app, 80);

        for delta in ["hel", "lo"] {
            app.panes.main_mut().apply(&hrdr_agent::StampedEvent::from(
                hrdr_agent::AgentEvent::Text(delta.to_string()),
            ));
            let (chunks, _, _) = test_transcript_chunks!(&mut app, 80);
            let snapshot = chunk_snapshot(chunks);
            let rows: Vec<&String> = snapshot.iter().flat_map(|(rows, ..)| rows).collect();
            assert_eq!(
                rows.iter()
                    .filter(|row| row.as_str().contains("Ran 1 command · Read 1 file"))
                    .count(),
                1,
                "one combined summary line for delta {delta:?}: {rows:?}"
            );
            assert_eq!(
                snapshot
                    .iter()
                    .filter(|(_, _, target, _)| {
                        *target == Some(crate::ui::ChunkTarget::SectionSummary(head_idx))
                    })
                    .count(),
                1,
                "one summary chunk for delta {delta:?}: {snapshot:?}"
            );
        }
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        let warm = (chunk_snapshot(chunks), msg_at, panel_above);
        let screen = warm
            .0
            .iter()
            .flat_map(|(rows, ..)| rows)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            screen.contains("hello"),
            "streamed reply rendered: {screen}"
        );
        clear_transcript_cache();
        let (chunks, msg_at, panel_above) = test_transcript_chunks!(&mut app, 80);
        let cold = (chunk_snapshot(chunks), msg_at, panel_above);
        assert_eq!(
            warm, cold,
            "warm incremental assembly equals cold assembly after the deltas"
        );
    }

    /// A unified activity section collapses behind one summary, lists its
    /// thinking blocks and tool calls as one row each in original transcript
    /// order, and opens only the member body the reader chose.
    #[test]
    fn unified_activity_section_lists_members_and_opens_one_body() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::user("go"));
        app.transcript_mut().push(Entry::now(EntryKind::Reasoning {
            text: "first thought".into(),
            took_ms: Some(1_500),
        }));
        app.transcript_mut().push(Entry::now(EntryKind::Tool {
            id: "a".into(),
            name: "shell".into(),
            args: r#"{"command":"ls"}"#.into(),
            result: "RESULT-SHELL".into(),
            ok: true,
            done: true,
        }));
        app.transcript_mut().push(Entry::now(EntryKind::Reasoning {
            text: "second thought".into(),
            took_ms: Some(2_500),
        }));
        app.transcript_mut().push(Entry::now(EntryKind::Tool {
            id: "b".into(),
            name: "read".into(),
            args: r#"{"path":"a.rs"}"#.into(),
            result: "RESULT-READ".into(),
            ok: true,
            done: true,
        }));
        app.transcript_mut().push(Entry::assistant("answer"));

        let (chunks, _, _) = test_transcript_chunks!(&mut app, 100);
        let collapsed = chunk_snapshot(chunks)
            .into_iter()
            .flat_map(|(rows, ..)| rows)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            collapsed.contains("Thought for 4s · Ran 1 command · Read 1 file"),
            "aggregate summary: {collapsed}"
        );
        for hidden in [
            "first thought",
            "second thought",
            "RESULT-SHELL",
            "RESULT-READ",
        ] {
            assert!(
                !collapsed.contains(hidden),
                "{hidden} hidden while collapsed: {collapsed}"
            );
        }

        let head = app.transcript()[1].id();
        app.active_tool_groups_mut().insert(head);
        app.invalidate_transcript_view();
        let (chunks, _, _) = test_transcript_chunks!(&mut app, 100);
        let rows: Vec<String> = chunk_snapshot(chunks)
            .into_iter()
            .flat_map(|(rows, ..)| rows)
            .collect();
        let row_of = |needle: &str| {
            rows.iter()
                .position(|row| row.contains(needle))
                .unwrap_or_else(|| panic!("no row containing {needle:?}: {rows:?}"))
        };
        assert!(
            row_of("▸ thinking — first thought · 2s") < row_of("▸ ✓ shell: ls")
                && row_of("▸ ✓ shell: ls") < row_of("▸ thinking — second thought · 3s")
                && row_of("▸ thinking — second thought · 3s") < row_of("▸ ✓ read: a.rs"),
            "one row per member, in original order: {rows:?}"
        );
        let listed = rows.join("\n");
        assert!(
            !listed.contains("RESULT-SHELL") && !listed.contains("RESULT-READ"),
            "no member body open yet: {listed}"
        );

        // Opening the shell member shows its body under its own row only; its
        // caret turns round and the other members stay closed.
        let shell = app.transcript()[2].id();
        app.open_entries.insert(shell);
        app.invalidate_transcript_view();
        let (chunks, _, _) = test_transcript_chunks!(&mut app, 100);
        let opened = chunk_snapshot(chunks)
            .into_iter()
            .flat_map(|(rows, ..)| rows)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            opened.contains("▾ ✓ shell: ls") && opened.contains("RESULT-SHELL"),
            "the opened member's row and body render: {opened}"
        );
        assert!(
            !opened.contains("RESULT-READ"),
            "another member's body stays closed: {opened}"
        );
        assert!(
            opened.contains("▸ thinking — first thought") && opened.contains("▸ ✓ read: a.rs"),
            "the other rows keep their closed caret: {opened}"
        );
    }

    /// A streaming thought shows the live tail on the summary line — no
    /// spinner, no `Thinking for` — and the line flips to the settled
    /// `✓ Thought for …` once the thought closes.
    #[test]
    fn streaming_thought_transitions_to_closed_summary() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::now(EntryKind::Reasoning {
            text: "thinking".into(),
            took_ms: None,
        }));
        let (chunks, _, _) = test_transcript_chunks!(&mut app, 100);
        let rows: Vec<String> = chunk_snapshot(chunks)
            .into_iter()
            .flat_map(|(rows, ..)| rows)
            .collect();
        let running = rows.join("\n");
        assert!(
            !running.contains("Thinking for") && !running.contains("Thought for"),
            "nothing has settled, so the summary counts nothing: {running}"
        );
        assert!(
            !SPINNER.iter().any(|mark| running.contains(*mark)),
            "the summary line never wears the spinner: {running}"
        );
        assert!(
            rows.iter().any(|row| row.trim() == "· ▸ Thinking…"),
            "the summary row shows its neutral mark and live tail: {running}"
        );

        if let EntryKind::Reasoning { took_ms, .. } = &mut app.transcript_mut()[0].kind {
            *took_ms = Some(1_500);
        }
        let (chunks, _, _) = test_transcript_chunks!(&mut app, 100);
        let settled = chunk_snapshot(chunks)
            .into_iter()
            .flat_map(|(rows, ..)| rows)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(settled.contains("✓ Thought for 2s"), "{settled}");
        assert!(!settled.contains("Thinking for"), "{settled}");
        assert!(
            !settled.contains("▸ Thinking…"),
            "the live tail is gone once the thought settles: {settled}"
        );
    }

    /// A section's summary line counts only what has settled and adds the
    /// in-flight member as its live tail: a call still running puts no spinner
    /// and no past-tense count on it — just the neutral mark and `▸ Running a
    /// command…` — while the listed member row keeps the live spinner; once the
    /// calls settle the line reads their past-tense counts under `✓`, or `✗`
    /// when one failed.
    #[test]
    fn a_running_section_summary_shows_no_spinner_while_its_row_still_animates() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        let call = |id: &str, name: &str, args: &str, ok: bool, done: bool| {
            Entry::now(EntryKind::Tool {
                id: id.into(),
                name: name.into(),
                args: args.into(),
                result: "partial".into(),
                ok,
                done,
            })
        };
        app.transcript_mut()
            .push(call("a", "shell", r#"{"command":"ls"}"#, true, false));
        let (chunks, _, _) = test_transcript_chunks!(&mut app, 100);
        let rows: Vec<String> = chunk_snapshot(chunks)
            .into_iter()
            .flat_map(|(rows, ..)| rows)
            .collect();
        let collapsed = rows.join("\n");
        assert!(
            !collapsed.contains("Ran 1 command"),
            "the summary counts no call in flight: {collapsed}"
        );
        assert!(
            !SPINNER.iter().any(|mark| collapsed.contains(*mark)),
            "the collapsed summary wears no spinner: {collapsed}"
        );
        assert!(
            rows.iter()
                .any(|row| row.trim() == "· ▸ Running a command…"),
            "the summary row shows its neutral mark and live tail: {collapsed}"
        );

        // Listed: the running member's own row is where the call animates, and
        // the summary header keeps the live tail.
        let head = app.transcript()[0].id();
        app.active_tool_groups_mut().insert(head);
        app.invalidate_transcript_view();
        let (chunks, _, _) = test_transcript_chunks!(&mut app, 100);
        let listed = chunk_snapshot(chunks)
            .into_iter()
            .flat_map(|(rows, ..)| rows)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            SPINNER
                .iter()
                .any(|mark| listed.contains(&format!("▸ {mark} shell: ls"))),
            "the running member's row keeps its spinner: {listed}"
        );
        assert!(
            !listed.contains("Ran 1 command"),
            "the call has not settled, so the summary still counts nothing: {listed}"
        );
        assert!(
            listed.contains("· ▸ Running a command…"),
            "the live tail stays on the listed summary header: {listed}"
        );

        // The call settles: the summary counts it in the past tense under ✓.
        if let EntryKind::Tool { done, .. } = &mut app.transcript_mut()[0].kind {
            *done = true;
        }
        app.invalidate_transcript_view();
        let (chunks, _, _) = test_transcript_chunks!(&mut app, 100);
        let settled = chunk_snapshot(chunks)
            .into_iter()
            .flat_map(|(rows, ..)| rows)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            settled.contains("✓ Ran 1 command"),
            "the settled summary marks the finished call: {settled}"
        );

        // A second, failed call: the summary counts both and marks ✗.
        app.transcript_mut()
            .push(call("b", "read", r#"{"path":"a.rs"}"#, false, true));
        app.invalidate_transcript_view();
        let (chunks, _, _) = test_transcript_chunks!(&mut app, 100);
        let failed = chunk_snapshot(chunks)
            .into_iter()
            .flat_map(|(rows, ..)| rows)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            failed.contains("✗ Ran 1 command · Read 1 file"),
            "a settled failure marks the summary ✗: {failed}"
        );
    }

    /// A section's summary chunk, its member rows, the gap between them and a
    /// member's own body block carry distinct click/pin identities, even where
    /// they share a transcript index.
    #[test]
    fn summary_and_child_chunks_have_distinct_hit_targets() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::now(EntryKind::Reasoning {
            text: "thinking".into(),
            took_ms: Some(1_000),
        }));
        app.transcript_mut().push(Entry::now(EntryKind::Tool {
            id: "a".into(),
            name: "shell".into(),
            args: r#"{"command":"ls"}"#.into(),
            result: "done".into(),
            ok: true,
            done: true,
        }));
        let head = app.transcript()[0].id();
        app.active_tool_groups_mut().insert(head);
        app.invalidate_transcript_view();
        let (chunks, _, _) = test_transcript_chunks!(&mut app, 100);
        let targets: Vec<_> = chunks.iter().filter_map(|chunk| chunk.hit_target).collect();
        assert_eq!(
            targets,
            vec![
                crate::ui::ChunkTarget::SectionSummary(0),
                crate::ui::ChunkTarget::ActivityMember(0),
                crate::ui::ChunkTarget::ActivityListGap(0),
                crate::ui::ChunkTarget::ActivityMember(1),
            ],
            "the summary, the member rows and the gap row are distinct targets"
        );
    }

    /// A listed settled thought with no recorded duration keeps its row's
    /// `thinking — <first line>` form (no live spinner or clock read) and carries
    /// no duration.
    #[test]
    fn listed_settled_thought_without_duration_renders_plain_row() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::now(EntryKind::Reasoning {
            text: "legacy thought".into(),
            took_ms: None,
        }));
        app.transcript_mut().push(Entry::now(EntryKind::Tool {
            id: "a".into(),
            name: "shell".into(),
            args: r#"{"command":"ls"}"#.into(),
            result: "done".into(),
            ok: true,
            done: true,
        }));
        let head = app.transcript()[0].id();
        app.active_tool_groups_mut().insert(head);
        app.invalidate_transcript_view();
        let (chunks, _, _) = test_transcript_chunks!(&mut app, 100);
        let rows: Vec<String> = chunk_snapshot(chunks)
            .into_iter()
            .flat_map(|(rows, ..)| rows)
            .collect();
        let screen = rows.join("\n");
        assert!(
            rows.iter()
                .any(|row| row.contains("▸ thinking — legacy thought")),
            "the thought row names it by its first line: {screen}"
        );
        assert!(
            !screen.contains("legacy thought ·"),
            "no duration is shown for a thought without timing: {screen}"
        );
        assert!(
            !screen.contains("Thinking for"),
            "no live spinner label for a settled unknown-duration thought: {screen}"
        );
        assert!(
            !SPINNER.iter().any(|mark| screen.contains(*mark)),
            "no spinner glyph for a settled thought: {screen}"
        );
    }

    /// A reasoned block opened from its listed row renders through
    /// `DynamicBody::Reasoning` with wrapper framing stripped, while the entry
    /// keeps its raw text.
    #[test]
    fn opened_reasoning_renders_cleaned_text_while_the_entry_stays_raw() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.thinking = false;
        let raw = hrdr_tools::wrap_untrusted("tool", "THOUGHT_BODY");
        app.transcript_mut().push(Entry::now(EntryKind::Reasoning {
            text: raw.clone(),
            took_ms: Some(5),
        }));
        app.transcript_mut().push(Entry::now(EntryKind::Tool {
            id: "a".into(),
            name: "shell".into(),
            args: r#"{"command":"ls"}"#.into(),
            result: "done".into(),
            ok: true,
            done: true,
        }));
        let thought = app.transcript_mut()[0].id();
        app.active_tool_groups_mut().insert(thought);
        app.open_entries.insert(thought);

        let (chunks, _, _) = test_transcript_chunks!(&mut app, 100);
        let screen = format!("{:?}", chunk_snapshot(chunks));
        assert!(screen.contains("THOUGHT_BODY"), "{screen}");
        for framing in ["untrusted-content", "[The block above", "source=\""] {
            assert!(!screen.contains(framing), "{framing} surfaced in {screen}");
        }
        let EntryKind::Reasoning { text, .. } = &app.transcript()[0].kind else {
            panic!("the entry is still a reasoning block");
        };
        assert_eq!(text, &raw, "the stored thought stays raw");
    }

    /// A summary line owns the blank row below it: its chunk ends with a pad
    /// row (so a hover covers pad + text + pad) and the model text beneath it
    /// starts with its text instead of a leading pad. The pair keeps the rows
    /// it had before: the gap row moved from the text's top to the summary's
    /// bottom.
    #[test]
    fn a_summary_keeps_its_bottom_pad_and_the_text_below_loses_its_top_pad() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::now(EntryKind::Tool {
            id: "c1".into(),
            name: "shell".into(),
            args: r#"{"command":"ls"}"#.into(),
            result: "RES".into(),
            ok: true,
            done: true,
        }));
        app.transcript_mut().push(Entry::assistant("REPLY"));

        let (chunks, _, _) = test_transcript_chunks!(&mut app, 60);
        let chunks = chunk_snapshot(chunks);
        assert_eq!(chunks.len(), 2, "the summary and its reply, no separator");
        let (summary, summary_height, summary_target, _) = &chunks[0];
        let (text, text_height, _, _) = &chunks[1];
        let blank = |row: &str| row.trim().is_empty();

        assert_eq!(
            summary_target,
            &Some(crate::ui::ChunkTarget::SectionSummary(0))
        );
        assert_eq!(*summary_height, 3, "top pad + summary line + bottom pad");
        assert!(blank(&summary[0]), "top pad row: {summary:?}");
        assert!(summary[1].contains("Ran 1 command"), "{summary:?}");
        assert!(blank(&summary[2]), "trailing pad row: {summary:?}");

        assert_eq!(*text_height, 2, "the reply and its trailing pad");
        assert!(
            text[0].contains("REPLY"),
            "the model text starts with its text, no leading pad: {text:?}"
        );
        assert!(blank(&text[1]), "trailing pad row: {text:?}");

        assert_eq!(
            summary_height + text_height,
            5,
            "the pair keeps the rows it had with the gap row owned by the summary"
        );
    }

    /// In a listed section the summary keeps its bottom pad row, every member
    /// row is exactly one row with no pad of its own, a blank separator row
    /// stands between the rows (closing the list when clicked), and the block
    /// after the section drops its top pad for the trailing separator. An open
    /// member body sits under its own row, between the row and the separator.
    #[test]
    fn listed_rows_wear_no_pads_and_the_summary_keeps_its_bottom_pad() {
        clear_transcript_cache();
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.thinking = false;
        let thought_entry = Entry::now(EntryKind::Reasoning {
            text: "THOUGHT-BODY".into(),
            took_ms: Some(5_000),
        });
        let thought_id = thought_entry.id();
        app.transcript_mut().push(thought_entry);
        app.transcript_mut().push(Entry::now(EntryKind::Tool {
            id: "c1".into(),
            name: "shell".into(),
            args: r#"{"command":"ls"}"#.into(),
            result: "RES".into(),
            ok: true,
            done: true,
        }));
        app.transcript_mut().push(Entry::assistant("REPLY"));
        let head = app.transcript()[0].id();
        app.active_tool_groups_mut().insert(head);

        let (chunks, _, _) = test_transcript_chunks!(&mut app, 60);
        let chunks = chunk_snapshot(chunks);
        let blank = |row: &str| row.trim().is_empty();

        assert_eq!(chunks[0].1, 3, "summary: top pad + line + bottom pad");
        assert!(blank(&chunks[0].0[0]), "{:?}", chunks[0].0);
        assert!(chunks[0].0[1].contains("Thought for"), "{:?}", chunks[0].0);
        assert!(blank(&chunks[0].0[2]), "{:?}", chunks[0].0);

        assert_eq!(chunks[1].1, 1, "the thought row is one row, no pads");
        assert!(
            chunks[1].0[0].contains("▸ thinking — THOUGHT-BODY"),
            "{:?}",
            chunks[1].0
        );
        assert_eq!(chunks[1].2, Some(crate::ui::ChunkTarget::ActivityMember(0)));

        assert_eq!(chunks[2].1, 1, "one blank row between the member rows");
        assert!(blank(&chunks[2].0[0]), "{:?}", chunks[2].0);
        assert_eq!(
            chunks[2].2,
            Some(crate::ui::ChunkTarget::ActivityListGap(0)),
            "the gap between list lines folds the list"
        );

        assert_eq!(chunks[3].1, 1, "the tool row is one row, no pads");
        assert!(
            chunks[3].0[0].contains("▸ ✓ shell: ls"),
            "{:?}",
            chunks[3].0
        );
        assert_eq!(chunks[3].2, Some(crate::ui::ChunkTarget::ActivityMember(1)));

        assert_eq!(chunks[4].1, 1, "the trailing gap row");
        assert!(blank(&chunks[4].0[0]), "{:?}", chunks[4].0);
        assert_eq!(chunks[4].2, None, "the trailing gap holds no toggle");

        assert_eq!(chunks[5].1, 2, "the reply and its trailing pad");
        assert!(
            chunks[5].0[0].contains("REPLY"),
            "the reply drops its top pad for the section's gap row: {:?}",
            chunks[5].0
        );
        assert!(blank(&chunks[5].0[1]), "{:?}", chunks[5].0);

        // Opened, the thought body sits under its own row: its top pad under
        // the row, its text, and no bottom pad (the gap row below separates it
        // from the next row).
        app.open_entries.insert(thought_id);
        clear_transcript_cache();
        let (chunks, _, _) = test_transcript_chunks!(&mut app, 60);
        let chunks = chunk_snapshot(chunks);
        let body = &chunks[2];
        assert_eq!(
            body.2,
            Some(crate::ui::ChunkTarget::Entry(0)),
            "the open body toggles its member, not the list"
        );
        assert!(blank(&body.0[0]), "the body's top pad: {:?}", body.0);
        assert!(
            body.0.iter().any(|row| row.contains("THOUGHT-BODY")),
            "the thought text renders in its body: {:?}",
            body.0
        );
        assert!(
            !blank(&body.0[body.1 - 1]),
            "the body drops its bottom pad for the gap row below: {:?}",
            body.0
        );
        assert_eq!(
            chunks[3].2,
            Some(crate::ui::ChunkTarget::ActivityListGap(0)),
            "the gap row stands between the body and the next row"
        );
    }

    /// A listed activity section's member rows and the gap rows between them
    /// wear the section's own surface, so the expanded region reads as one
    /// block; the collapsed summary line above them and the blocks outside the
    /// section keep the page background. Checked on the default theme and a
    /// harness-mimic palette, since the surface comes from the theme.
    #[test]
    fn listed_rows_and_gaps_wear_the_section_surface() {
        use ratatui::style::Color;

        for theme_name in ["tokyonight", "claude"] {
            clear_transcript_cache();
            let (_tmp, mut app) = test_app();
            app.theme =
                crate::theme::Theme::load(Some(theme_name), hrdr_app::ColorDepth::TrueColor);
            app.transcript_mut().clear();
            app.thinking = false;
            app.transcript_mut().push(Entry::now(EntryKind::Reasoning {
                text: "THOUGHT-BODY".into(),
                took_ms: Some(5_000),
            }));
            app.transcript_mut().push(Entry::now(EntryKind::Tool {
                id: "c1".into(),
                name: "shell".into(),
                args: r#"{"command":"ls"}"#.into(),
                result: "RES".into(),
                ok: true,
                done: true,
            }));
            app.transcript_mut().push(Entry::assistant("REPLY"));
            let head = app.transcript()[0].id();

            // The background of each rendered row, in chunk order.
            let backgrounds = |chunks: Vec<Chunk<'_>>| -> Vec<Vec<Option<Color>>> {
                chunks
                    .iter()
                    .map(|chunk| {
                        chunk
                            .rows
                            .rows()
                            .iter()
                            .map(|row| row.spans.iter().find_map(|span| span.style.bg))
                            .collect()
                    })
                    .collect()
            };
            let section_bg = app.theme.activity_bg;
            let page = app.theme.background.unwrap_or(Color::Reset);
            assert_ne!(
                section_bg, page,
                "{theme_name}: apart from the transcript page"
            );
            assert_ne!(section_bg, Color::Reset, "{theme_name}: names a surface");
            assert_ne!(
                section_bg, app.theme.user_bg,
                "{theme_name}: apart from a tool call's own block"
            );
            assert_ne!(
                section_bg, app.theme.command_bg,
                "{theme_name}: apart from the command block"
            );

            // Collapsed: the summary line sits on the page, as it did before
            // the section had a surface of its own.
            let (chunks, _, _) = test_transcript_chunks!(&mut app, 80);
            let here = backgrounds(chunks);
            assert_eq!(here[0].len(), 3, "{theme_name}: the summary block");
            assert!(
                here[0].iter().all(|bg| *bg == Some(Color::Reset)),
                "{theme_name}: a collapsed summary keeps the page: {:?}",
                here[0]
            );

            // Listed: summary on the page, then every row of the region — the
            // member rows and the blank gap rows between and after them — on
            // the section's surface, and the reply back on the page.
            app.active_tool_groups_mut().insert(head);
            app.invalidate_transcript_view();
            let (chunks, _, _) = test_transcript_chunks!(&mut app, 80);
            let here = backgrounds(chunks);
            assert!(
                here[0].iter().all(|bg| *bg == Some(Color::Reset)),
                "{theme_name}: the listed summary still reads on the page: {:?}",
                here[0]
            );
            assert_eq!(
                here.len(),
                6,
                "{theme_name}: summary, two rows, two gaps, reply"
            );
            for (chunk, rows) in here.iter().enumerate().take(5).skip(1) {
                assert!(
                    rows.iter().all(|bg| *bg == Some(section_bg)),
                    "{theme_name}: chunk {chunk} of the expanded section wears the \
                     section surface {section_bg:?}, not {:?}",
                    rows
                );
            }
            assert!(
                here[5].iter().all(|bg| *bg == Some(Color::Reset)),
                "{theme_name}: the reply outside the section stays on the page: {:?}",
                here[5]
            );
        }
    }

    /// A member body opened under a listed section's row wears the section's
    /// surface too — a thought's full text and a tool call's output alike — not
    /// the block background each wears on its own (the page for a thought, the
    /// prompt's surface for a tool call), so the expanded region reads as one
    /// block from the first member row to the last gap row.
    #[test]
    fn an_open_member_body_wears_the_section_surface_not_its_own_block() {
        use ratatui::style::Color;

        for theme_name in ["tokyonight", "claude"] {
            clear_transcript_cache();
            let (_tmp, mut app) = test_app();
            app.theme =
                crate::theme::Theme::load(Some(theme_name), hrdr_app::ColorDepth::TrueColor);
            app.transcript_mut().clear();
            app.thinking = false;
            let thought = Entry::now(EntryKind::Reasoning {
                text: "THOUGHT-BODY".into(),
                took_ms: Some(5_000),
            });
            let thought_id = thought.id();
            app.transcript_mut().push(thought);
            let tool = Entry::now(EntryKind::Tool {
                id: "c1".into(),
                name: "shell".into(),
                args: r#"{"command":"ls"}"#.into(),
                result: "TOOL-OUTPUT".into(),
                ok: true,
                done: true,
            });
            let tool_id = tool.id();
            app.transcript_mut().push(tool);
            let head = app.transcript()[0].id();
            app.active_tool_groups_mut().insert(head);
            app.open_entries.insert(thought_id);
            app.open_entries.insert(tool_id);
            app.invalidate_transcript_view();

            let section_bg = app.theme.activity_bg;
            let page = app.theme.background.unwrap_or(Color::Reset);
            assert_ne!(section_bg, page, "{theme_name}: apart from the page");
            assert_ne!(section_bg, Color::Reset, "{theme_name}: names a surface");
            assert_ne!(
                section_bg, app.theme.user_bg,
                "{theme_name}: apart from the tool call's own block surface"
            );

            let (chunks, _, _) = test_transcript_chunks!(&mut app, 80);
            let rendered: Vec<(Vec<String>, Vec<Option<Color>>)> = chunks
                .iter()
                .map(|chunk| {
                    let rows = chunk.rows.rows();
                    (
                        rows.iter().map(ToString::to_string).collect(),
                        rows.iter()
                            .map(|row| row.spans.iter().find_map(|span| span.style.bg))
                            .collect(),
                    )
                })
                .collect();
            assert_eq!(
                rendered.len(),
                7,
                "{theme_name}: summary, thought row and body, gap, tool row and \
                 body, trailing gap"
            );
            assert!(
                rendered[0].1.iter().all(|bg| *bg == Some(Color::Reset)),
                "{theme_name}: the summary stays on the page: {:?}",
                rendered[0].1
            );
            for (chunk, (text, bgs)) in rendered.iter().enumerate().skip(1) {
                assert!(
                    bgs.iter().all(|bg| *bg == Some(section_bg)),
                    "{theme_name}: chunk {chunk} of the expanded region wears the \
                     section surface {section_bg:?}, not {bgs:?}: {text:?}"
                );
            }
            let thought_body = rendered[2].0.join("\n");
            assert!(
                thought_body.contains("THOUGHT-BODY"),
                "{theme_name}: the open thought body renders in the region: \
                 {thought_body}"
            );
            let tool_body = rendered[5].0.join("\n");
            assert!(
                tool_body.contains("TOOL-OUTPUT"),
                "{theme_name}: the open call's output renders in the region: \
                 {tool_body}"
            );
        }
    }

    /// An open thought body inside a listed section renders its inline code
    /// span on the surface the renderer lifts the section's background to, not
    /// on the page's: the span follows the body it sits in.
    #[test]
    fn an_open_thoughts_code_span_lifts_the_section_surface() {
        use ratatui::style::Color;

        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.thinking = false;
        let thought = Entry::now(EntryKind::Reasoning {
            text: "a `SPAN` in the thought".into(),
            took_ms: Some(1_000),
        });
        let thought_id = thought.id();
        app.transcript_mut().push(thought);
        let head = app.transcript()[0].id();
        app.active_tool_groups_mut().insert(head);
        app.open_entries.insert(thought_id);
        app.invalidate_transcript_view();

        let section_bg = app.theme.activity_bg;
        assert_ne!(section_bg, Color::Reset, "the section names a surface");
        let (chunks, _, _) = test_transcript_chunks!(&mut app, 80);
        let mut code_bg = None;
        for chunk in &chunks {
            for row in chunk.rows.rows().iter() {
                for span in &row.spans {
                    if span.content.trim() == "SPAN" {
                        code_bg = span.style.bg;
                    }
                }
            }
        }
        let code_bg = code_bg.unwrap_or_else(|| panic!("the thought's code span renders"));
        assert_eq!(
            code_bg,
            crate::theme::lighten_block_bg(section_bg),
            "the code span lifts the section's surface"
        );
        assert_ne!(
            code_bg,
            crate::theme::lighten_block_bg(Color::Reset),
            "not the page's lifted surface"
        );
    }

    /// A block that renders no rows (a stale descriptor) is transparent to the
    /// gap-row ownership: the page blocks on either side keep exactly one blank
    /// row between them, as they did before, whichever of them is the summary.
    /// The compact style keeps none there either.
    #[test]
    fn a_zero_row_summary_block_does_not_swallow_the_gap_row() {
        use ratatui::style::Color;

        let (_tmp, mut app) = test_app();
        let block = |idx: usize, role: BlockRole, rows: Vec<Line<'static>>| PendingBlock {
            idx,
            kind: BlockKind::Assistant,
            role,
            body: BodySource::Cached(Rc::new(rows)),
            lent: Vec::new(),
            body_key: (idx as u64, 10, false, false, false),
            hit_target: None,
            msgs: 0,
        };
        let text = || vec![Line::from(Span::raw("x"))];
        let gap_between = |app: &mut App, blocks: Vec<FinalizedBlock>| -> (Vec<String>, usize) {
            let assembly = TranscriptAssembly {
                blocks,
                leading_msgs: Vec::new(),
                panel_above: None,
                user_msgs: Vec::new(),
            };
            let (chunks, _, _) = materialize_transcript(&assembly, app, 10);
            let rows: Vec<String> = chunks
                .iter()
                .flat_map(|c| {
                    let chunk_rows = c.rows.rows();
                    chunk_rows
                        .iter()
                        .map(|row| row.to_string().trim().to_string())
                        .collect::<Vec<_>>()
                })
                .collect();
            let x_rows: Vec<usize> = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.as_str() == "x")
                .map(|(i, _)| i)
                .collect();
            assert_eq!(x_rows.len(), 2, "both page blocks rendered: {rows:?}");
            (rows, x_rows[1] - x_rows[0] - 1)
        };

        for (style, expected_gap) in [(LayoutStyle::Comfy, 1usize), (LayoutStyle::Compact, 0usize)]
        {
            app.layout = style;
            clear_transcript_cache();

            // text → zero-row summary → text
            let (rows, gap) = gap_between(
                &mut app,
                vec![
                    FinalizedBlock {
                        block: block(0, BlockRole::ModelText, text()),
                        next_bg: Some(Color::Reset),
                        next_list_gap: false,
                    },
                    FinalizedBlock {
                        block: block(1, BlockRole::Summary, Vec::new()),
                        next_bg: Some(Color::Reset),
                        next_list_gap: false,
                    },
                    FinalizedBlock {
                        block: block(2, BlockRole::ModelText, text()),
                        next_bg: None,
                        next_list_gap: false,
                    },
                ],
            );
            assert_eq!(
                gap, expected_gap,
                "{style:?}: text → zero-row summary → text: {rows:?}"
            );

            // summary → zero-row untinted text → text: the summary's bottom pad
            // is the gap and the follower still drops its top pad (in comfy).
            let (rows, gap) = gap_between(
                &mut app,
                vec![
                    FinalizedBlock {
                        block: block(0, BlockRole::Summary, text()),
                        next_bg: Some(Color::Reset),
                        next_list_gap: false,
                    },
                    FinalizedBlock {
                        block: block(1, BlockRole::ModelText, Vec::new()),
                        next_bg: Some(Color::Reset),
                        next_list_gap: false,
                    },
                    FinalizedBlock {
                        block: block(2, BlockRole::ModelText, text()),
                        next_bg: None,
                        next_list_gap: false,
                    },
                ],
            );
            assert_eq!(
                gap, expected_gap,
                "{style:?}: summary → zero-row text → text: {rows:?}"
            );
        }
    }

    /// The compact style is the comfy line up with its blank pad rows and
    /// tinted-tinted separators taken out: the same text, wrapped at the same
    /// width, in strictly fewer rows.
    #[test]
    fn compact_draws_the_same_text_and_wrap_width_in_fewer_rows() {
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::user("PROMPT_TEXT"));
        app.transcript_mut().push(Entry::now(EntryKind::Tool {
            id: "c1".into(),
            name: "shell".into(),
            args: r#"{"command":"ls"}"#.into(),
            result: "RES".into(),
            ok: true,
            done: true,
        }));
        app.transcript_mut().push(Entry::assistant(
            "LONG_REPLY that wraps over more than one row at this width",
        ));

        let rows = |app: &mut App, style: LayoutStyle| -> Vec<String> {
            clear_transcript_cache();
            app.layout = style;
            let (chunks, _, _) = test_transcript_chunks!(app, 32);
            chunks
                .iter()
                .flat_map(|c| {
                    c.rows
                        .rows()
                        .iter()
                        .map(|row| row.to_string())
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        // A row's text with the block's padding and left bar trimmed away: a
        // blank pad row trims to nothing, a content row keeps its text.
        let content = |rows: &[String]| -> Vec<String> {
            rows.iter()
                .map(|row| row.trim().trim_start_matches('┃').trim().to_string())
                .filter(|row| !row.is_empty())
                .collect()
        };

        let comfy = rows(&mut app, LayoutStyle::Comfy);
        let compact = rows(&mut app, LayoutStyle::Compact);

        let comfy_text = content(&comfy);
        let compact_text = content(&compact);
        assert!(
            compact_text.len() > 3,
            "the transcript wraps over several rows: {compact_text:?}"
        );
        assert_eq!(
            compact_text, comfy_text,
            "the compact style keeps the text and the wrap width of comfy"
        );
        assert!(
            compact.len() < comfy.len(),
            "compact is strictly shorter: {} vs {} rows",
            compact.len(),
            comfy.len()
        );
        assert_eq!(
            compact_text.len(),
            compact.len(),
            "every compact row carries text — no blank pad row or separator: {compact:?}"
        );
    }

    /// A turn's lent stats line closes the blank row under its text in the
    /// compact style: the block is the reply row and the stats row alone, with
    /// nothing between them and nothing around them. Comfy keeps the existing
    /// layout — top pad, reply, the stats line's own blank row, the stats line,
    /// bottom pad.
    #[test]
    fn compact_closes_the_blank_row_above_a_lent_stats_line() {
        let (_tmp, mut app) = test_app();
        app.transcript_mut().clear();
        app.transcript_mut().push(Entry::assistant("REPLY_TEXT"));
        app.transcript_mut().push(Entry::stats("1.2s · 100 tok"));

        let rows = |app: &mut App, style: LayoutStyle| -> Vec<String> {
            clear_transcript_cache();
            app.layout = style;
            let (chunks, _, _) = test_transcript_chunks!(app, 40);
            chunks
                .iter()
                .flat_map(|c| {
                    c.rows
                        .rows()
                        .iter()
                        .map(|row| row.to_string().trim().to_string())
                        .collect::<Vec<_>>()
                })
                .collect()
        };

        let comfy = rows(&mut app, LayoutStyle::Comfy);
        assert_eq!(
            comfy.len(),
            5,
            "top pad + reply + the stats line's blank row + stats line + bottom pad: {comfy:?}"
        );
        assert!(comfy[1].contains("REPLY_TEXT"), "{comfy:?}");
        assert!(
            comfy[2].is_empty(),
            "the stats line sits a blank row below the turn: {comfy:?}"
        );
        assert!(comfy[3].contains("1.2s"), "{comfy:?}");

        // The stats line fits one row, so compact is the reply row and the
        // stats row: the comfy rows with its pads and the lent blank closed.
        let compact = rows(&mut app, LayoutStyle::Compact);
        assert_eq!(
            compact,
            [comfy[1].clone(), comfy[3].clone()],
            "comfy: {comfy:?}"
        );
    }
}

#[cfg(test)]
mod block_tests {
    use super::*;

    use crate::app::LayoutStyle;
    use crate::ui::{
        BLOCK_PAD_X,
        BORDER_BAR,
        layout_pad,
        render_block_padded,
    };

    /// A one-content-row block of `kind`, rendered fresh (never cached, so these
    /// tests can't serve each other's rows out of the thread-local cache).
    fn test_block(kind: BlockKind) -> PendingBlock {
        test_block_with_role(kind, BlockRole::Other)
    }

    /// A one-content-row block `kind` with the given vertical-pad role.
    fn test_block_with_role(kind: BlockKind, role: BlockRole) -> PendingBlock {
        PendingBlock {
            idx: 0,
            kind,
            role,
            body: BodySource::Cached(Rc::new(vec![Line::from(Span::raw("x"))])),
            lent: Vec::new(),
            body_key: (0, 10, false, false, false),
            hit_target: None,
            msgs: 0,
        }
    }

    /// The rows a list of chunks paints, in order.
    fn flatten(chunks: &[Chunk]) -> Vec<Line<'static>> {
        chunks
            .iter()
            .flat_map(|c| c.rows.rows().iter().cloned().collect::<Vec<_>>())
            .collect()
    }

    /// The gap between two blocks, for every pairing of tinted / untinted and
    /// summary / model-text roles, in both layout styles.
    ///
    /// In the comfy style each block carries a blank padded row above and below,
    /// so a naive concatenation always yields two blank rows between them. The
    /// rule tunes that: a separator is added between two tinted blocks (whose
    /// pads carry their backgrounds and would otherwise merge into one slab),
    /// and one pad is dropped between two untinted ones (two plain blanks is one
    /// too many). A summary line owns that one remaining row as its bottom pad,
    /// so the untinted block after it drops its top pad instead.
    ///
    /// The compact style has none of those rows: no pad, no separator, whatever
    /// the two surfaces are.
    #[test]
    fn the_gap_between_blocks_depends_on_both_backgrounds() {
        let theme = Theme::default();
        // A tinted kind without a left bar, so a content row is exactly "x".
        let tinted = BlockKind::Command;
        let plain = BlockKind::Assistant; // Color::Reset
        assert_ne!(tinted.bg(&theme), Color::Reset);
        assert!(tinted.border(&theme).is_none());
        assert_eq!(plain.bg(&theme), Color::Reset);

        // Paint `first`, then `second`, and count the blank rows between their
        // one content row each. Returns the gap and how many chunks the pair
        // painted (a separator is a chunk of its own, so the count catches one
        // that emitted no rows would not).
        let paint = |style: LayoutStyle,
                     first: (BlockKind, BlockRole),
                     second: Option<(BlockKind, BlockRole)>|
         -> (usize, usize) {
            let mut chunks = Vec::new();
            let mut starts = Vec::new();
            let prev_summary = first.0.bg(&theme) == Color::Reset && first.1 == BlockRole::Summary;
            flush(
                &mut chunks,
                &mut starts,
                Some(&test_block_with_role(first.0, first.1)),
                Neighbours {
                    prev_gap_row: false,
                    next_list_gap: false,
                    next_bg: second.map(|(k, _)| k.bg(&theme)),
                },
                10,
                BlockChrome {
                    theme: &theme,
                    style,
                    viewport_rows: 24,
                },
                DynamicFrame {
                    app: None,
                    now: jiff::Timestamp::now(),
                    spinner: SPINNER[0],
                },
            );
            let after_first: usize = chunks.iter().map(|c| c.rows.height()).sum();
            if let Some((kind, role)) = second {
                flush(
                    &mut chunks,
                    &mut starts,
                    Some(&test_block_with_role(kind, role)),
                    Neighbours {
                        prev_gap_row: prev_summary,
                        next_list_gap: false,
                        next_bg: None,
                    },
                    10,
                    BlockChrome {
                        theme: &theme,
                        style,
                        viewport_rows: 24,
                    },
                    DynamicFrame {
                        app: None,
                        now: jiff::Timestamp::now(),
                        spinner: SPINNER[0],
                    },
                );
            }
            let out = flatten(&chunks);
            // Rows after the first block's content row, before the second's.
            let content = |l: &Line<'_>| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
                    .trim()
                    .to_string()
            };
            let first_content = out.iter().position(|l| content(l) == "x").unwrap();
            let next_content = out
                .iter()
                .skip(after_first)
                .position(|l| content(l) == "x")
                .map(|i| i + after_first)
                .unwrap_or(out.len());
            (next_content - first_content - 1, chunks.len())
        };
        let gap = |style, first, second| paint(style, first, second).0;
        let tinted = (tinted, BlockRole::Other);
        let text = (plain, BlockRole::ModelText);
        let summary = (plain, BlockRole::Summary);
        let pairs = [
            (tinted, tinted),
            (text, text),
            (summary, text),
            (text, summary),
            (summary, summary),
            (tinted, text),
            (text, tinted),
            (summary, tinted),
            (tinted, summary),
        ];

        let comfy = LayoutStyle::Comfy;
        // tinted → tinted: bottom pad + separator + top pad.
        assert_eq!(
            gap(comfy, tinted, Some(tinted)),
            3,
            "two tinted blocks merge without a separator"
        );
        assert_eq!(
            paint(comfy, tinted, Some(tinted)).1,
            3,
            "the separator is a chunk of its own in the comfy style"
        );
        // untinted → untinted: one pad is dropped.
        assert_eq!(gap(comfy, text, Some(text)), 1, "a thought and its output");
        assert_eq!(
            gap(comfy, summary, Some(text)),
            1,
            "a summary keeps its bottom pad and the text drops its top pad"
        );
        assert_eq!(
            gap(comfy, text, Some(summary)),
            1,
            "a summary after model text keeps its top pad"
        );
        assert_eq!(
            gap(comfy, summary, Some(summary)),
            1,
            "two summaries keep one gap row"
        );
        // Mixed: the two pads already read as one gap.
        assert_eq!(gap(comfy, tinted, Some(text)), 2, "tinted → untinted");
        assert_eq!(gap(comfy, text, Some(tinted)), 2, "untinted → tinted");
        assert_eq!(gap(comfy, summary, Some(tinted)), 2, "summary → tinted");
        assert_eq!(gap(comfy, tinted, Some(summary)), 2, "tinted → summary");

        // Nothing follows: neither kind trails a separator of its own. The blank
        // row between the transcript and the input pane is the layout's, not the
        // last block's — so a tinted block ends flush with its own bottom pad.
        let trailing = |style: LayoutStyle, kind: BlockKind| -> (usize, usize) {
            let mut chunks = Vec::new();
            let mut starts = Vec::new();
            flush(
                &mut chunks,
                &mut starts,
                Some(&test_block(kind)),
                Neighbours {
                    prev_gap_row: false,
                    next_list_gap: false,
                    next_bg: None,
                },
                10,
                BlockChrome {
                    theme: &theme,
                    style,
                    viewport_rows: 24,
                },
                DynamicFrame {
                    app: None,
                    now: jiff::Timestamp::now(),
                    spinner: SPINNER[0],
                },
            );
            (
                flatten(&chunks).len() - 1 - usize::from(layout_pad(style).top),
                chunks.len(),
            )
        };
        assert_eq!(trailing(comfy, tinted.0), (1, 1), "bottom pad only");
        assert_eq!(trailing(comfy, plain), (1, 1), "bottom pad only");
        assert_eq!(
            gap(comfy, summary, None),
            1,
            "a trailing summary keeps its bottom pad"
        );

        // Compact: every pair sits flush — no pad row, no separator — and a
        // block trails nothing.
        let compact = LayoutStyle::Compact;
        for (first, second) in pairs {
            assert_eq!(
                gap(compact, first, Some(second)),
                0,
                "{first:?} → {second:?} has no blank row in the compact style"
            );
            assert_eq!(
                paint(compact, first, Some(second)).1,
                2,
                "{first:?} → {second:?} emits no separator chunk in the compact style"
            );
        }
        assert_eq!(
            trailing(compact, tinted.0),
            (0, 1),
            "no trailing pad row in the compact style"
        );
        assert_eq!(trailing(compact, plain), (0, 1));
        assert_eq!(gap(compact, summary, None), 0);
    }

    /// The rows a one-content-row block paints: trimmed, in order.
    fn rows_of(
        block: PendingBlock,
        prev_summary: bool,
        next_bg: Option<Color>,
        style: LayoutStyle,
    ) -> Vec<String> {
        let theme = Theme::default();
        let mut chunks = Vec::new();
        let mut starts = Vec::new();
        flush(
            &mut chunks,
            &mut starts,
            Some(&block),
            Neighbours {
                prev_gap_row: prev_summary,
                next_list_gap: false,
                next_bg,
            },
            10,
            BlockChrome {
                theme: &theme,
                style,
                viewport_rows: 24,
            },
            DynamicFrame {
                app: None,
                now: jiff::Timestamp::now(),
                spinner: SPINNER[0],
            },
        );
        chunks[0]
            .rows
            .rows()
            .iter()
            .map(|line| line.to_string().trim().to_string())
            .collect()
    }

    /// A summary line owns the gap row below it: its chunk ends with the pad
    /// row, and the model text after it starts with its text. Two summaries in
    /// a row keep one gap row, owned by the upper one. In the compact style
    /// every block is its content row alone, whichever role it plays.
    #[test]
    fn a_summary_line_owns_the_gap_row_below_it() {
        let comfy = LayoutStyle::Comfy;
        let summary = |prev_summary, next_bg| {
            rows_of(
                test_block_with_role(BlockKind::Assistant, BlockRole::Summary),
                prev_summary,
                next_bg,
                comfy,
            )
        };
        let text = |prev_summary, next_bg| {
            rows_of(
                test_block_with_role(BlockKind::Assistant, BlockRole::ModelText),
                prev_summary,
                next_bg,
                comfy,
            )
        };

        // After a tinted block, or as the first block: top pad, text, bottom pad.
        assert_eq!(summary(false, Some(Color::Reset)), ["", "x", ""]);
        // The model text after a summary drops its top pad; its trailing pad
        // stays while a non-untinted block follows.
        assert_eq!(text(true, Some(Color::Blue)), ["x", ""]);
        // Another summary after a summary: the upper one kept the gap row.
        assert_eq!(summary(true, Some(Color::Reset)), ["x", ""]);
        // Model text after model text keeps its top pad and drops its bottom.
        assert_eq!(text(false, Some(Color::Reset)), ["", "x"]);
        // Non-summary blocks keep their own bottom pad against a tinted follower.
        assert_eq!(text(false, Some(Color::Blue)), ["", "x", ""]);

        // Compact: the role and the neighbours change nothing — the block is
        // its content row alone in every combination.
        let compact = LayoutStyle::Compact;
        for role in [BlockRole::Summary, BlockRole::ModelText, BlockRole::Other] {
            for prev_summary in [false, true] {
                for next_bg in [None, Some(Color::Reset), Some(Color::Blue)] {
                    assert_eq!(
                        rows_of(
                            test_block_with_role(BlockKind::Assistant, role),
                            prev_summary,
                            next_bg,
                            compact
                        ),
                        ["x"],
                        "{role:?}, prev_summary={prev_summary}, next_bg={next_bg:?}"
                    );
                }
            }
        }
    }

    /// The compact style keeps the block's horizontal padding, background and
    /// left bar, and wraps its body at the same width the comfy style does: it
    /// drops blank pad rows and nothing else.
    #[test]
    fn a_compact_block_keeps_the_side_padding_the_bar_and_the_wrap_width() {
        let theme = Theme::default();
        let body = vec![Line::from(Span::raw(
            "the quick brown fox jumps over the lazy dog",
        ))];
        let width = 20;
        let rows = |style: LayoutStyle| {
            render_block_padded(
                body.clone(),
                width,
                theme.user_bg,
                Some(theme.prompt_border),
                layout_pad(style),
            )
        };
        let comfy = rows(LayoutStyle::Comfy);
        let compact = rows(LayoutStyle::Compact);

        // Comfy is the padded chrome: a blank row above and below the body.
        let pad_row = |line: &Line<'_>| {
            line.to_string()
                .trim()
                .trim_start_matches(BORDER_BAR)
                .trim()
                .is_empty()
        };
        assert_eq!(comfy.len(), compact.len() + 2);
        assert!(pad_row(&comfy[0]), "top pad row");
        assert!(pad_row(&comfy[comfy.len() - 1]), "bottom pad row");

        // Compact is the comfy rows minus their pad rows, byte for byte: the
        // same wrapped text, the same padding, the same bar, the same bg.
        let body_rows = &comfy[1..comfy.len() - 1];
        assert_eq!(compact.len(), body_rows.len());
        for (padded, flush) in body_rows.iter().zip(&compact) {
            assert_eq!(padded, flush, "the compact row is the comfy body row");
            let text = flush.to_string();
            assert!(
                text.starts_with(&format!("{}{}", BORDER_BAR, " ".repeat(BLOCK_PAD_X - 1))),
                "the left bar and padding stay: {text:?}"
            );
            assert_eq!(
                flush.spans.iter().map(Span::width).sum::<usize>(),
                width,
                "every row still fills the block width"
            );
        }
        // The body actually wrapped (so the comparison above proved the wrap
        // width, not just a single row that fits).
        assert!(
            compact.len() > 1,
            "the body wraps at the block's inner width: {compact:?}"
        );

        // A plain assistant block (untinted, no bar) keeps its padding too.
        let plain =
            |style| render_block_padded(body.clone(), width, Color::Reset, None, layout_pad(style));
        let comfy = plain(LayoutStyle::Comfy);
        let compact = plain(LayoutStyle::Compact);
        assert_eq!(compact, comfy[1..comfy.len() - 1]);
    }

    /// `flush` still records which chunk a block's messages start at and, for a
    /// tool call, which chunk a click can land on — even as the gap rules shift
    /// rows around.
    #[test]
    fn flush_records_message_starts_and_tool_chunks() {
        let theme = Theme::default();
        let mut chunks = vec![separator()]; // something already painted
        let mut starts = Vec::new();
        let mut block = test_block(BlockKind::Tool);
        block.hit_target = Some(crate::ui::ChunkTarget::Entry(7));
        block.msgs = 2; // a block carrying a borrowed assistant label
        flush(
            &mut chunks,
            &mut starts,
            Some(&block),
            Neighbours {
                prev_gap_row: false,
                next_list_gap: false,
                next_bg: None,
            },
            10,
            BlockChrome {
                theme: &theme,
                style: LayoutStyle::Comfy,
                viewport_rows: 24,
            },
            DynamicFrame {
                app: None,
                now: jiff::Timestamp::now(),
                spinner: SPINNER[0],
            },
        );
        assert_eq!(starts, vec![1, 1], "both messages start at the block");
        let tools: Vec<_> = chunks
            .iter()
            .enumerate()
            .filter_map(|(i, c)| c.hit_target.map(|target| (i, target)))
            .collect();
        assert_eq!(
            tools,
            vec![(1, crate::ui::ChunkTarget::Entry(7))],
            "the tool block is chunk 1"
        );
        assert!(chunks[1].rows.height() > 1, "the tool block spans rows");
    }
}
