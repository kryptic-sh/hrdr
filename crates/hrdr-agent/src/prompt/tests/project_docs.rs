//! Loading `AGENTS.md` files: candidates, the size cap and the ignore marker.

use super::*;

#[test]
fn gather_agent_docs_loads_the_cwds_own_file() {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let mut f = std::fs::File::create(proj.join("AGENTS.md")).unwrap();
    writeln!(f, "Project-level").unwrap();

    // No env mutation: `gather_agent_docs` collects *all* docs (project +
    // any global), and we only assert the project one was picked up from the
    // working directory — true regardless of the machine's global files. Mutating
    // HOME/XDG here used to race concurrent tests (`set_var` is process-wide
    // and unsafe under any parallel getenv), a source of CI-only flakes.
    let docs = gather_agent_docs(&proj, ProjectInstructions::Load)
        .project
        .unwrap();
    assert!(says(&docs, "Project-level"));
}

/// The global branch's candidate order is hrdr → agents → opencode →
/// `.claude/CLAUDE.md`, and only the roots supplied produce a candidate.
#[test]
fn global_doc_candidates_are_in_priority_order() {
    let root = std::path::Path::new("/tmp/roots");
    let paths = candidate_global_docs(
        Some(root.join("hrdr")),
        Some(root.join("agents")),
        Some(root.join("opencode")),
        Some(root.join("home")),
    );
    assert_eq!(
        paths,
        vec![
            root.join("hrdr").join(AGENTS_FILE),
            root.join("agents").join(AGENTS_FILE),
            root.join("opencode").join(AGENTS_FILE),
            root.join("home").join(".claude/CLAUDE.md"),
        ]
    );
    // An unresolvable root contributes no candidate, without shifting the
    // order of the ones that do.
    assert_eq!(
        candidate_global_docs(None, Some(root.join("agents")), None, None),
        vec![root.join("agents").join(AGENTS_FILE)]
    );
}

/// The first *existing* global candidate wins, and an oversized one is
/// reported and not injected — the same cap the project path enforces.
/// Driven through the explicit-candidates seam so no process-wide env is
/// mutated.
#[test]
fn the_global_doc_branch_takes_the_first_existing_candidate() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let candidates = candidate_global_docs(
        Some(root.join("hrdr")),
        Some(root.join("agents")),
        Some(root.join("opencode")),
        Some(root.join("home")),
    );
    for path in &candidates {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    }

    // Only the later candidates exist at first.
    std::fs::write(&candidates[2], "opencode global").unwrap();
    std::fs::write(&candidates[3], "claude global").unwrap();
    let docs = gather_agent_docs_with(root, ProjectInstructions::Skip, &candidates);
    let global = docs.global.as_deref().expect("a global doc is loaded");
    assert!(says(global, "opencode global"), "{global}");
    assert!(!says(global, "claude global"), "{global}");
    assert!(docs.skipped.is_empty(), "{:?}", docs.skipped);
    assert!(docs.project.is_none());

    // Now the highest-priority candidate exists too, and wins.
    std::fs::write(&candidates[0], "hrdr global").unwrap();
    let docs = gather_agent_docs_with(root, ProjectInstructions::Skip, &candidates);
    let global = docs.global.as_deref().expect("a global doc is loaded");
    assert!(says(global, "hrdr global"), "{global}");
    assert!(!says(global, "opencode global"), "{global}");

    // An oversized winner is skipped (and reported) rather than injected,
    // which is the case the per-file cap exists for.
    std::fs::write(&candidates[0], "x".repeat(140 * 1024)).unwrap();
    let docs = gather_agent_docs_with(root, ProjectInstructions::Skip, &candidates);
    assert!(docs.global.is_none(), "{:?}", docs.global);
    assert!(
        docs.skipped
            .iter()
            .any(|s| s.path == candidates[0] && s.reason == AgentDocSkip::TooLarge),
        "{:?}",
        docs.skipped
    );
}

/// An `AGENTS.md` over the per-file cap is skipped — and **says so**.
///
/// It used to vanish without a word: the file was on disk, hrdr stat'd it, and
/// the agent then behaved exactly as though the project had no instructions,
/// including when asked whether it had read them. The owner's shared
/// `AGENTS.md` is 68,457 bytes: the old 64 KiB cap skipped a file already in
/// use, which is why the cap is now 128 KiB.
#[test]
fn an_oversized_agents_md_is_reported_not_silently_dropped() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let big = proj.join(AGENTS_FILE);
    // Comfortably over the 128 KiB per-file cap.
    std::fs::write(&big, format!("Use tabs.\n{}", "x".repeat(140 * 1024))).unwrap();

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    // Still not loaded — the cap does its job …
    assert!(
        !docs
            .project
            .as_deref()
            .unwrap_or_default()
            .contains("Use tabs."),
        "an over-cap file must not be loaded"
    );
    // … and now the drop is on the record, by path, with its size and the cap
    // that dropped it.
    let rec = docs
        .skipped
        .iter()
        .find(|s| s.path == big)
        .unwrap_or_else(|| panic!("the skipped file must be recorded: {:?}", docs.skipped));
    assert_eq!(rec.reason, AgentDocSkip::TooLarge);
    assert!(rec.bytes > MAX_AGENTS_FILE_BYTES, "{}", rec.bytes);
    let notice = rec.notice(false);
    assert!(notice.contains(&big.display().to_string()), "{notice}");
    // No marker, so the whole trimmed file is the injected part: the notice
    // must state that exact size — "Use tabs.\n" plus 140 KiB of `x`.
    let file_len = std::fs::metadata(&big).unwrap().len();
    assert_eq!(file_len, 10 + 140 * 1024, "the size the notice must state");
    assert!(
        says(&notice, &format!("({file_len} bytes would be injected)")),
        "the size, exactly: {notice}"
    );
    assert!(says(&notice, "128 KiB per-file cap"), "{notice}");
    assert!(
        says(&notice, "NOT in the prompt"),
        "the consequence has to be spelled out, not implied: {notice}"
    );
}

/// The notice names the file it actually skipped, by its own file name — and
/// falls back to the standard one for a path with no file name. A hardcoded
/// `AGENTS.md` would point a global `CLAUDE.md` skip at a file that isn't
/// there.
#[test]
fn a_skip_notice_names_the_file_it_skipped() {
    let claude = SkippedAgentDoc {
        path: std::path::PathBuf::from("/home/u/.claude/CLAUDE.md"),
        bytes: MAX_AGENTS_FILE_BYTES + 1,
        reason: AgentDocSkip::TooLarge,
    };
    assert!(
        claude.notice(false).starts_with("CLAUDE.md at "),
        "{}",
        claude.notice(false)
    );

    let nameless = SkippedAgentDoc {
        path: std::path::PathBuf::from(".."),
        bytes: MAX_AGENTS_FILE_BYTES + 1,
        reason: AgentDocSkip::TooLarge,
    };
    assert!(
        nameless.notice(false).starts_with("AGENTS.md at "),
        "{}",
        nameless.notice(false)
    );
}

/// The cap is on what hrdr would **inject** — the part above the marker —
/// not on the file's size on disk.
///
/// A global `AGENTS.md` shared with harnesses that do not ship hrdr's rules
/// carries most of its bytes below the marker. Measuring the file instead of
/// the injected part skips it whole and tells the operator to trim a file
/// that is already far under the cap by the only measure that matters.
#[test]
fn an_agents_md_is_capped_on_injected_bytes_not_file_size() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);
    // A short part above the marker, and a file far over the cap on disk.
    std::fs::write(
        &path,
        format!(
            "Use tabs.\n{AGENTS_IGNORE_MARKER}\n{}",
            "x".repeat(70 * 1024)
        ),
    )
    .unwrap();

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    let project = docs
        .project
        .as_deref()
        .unwrap_or_else(|| panic!("a short injected part must load: {:?}", docs.skipped));
    assert!(says(project, "Use tabs."), "{project}");
    assert!(
        !project.contains('x'),
        "everything below the marker stays out: {project}"
    );
    assert!(
        !docs.skipped.iter().any(|s| s.path == path),
        "the injected part is inside the cap, whatever the file weighs: {:?}",
        docs.skipped
    );
}

/// CRLF is normal on Windows and both section builders normalise it before
/// the prompt sees the text, so the cap is on the normalised part: a file
/// over the cap on disk loads when its injected part is under it, and the
/// recorded amount is what the prompt receives.
#[test]
fn a_crlf_file_is_capped_on_its_normalised_injected_part() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);

    // 96,003 raw bytes, 64,003 after CRLF normalisation: inside the cap.
    let loads = format!("{}end", "x\r\n".repeat(32_000));
    std::fs::write(&path, &loads).unwrap();
    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    let expected = format!("{}end", "x\n".repeat(32_000));
    assert_eq!(
        docs.project.as_deref(),
        Some(expected.as_str()),
        "the prompt gets the normalised part: {:?}",
        docs.skipped
    );
    assert!(
        !docs.skipped.iter().any(|s| s.path == path),
        "a raw file over the cap is not skipped when its part is not: {:?}",
        docs.skipped
    );

    // 132,003 after normalisation: over the cap, reported by that figure.
    std::fs::write(&path, format!("{}end", "x\r\n".repeat(66_000))).unwrap();
    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    let rec = docs
        .skipped
        .iter()
        .find(|s| s.path == path)
        .unwrap_or_else(|| panic!("the file must be recorded: {:?}", docs.skipped));
    assert_eq!(rec.reason, AgentDocSkip::TooLarge);
    assert_eq!(rec.bytes, 132_003);

    // A line ending that repeated `\r\n` -> `\n` collapses more than once:
    // `\r\r\n` is `\r\n` after one replace and `\n` at the fixed point.
    // 100,000 raw bytes reach the prompt as 49,999 after the trim.
    std::fs::write(&path, "a\r\r\n".repeat(25_000)).unwrap();
    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    let project = docs
        .project
        .as_deref()
        .unwrap_or_else(|| panic!("a doubly-converted file must load: {:?}", docs.skipped));
    assert!(!project.contains('\r'), "the prompt's text is CR-free");
    assert_eq!(project, "a\n".repeat(25_000).trim());
    assert!(
        !docs.skipped.iter().any(|s| s.path == path),
        "50,000 normalised bytes are inside the cap: {:?}",
        docs.skipped
    );
}

/// The normaliser is the fixed point of `\r\n` → `\n` in one pass: a run of
/// `\r` before a newline collapses whole, a `\r` elsewhere stays.
#[test]
fn crlf_normalisation_collapses_only_runs_before_a_newline() {
    assert_eq!(normalise_crlf("a\r\nb"), "a\nb");
    assert_eq!(normalise_crlf("a\r\r\nb"), "a\nb");
    assert_eq!(normalise_crlf("a\r\r\r\nb"), "a\nb");
    assert_eq!(normalise_crlf("\r\n"), "\n");
    assert_eq!(normalise_crlf("a\rb"), "a\rb");
    assert_eq!(normalise_crlf("a\r"), "a\r");
    assert_eq!(normalise_crlf("a\r\r\n\r\nb"), "a\n\nb");
    assert_eq!(normalise_crlf("a\n\r\n"), "a\n\n");
    assert_eq!(normalise_crlf("plain"), "plain");
}

/// The cap is exact and inclusive: a file injecting exactly the cap loads,
/// and one byte more is skipped, recording what would have been injected.
#[test]
fn the_injected_cap_is_exact_at_the_boundary() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);

    let exact = "x".repeat(MAX_AGENTS_FILE_BYTES as usize);
    std::fs::write(&path, &exact).unwrap();
    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    assert_eq!(
        docs.project.as_deref(),
        Some(exact.as_str()),
        "exactly the cap is inside it, unaltered: {:?}",
        docs.skipped
    );
    assert!(
        !docs.skipped.iter().any(|s| s.path == path),
        "and is not a skip record: {:?}",
        docs.skipped
    );

    std::fs::write(&path, "x".repeat(MAX_AGENTS_FILE_BYTES as usize + 1)).unwrap();
    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    assert!(
        docs.project.is_none(),
        "one byte over must not load: {:?}",
        docs.project
    );
    let rec = docs
        .skipped
        .iter()
        .find(|s| s.path == path)
        .unwrap_or_else(|| panic!("one byte over must be recorded: {:?}", docs.skipped));
    assert_eq!(rec.reason, AgentDocSkip::TooLarge);
    assert_eq!(rec.bytes, MAX_AGENTS_FILE_BYTES + 1);
    let notice = rec.notice(false);
    // The whole trimmed file is the injected part here — no marker, inside
    // the scan window — so the notice states its exact size, not a rounded
    // approximation in either direction.
    assert!(
        says(&notice, &format!("({} bytes would be injected)", rec.bytes)),
        "a value over the cap must be reported exactly: {notice}"
    );
}

/// A scan window that cuts a multi-byte codepoint must not make a readable
/// file look unreadable: the marker is located in bytes, so only the short
/// part above it is ever decoded.
///
/// The window boundary lands inside one `日` here, below the marker.
#[test]
fn a_multibyte_cut_at_the_scan_window_does_not_skip_a_small_injected_part() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);
    std::fs::write(
        &path,
        format!(
            "Use tabs.\n{AGENTS_IGNORE_MARKER}\n{}{}",
            "a",
            "日".repeat(349_514)
        ),
    )
    .unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 1_048_580);

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    assert_eq!(
        docs.project.as_deref(),
        Some("Use tabs."),
        "the part above the marker must load whatever the window cut: {:?}",
        docs.skipped
    );
    assert!(
        !docs.skipped.iter().any(|s| s.path == path),
        "a readable file must not be skipped: {:?}",
        docs.skipped
    );
}

/// A file larger than the scan window that is nothing but whitespace has no
/// marker in the window, and trims to nothing: it is skipped as unscanned,
/// without a claimed injected amount.
#[test]
fn a_whitespace_only_file_with_no_marker_is_unscanned_without_an_injected_amount() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);
    std::fs::write(&path, " ".repeat(MAX_AGENTS_SCAN_BYTES as usize + 4096)).unwrap();

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    let rec = docs
        .skipped
        .iter()
        .find(|s| s.path == path)
        .unwrap_or_else(|| panic!("the file must be recorded: {:?}", docs.skipped));
    assert_eq!(rec.reason, AgentDocSkip::ScanWindowExceeded, "{rec:?}");
    assert_eq!(rec.bytes, MAX_AGENTS_SCAN_BYTES);
    let notice = rec.notice(false);
    assert!(
        !notice.contains("would be injected"),
        "nothing would be injected from a whitespace-only file: {notice}"
    );
    assert!(!notice.contains("per-file cap"), "{notice}");
    assert!(
        says(
            &notice,
            &format!("among its first {MAX_AGENTS_SCAN_BYTES} bytes")
        ),
        "the window that was read: {notice}"
    );
}

/// A file exactly the size of the scan window is read in full, not cut: a
/// markerless file that size whose content trims short loads instead of
/// being reported as unscanned, exactly as one byte less would.
#[test]
fn an_exact_window_markerless_file_whose_trimmed_content_is_short_loads() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);
    let content = "Use tabs.\n";
    let window = MAX_AGENTS_SCAN_BYTES as usize;
    std::fs::write(
        &path,
        format!("{content}{}", " ".repeat(window - content.len())),
    )
    .unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        MAX_AGENTS_SCAN_BYTES
    );

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    assert_eq!(
        docs.project.as_deref(),
        Some("Use tabs."),
        "an exactly-window file was read in full: {:?}",
        docs.skipped
    );
    assert!(
        !docs.skipped.iter().any(|s| s.path == path),
        "and is not a skip record: {:?}",
        docs.skipped
    );
}

/// A marker line that ends at the file's last byte is a real marker: a file
/// of exactly `MAX + 1` bytes is read in full, so its unterminated final line
/// is complete and the injected prefix above it is known exactly.
#[test]
fn a_marker_line_ending_at_the_file_end_is_found() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);
    std::fs::write(
        &path,
        format!(
            "{}\n{AGENTS_IGNORE_MARKER}",
            "x".repeat(MAX_AGENTS_SCAN_BYTES as usize - 26)
        ),
    )
    .unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        MAX_AGENTS_SCAN_BYTES + 1,
        "the marker line ends exactly at the file's last byte"
    );

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    let rec = docs
        .skipped
        .iter()
        .find(|s| s.path == path)
        .unwrap_or_else(|| panic!("the file must be recorded: {:?}", docs.skipped));
    assert_eq!(rec.reason, AgentDocSkip::TooLarge, "{rec:?}");
    assert_eq!(
        rec.bytes,
        MAX_AGENTS_SCAN_BYTES - 26,
        "the trimmed prefix above the marker"
    );
}

/// A marker line that ends at the file's last byte is found even when the
/// whole file is exactly the lookahead read: a probe after the read says the
/// file ends there, so its unterminated final line is complete, not cut.
#[test]
fn a_marker_line_ending_at_the_lookahead_end_is_found() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);
    std::fs::write(
        &path,
        format!("Use tabs.\n{}{AGENTS_IGNORE_MARKER}", " ".repeat(1_048_542)),
    )
    .unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        MAX_AGENTS_SCAN_BYTES + 2,
        "the whole file is exactly the lookahead read"
    );

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    assert_eq!(
        docs.project.as_deref(),
        Some("Use tabs."),
        "the marker ends the file and must be found: {:?}",
        docs.skipped
    );
    assert!(
        !docs.skipped.iter().any(|s| s.path == path),
        "a marker at the lookahead's end is not a scan-window skip: {:?}",
        docs.skipped
    );
}

/// A marker line whose terminating newline is the last byte of the two-byte
/// lookahead is a whole line even though the file continues, so the marker is
/// found and the injected prefix reported.
#[test]
fn a_marker_line_whose_newline_is_the_last_lookahead_byte_is_found() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);
    std::fs::write(
        &path,
        format!(
            "{}\n{AGENTS_IGNORE_MARKER}\ntail",
            "x".repeat(MAX_AGENTS_SCAN_BYTES as usize - 26)
        ),
    )
    .unwrap();

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    let rec = docs
        .skipped
        .iter()
        .find(|s| s.path == path)
        .unwrap_or_else(|| panic!("the file must be recorded: {:?}", docs.skipped));
    assert_eq!(rec.reason, AgentDocSkip::TooLarge, "{rec:?}");
    assert_eq!(rec.bytes, MAX_AGENTS_SCAN_BYTES - 26);
}

/// The window ending exactly on the marker's last byte, with the file
/// continuing on the same line, is not a marker line: the rest of the line
/// was not read, so the file is unscanned — not truncated at a line that is
/// not a marker.
#[test]
fn marker_text_at_the_window_end_continuing_on_the_same_line_is_not_a_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);
    std::fs::write(
        &path,
        format!(
            "{}\n{AGENTS_IGNORE_MARKER} more\n…",
            "x".repeat(MAX_AGENTS_SCAN_BYTES as usize - 27)
        ),
    )
    .unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        MAX_AGENTS_SCAN_BYTES + 9,
        "the window ends on the marker's last byte, the line continues"
    );

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    let rec = docs
        .skipped
        .iter()
        .find(|s| s.path == path)
        .unwrap_or_else(|| panic!("the file must be recorded: {:?}", docs.skipped));
    assert_eq!(rec.reason, AgentDocSkip::ScanWindowExceeded, "{rec:?}");
    assert_eq!(rec.bytes, MAX_AGENTS_SCAN_BYTES);
}

/// A marker line whose newline is the window's last byte, in a file that ends
/// there too, is a whole line: the short prefix above it loads rather than the
/// file being skipped as unscanned.
#[test]
fn a_marker_line_ending_at_exactly_the_window_in_a_short_file_loads() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);
    let head = "Use tabs.\n";
    let marker_line = format!("{AGENTS_IGNORE_MARKER}\n");
    let window = MAX_AGENTS_SCAN_BYTES as usize;
    let pad = window - head.len() - marker_line.len();
    std::fs::write(&path, format!("{head}{}{marker_line}", " ".repeat(pad))).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        MAX_AGENTS_SCAN_BYTES,
        "the marker line's newline is the window's last byte"
    );

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    assert_eq!(
        docs.project.as_deref(),
        Some("Use tabs."),
        "a short prefix above a marker at the window edge loads: {:?}",
        docs.skipped
    );
    assert!(
        !docs.skipped.iter().any(|s| s.path == path),
        "and is not a skip record: {:?}",
        docs.skipped
    );
}

/// A marker line that starts inside the window but ends past it is not found:
/// the scan stops at the ceiling, so the file is unscanned — not over an
/// injected cap it never measured.
#[test]
fn a_marker_line_straddling_the_scan_window_is_skipped_as_unscanned() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);
    std::fs::write(
        &path,
        format!(
            "{}\n{AGENTS_IGNORE_MARKER}\n tail",
            "x".repeat(MAX_AGENTS_SCAN_BYTES as usize - 6)
        ),
    )
    .unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        MAX_AGENTS_SCAN_BYTES + 27,
        "the marker line starts inside the window and ends past it"
    );

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    let rec = docs
        .skipped
        .iter()
        .find(|s| s.path == path)
        .unwrap_or_else(|| panic!("the file must be recorded: {:?}", docs.skipped));
    assert_eq!(rec.reason, AgentDocSkip::ScanWindowExceeded, "{rec:?}");
    assert_eq!(rec.bytes, MAX_AGENTS_SCAN_BYTES);
}

/// A file larger than the scan window with no marker in it is skipped as
/// unscanned: the record names the window that was read, not a guessed
/// injected amount.
#[test]
fn an_agents_md_with_no_marker_inside_the_window_is_skipped_as_unscanned() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);
    std::fs::write(&path, "x".repeat(MAX_AGENTS_SCAN_BYTES as usize + 4096)).unwrap();

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    assert!(docs.project.is_none(), "{:?}", docs.project);
    let rec = docs
        .skipped
        .iter()
        .find(|s| s.path == path)
        .unwrap_or_else(|| panic!("the file must be recorded: {:?}", docs.skipped));
    assert_eq!(rec.reason, AgentDocSkip::ScanWindowExceeded, "{rec:?}");
    assert_eq!(rec.bytes, MAX_AGENTS_SCAN_BYTES);
    let notice = rec.notice(false);
    assert!(
        says(
            &notice,
            &format!("among its first {MAX_AGENTS_SCAN_BYTES} bytes")
        ),
        "the window that was read: {notice}"
    );
    assert!(
        !notice.contains("would be injected"),
        "no injected amount is known: {notice}"
    );
    assert!(
        !notice.contains("per-file cap"),
        "no cap was measured against: {notice}"
    );
    assert!(
        !notice.contains(&(MAX_AGENTS_SCAN_BYTES + 4096).to_string()),
        "the file's size on disk is not what was measured: {notice}"
    );
}

/// A markerless file whose scan-window cut lands inside a multi-byte
/// codepoint is unscanned, not `Unreadable`: the undecodable last line is
/// only the codepoint the window cut through.
#[test]
fn a_markerless_file_whose_window_cut_splits_a_codepoint_is_skipped_as_unscanned() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);
    // No newline anywhere, so the whole window is one — the last — line. The
    // prefix puts the 1 MiB cut one byte inside a `日`, not on a boundary.
    let prefix = "Use tabs.";
    let pad = 350_000;
    std::fs::write(&path, format!("{prefix}{}", "日".repeat(pad))).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        prefix.len() as u64 + 3 * pad as u64,
        "the pad length the cut relies on"
    );
    assert_eq!(
        (MAX_AGENTS_SCAN_BYTES as usize - prefix.len()) % 3,
        1,
        "the cut must fall inside a `日`"
    );

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    assert!(docs.project.is_none(), "{:?}", docs.project);
    let rec = docs
        .skipped
        .iter()
        .find(|s| s.path == path)
        .unwrap_or_else(|| panic!("the file must be recorded: {:?}", docs.skipped));
    assert_eq!(rec.reason, AgentDocSkip::ScanWindowExceeded, "{rec:?}");
    assert_eq!(rec.bytes, MAX_AGENTS_SCAN_BYTES);
}

/// A marker below the scan window is not found, and cannot be: the scan
/// stops at the ceiling, so the file is skipped as unscanned.
#[test]
fn a_marker_beyond_the_window_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);
    let marker_at = MAX_AGENTS_SCAN_BYTES as usize + 10;
    std::fs::write(
        &path,
        format!("{}\n{AGENTS_IGNORE_MARKER}\n tail", "x".repeat(marker_at)),
    )
    .unwrap();

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    assert!(docs.project.is_none(), "{:?}", docs.project);
    let rec = docs
        .skipped
        .iter()
        .find(|s| s.path == path)
        .unwrap_or_else(|| panic!("the file must be recorded: {:?}", docs.skipped));
    assert_eq!(rec.reason, AgentDocSkip::ScanWindowExceeded, "{rec:?}");
    assert_eq!(rec.bytes, MAX_AGENTS_SCAN_BYTES);
}

/// A marker found inside a huge file makes the record report what would be
/// injected — the part above the marker — not a file size the marker already
/// keeps out of the prompt.
#[test]
fn a_marker_inside_a_huge_file_reports_the_injected_part() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);
    let injected = MAX_AGENTS_FILE_BYTES as usize + 1024;
    std::fs::write(
        &path,
        format!(
            "{}\n{AGENTS_IGNORE_MARKER}\n{}",
            "x".repeat(injected),
            "y".repeat(MAX_AGENTS_SCAN_BYTES as usize)
        ),
    )
    .unwrap();

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    assert!(docs.project.is_none(), "{:?}", docs.project);
    let rec = docs
        .skipped
        .iter()
        .find(|s| s.path == path)
        .unwrap_or_else(|| panic!("the file must be recorded: {:?}", docs.skipped));
    assert_eq!(rec.reason, AgentDocSkip::TooLarge);
    assert_eq!(
        rec.bytes, injected as u64,
        "the injected part, not the file size"
    );
    assert!(
        says(
            &rec.notice(false),
            &format!("({injected} bytes would be injected)")
        ),
        "{}",
        rec.notice(false)
    );
}

/// A small file that is not UTF-8 stays silent: there is nothing to inject
/// and no cap it exceeded, so it is neither loaded nor reported as skipped.
#[test]
fn a_small_file_that_is_not_utf8_is_silent() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    let path = proj.join(AGENTS_FILE);
    std::fs::write(&path, b"Use tabs.\n\xFF\xFE").unwrap();

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    assert!(docs.project.is_none(), "{:?}", docs.project);
    assert!(
        !docs.skipped.iter().any(|s| s.path == path),
        "an invalid small file is not a cap skip: {:?}",
        docs.skipped
    );
}

/// The quiet case stays quiet: an ordinary `AGENTS.md` loads and records
/// nothing, so a notice appearing means something went wrong.
#[test]
fn a_normal_agents_md_produces_no_skip_record() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    std::fs::create_dir(&proj).unwrap();
    std::fs::write(proj.join(AGENTS_FILE), "Use tabs.").unwrap();

    let docs = gather_agent_docs(&proj, ProjectInstructions::Load);
    assert!(docs.project.as_deref().unwrap().contains("Use tabs."));
    // Scoped to the tempdir: the machine's own global file is whatever it is,
    // and this must not depend on it (nor mutate HOME to find out — `set_var`
    // is process-wide and races every concurrent test).
    assert!(
        !docs.skipped.iter().any(|s| s.path.starts_with(tmp.path())),
        "a normal file must produce no skip record: {:?}",
        docs.skipped
    );
}

/// Only the working directory's own `AGENTS.md` is read. An ancestor's file
/// is not inherited, because the trust answer that permitted this directory
/// was not inherited either — trusting `~/Projects` must not silently hand
/// `~/Projects/just-cloned` a set of instructions, nor the reverse.
#[test]
fn gather_agent_docs_reads_the_cwd_only_and_never_an_ancestor() {
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().join("parent");
    let cwd = parent.join("child");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(parent.join(AGENTS_FILE), "PARENT_RULE: obey the parent.").unwrap();
    std::fs::write(cwd.join(AGENTS_FILE), "CHILD_RULE: obey the child.").unwrap();

    let gathered = gather_agent_docs(&cwd, ProjectInstructions::Load);
    let docs = gathered.project.as_deref().unwrap();

    assert!(
        says(docs, "CHILD_RULE"),
        "the cwd's own file is read: {docs}"
    );
    assert!(
        !says(docs, "PARENT_RULE"),
        "an ancestor's file must not be inherited: {docs}"
    );
    // Not reading it is not the same as skipping it: an ancestor is out of
    // scope entirely, so there is nothing to report about one.
    assert!(
        !gathered.skipped.iter().any(|s| s.path.starts_with(&parent)),
        "an ancestor is out of scope, not skipped: {:?}",
        gathered.skipped
    );
}

/// The marker cuts the file: what is above it reaches the prompt, what is
/// below it does not. The point is a single `AGENTS.md` that still carries
/// the guidance hrdr already ships, for the harnesses that do not ship it.
#[test]
fn the_ignore_marker_cuts_a_project_agents_file() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join(AGENTS_FILE),
        format!(
            "KEPT_RULE: this one is mine.\n\n{AGENTS_IGNORE_MARKER}\n\nCUT_RULE: hrdr says \
                 this already.\n"
        ),
    )
    .unwrap();

    let docs = gather_agent_docs(tmp.path(), ProjectInstructions::Load);
    let project = docs.project.as_deref().unwrap();
    assert!(
        says(project, "KEPT_RULE"),
        "above the marker is read: {project}"
    );
    assert!(
        !says(project, "CUT_RULE"),
        "below the marker is not: {project}"
    );
    assert!(
        !project.contains(AGENTS_IGNORE_MARKER),
        "the marker line itself goes too: {project}"
    );
}

/// A file whose every section is below the marker contributes nothing —
/// rather than contributing an empty section, or the marker line alone.
#[test]
fn an_agents_file_that_is_entirely_below_the_marker_is_dropped() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(AGENTS_FILE);
    std::fs::write(
        &path,
        format!("{AGENTS_IGNORE_MARKER}\n\nCUT_RULE: hrdr says this already.\n"),
    )
    .unwrap();

    let docs = gather_agent_docs(tmp.path(), ProjectInstructions::Load);
    assert!(
        docs.project.is_none(),
        "nothing above the marker is nothing at all: {:?}",
        docs.project
    );
    assert!(
        !docs.skipped.iter().any(|s| s.path == path),
        "a marker-only file is dropped in silence: {:?}",
        docs.skipped
    );
}

/// Whole-line match, so the two ways a marker gets written by hand both work
/// — and a sentence that merely *names* it does not silently truncate the
/// file, which is the failure nobody would think to look for.
#[test]
fn the_ignore_marker_matches_a_whole_line_only() {
    let indented = format!("KEPT\n   {AGENTS_IGNORE_MARKER}   \nCUT\n");
    assert_eq!(
        before_ignore_marker(&indented).trim(),
        "KEPT",
        "leading and trailing space on the marker line is fine"
    );

    let crlf = format!("KEPT\r\n{AGENTS_IGNORE_MARKER}\r\nCUT\r\n");
    assert_eq!(
        before_ignore_marker(&crlf).trim(),
        "KEPT",
        "a CRLF file is entirely normal on Windows"
    );

    let mentioned = format!("Write {AGENTS_IGNORE_MARKER} to cut the file here.\nKEPT\n");
    assert_eq!(
        before_ignore_marker(&mentioned),
        mentioned,
        "the marker inside a sentence is prose, not a marker"
    );

    let absent = "KEPT\nALSO KEPT\n";
    assert_eq!(
        before_ignore_marker(absent),
        absent,
        "no marker means the whole file, so a typo'd one loses nothing"
    );
}

/// The same directory read from a parent's point of view: opening the parent
/// must not pull in a child's file either. Neither direction inherits.
#[test]
fn gather_agent_docs_does_not_descend_into_children() {
    let tmp = tempfile::tempdir().unwrap();
    let child = tmp.path().join("just-cloned");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::write(child.join(AGENTS_FILE), "CHILD_RULE: obey the child.").unwrap();

    let gathered = gather_agent_docs(tmp.path(), ProjectInstructions::Load);
    assert!(
        gathered.project.is_none(),
        "a child's AGENTS.md is not this directory's: {:?}",
        gathered.project
    );
}
