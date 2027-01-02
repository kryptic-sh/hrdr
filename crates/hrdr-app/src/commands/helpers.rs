use std::path::{
    Path,
    PathBuf,
};

use crate::SessionState;

pub fn busy_guard(action: &str) -> String {
    format!("can't {action} while a turn is running")
}

pub fn busy_generic() -> String {
    "busy — try again after the current turn".to_string()
}

/// The `/goal` popup body: a heading with the goal's status, then the goal.
pub fn goal_popup_text(goal: &hrdr_agent::Goal) -> String {
    let mark = if goal.is_paused() { "⏸" } else { "○" };
    // A goal's text may contain line breaks (`normalize_goal_content`
    // keeps them), so the popup folds them onto one row.
    let content = goal.content.replace(['\n', '\r', '\t'], " ");
    format!("goal — {}\n\n{mark} {content}", goal.status.as_str())
}

/// `/verbose` status lines.
pub mod expand_msg {
    pub const ALL: &str = "verbose mode on";
    pub const OFF: &str = "verbose mode off";
}

/// `/thinking` status lines.
pub mod thinking_msg {
    pub const ON: &str = "thinking mode on";
    pub const OFF: &str = "thinking mode off";
}

/// `/reload` + hot-reload status lines.
pub const RELOAD_MANUAL_MSG: &str = "reloaded config (theme, effort, toggles)";

/// The note `/goal <text>` sends the model once the goal is set. It only
/// informs: the model decides what to do with it, and the goal reminders carry
/// on as they would for any goal.
pub fn goal_set_note(goal: &str) -> String {
    format!("The user set the goal: {goal}")
}

/// Hot-reload notice, naming the config file that changed (home collapsed to
/// `~`). Falls back to the bare notice when there's no resolvable config path
/// (no `HOME` / `XDG_CONFIG_HOME`).
pub fn reload_hot_message(unix_style_paths: bool) -> String {
    match hrdr_agent::config_file_path() {
        Some(p) => format!(
            "config reloaded ({})",
            hrdr_agent::display_dir_with_style(&p, unix_style_paths)
        ),
        None => "config reloaded".to_string(),
    }
}
/// Invalid config file on reload: keep the current settings and warn.
pub fn reload_invalid_message(e: &dyn std::fmt::Display) -> String {
    format!("config invalid — keeping current settings: {e}")
}

/// Startup notice when `AGENTS.md` was gathered into the system prompt.
pub const PROJECT_DOCS_LOADED_MSG: &str = "loaded project instructions from AGENTS.md";

/// Shown by `/new` when the `AGENTS.md` it just re-read differs from the one that
/// was in the prompt — a fresh-conversation boundary where project docs are
/// re-seeded.
///
/// A running conversation is not re-seeded by a turn's own bookkeeping: the agent
/// that edited the file has the change in its context already, and another session
/// that wants it starts a new conversation. Two places do re-seed a running one —
/// compaction (which can fire before any request) and a `/cwd` switch — and
/// neither raises this notice.
pub const PROJECT_DOCS_RELOADED_MSG: &str =
    "AGENTS.md changed on disk — reloaded into the system prompt";

/// Startup notice for non-fatal config problems the TUI should surface: the
/// agent-side env-override warnings and the UI-side enum warnings, combined into
/// one block (each dropped-and-defaulted value on its own line). `None` when the
/// config is clean.
///
/// `ui` is the config the frontend is actually about to use — the file and the
/// environment with the display flags already applied on top. Validating it here
/// rather than re-loading is what makes a flag's typo (`--glyph-mode ansii`)
/// visible in the TUI's startup notice; a reload would only ever see the file and
/// the environment. The agent side has no flags, so it is still loaded.
///
/// Hard config errors do NOT come through here — `main` prints and exits on
/// those before any frontend starts (see `hrdr_agent::ConfigDiagnostics`), so by
/// the time the TUI is drawing, only warnings remain.
pub fn startup_config_warning(ui: &crate::UiConfig) -> Option<String> {
    let (_, agent) = hrdr_agent::AgentConfig::load_diagnosed();
    let mut lines: Vec<String> = agent.warnings;
    lines.extend(ui.validate());
    if lines.is_empty() {
        return None;
    }
    Some(format!("configuration warnings:\n  {}", lines.join("\n  ")))
}

/// Guard shown when `/resume` is attempted mid-turn (the running turn holds
/// the agent mutex: the message swap would silently no-op while the transcript
/// and session id switched, and the turn's autosave would then overwrite the
/// resumed session's file with the old conversation).
pub const RESUME_BUSY_MSG: &str = "a turn is running — interrupt it before /resume";

/// What resuming a jailed session may do in this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JailedResumeAction {
    /// Resume normally (not a jailed session, or already jailed).
    Proceed,
    /// Interactive prompt needed first: default is to stay jailed.
    Ask,
    /// Non-interactive and no explicit typed outside-jail flag: force jail,
    /// then resume.
    StayJailed,
}

/// The single policy for resuming a session that was held in jail (`jailed`)
/// into a process whose current effective sandbox is `already_jailed`.
///
/// An interactive frontend asks before a jailed conversation runs outside
/// jail (default stay jailed). Without an interactive prompt (hub/remote
/// non-interactive resume), it stays jailed unless a typed flag such as
/// `--trust` or `--sandbox write` explicitly said otherwise.
pub fn jailed_resume_action(
    jailed: bool,
    already_jailed: bool,
    interactive: bool,
    explicit_outside_jail: bool,
) -> JailedResumeAction {
    if !jailed || already_jailed {
        JailedResumeAction::Proceed
    } else if interactive {
        JailedResumeAction::Ask
    } else if explicit_outside_jail {
        JailedResumeAction::Proceed
    } else {
        JailedResumeAction::StayJailed
    }
}

/// The prompt shown when an interactive resume meets a conversation held in
/// jail while the process is not jailed. Enter/default keeps it jailed.
pub const JAILED_RESUME_PROMPT: &str = "this conversation was held in jail — Enter resumes it \
     jailed (default), y resumes it outside jail, Esc cancels";

/// What restoring a session changes beyond the host's own state swap: the
/// working directory to adopt (if any) and the system lines to show, in order.
pub struct ResumePlan {
    /// The session's cwd when it exists and differs from the current one.
    pub new_cwd: Option<PathBuf>,
    /// Notices: the "resumed …" line, then cwd / missing-cwd / endpoint notes.
    pub lines: Vec<String>,
}

/// The `/resume` semantics: follow the session's working directory (in-process
/// only) and surface the notices that go with it.
pub fn resume_plan(
    session: &SessionState,
    prev_cwd: &Path,
    current_base_url: &str,
    unix_style_paths: bool,
) -> ResumePlan {
    let mut lines = vec![format!(
        "resumed '{}' ({} messages)",
        session.name,
        session.messages.len()
    )];
    let mut new_cwd = None;
    if !session.cwd.is_empty() && Path::new(&session.cwd) != prev_cwd {
        let target = PathBuf::from(&session.cwd);
        // The directory comes from the session file, so it gets the same trust
        // gate `/cwd` applies: an unanswered directory is not walked into
        // mid-session, where its `AGENTS.md` would load under the tools the
        // current directory earned.
        if target.is_dir() && !hrdr_agent::trust::is_trusted_for_session(&target) {
            lines.push(format!(
                "note: session cwd {} is not a trusted directory — hrdr asks about a \
                 directory when it opens there, and cannot ask mid-session; staying in {}",
                hrdr_tools::display_path(&target, unix_style_paths),
                hrdr_tools::display_path(prev_cwd, unix_style_paths)
            ));
        } else if target.is_dir() {
            lines.push(format!(
                "cwd → {}",
                hrdr_tools::display_path(&target, unix_style_paths)
            ));
            new_cwd = Some(target);
        } else {
            lines.push(format!(
                "note: session cwd {} no longer exists; staying in {}",
                hrdr_tools::display_path(&target, unix_style_paths),
                hrdr_tools::display_path(prev_cwd, unix_style_paths)
            ));
        }
    }
    // A saved endpoint is in its display form, so both sides are compared so.
    let saved = hrdr_agent::display_endpoint(&session.base_url);
    let current = hrdr_agent::display_endpoint(current_base_url);
    if saved != current {
        lines.push(format!(
            "note: session endpoint was {saved} (current: {current})"
        ));
    }
    ResumePlan { new_cwd, lines }
}

/// Minimum turn duration before the finish nudge fires (the TUI's terminal
/// bell) — quick replies stay silent.
pub const BELL_MIN_SECS: f64 = 5.0;

/// Whether a finished turn warrants the nudge: the knob is on and the turn ran
/// at least [`BELL_MIN_SECS`].
pub fn should_bell(enabled: bool, elapsed_secs: Option<f64>) -> bool {
    enabled && elapsed_secs.is_some_and(|e| e >= BELL_MIN_SECS)
}

/// The cancel notice (with the discarded-queue count).
pub fn cancel_message(dropped: usize) -> String {
    if dropped > 0 {
        format!("[cancelled · {dropped} queued message(s) discarded]")
    } else {
        "[cancelled]".to_string()
    }
}

/// The cancel notice when messages the user typed mid-turn were put back into
/// the composer rather than sent or dropped.
///
/// `lines` counts what came *off the queue*, not what the composer now holds —
/// anything half-typed at the moment of the cancel is still theirs and is not
/// news.
pub fn cancel_message_restored(lines: usize) -> String {
    let plural = if lines == 1 { "line" } else { "lines" };
    format!("[cancelled · {lines} queued {plural} put back in the input]")
}

/// The one-time notice when a session file is first created.
pub fn session_saved_notice(id: &str) -> String {
    format!("session saved as '{id}' — /resume {id}")
}

/// How a clipboard write went. Callers that only want the status line take
/// [`clipboard_copy_status`]; callers that also grade the outcome (a toast's
/// severity, say) match on this.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClipboardWrite {
    Copied,
    Failed,
    /// The platform has no clipboard at all.
    Unavailable,
}

/// Copy `text` to the OS clipboard. `cb` is the frontend's long-lived clipboard
/// handle (`None` when the platform has none).
pub fn clipboard_copy(cb: &mut Option<hjkl_clipboard::Clipboard>, text: &str) -> ClipboardWrite {
    use hjkl_clipboard::{
        MimeType,
        Selection,
    };
    match cb
        .as_mut()
        .map(|cb| cb.set(Selection::Clipboard, MimeType::Text, text.as_bytes()))
    {
        Some(Ok(())) => ClipboardWrite::Copied,
        Some(Err(_)) => ClipboardWrite::Failed,
        None => ClipboardWrite::Unavailable,
    }
}

/// Copy `text` to the OS clipboard, returning the status line to show.
pub fn clipboard_copy_status(
    cb: &mut Option<hjkl_clipboard::Clipboard>,
    text: &str,
    label: &str,
) -> String {
    match clipboard_copy(cb, text) {
        ClipboardWrite::Copied => format!("copied {label} to clipboard"),
        ClipboardWrite::Failed => "clipboard write failed".to_string(),
        ClipboardWrite::Unavailable => "clipboard unavailable".to_string(),
    }
}

/// Read the OS clipboard as text (`/paste`).
pub fn clipboard_read_text(cb: &Option<hjkl_clipboard::Clipboard>) -> Option<String> {
    use hjkl_clipboard::{
        MimeType,
        Selection,
    };
    let bytes = cb
        .as_ref()
        .and_then(|cb| cb.get(Selection::Clipboard, MimeType::Text).ok())?;
    Some(String::from_utf8_lossy(&bytes).to_string())
}

/// What a paste found on the clipboard — the whole answer, so the frontend
/// branches once and every outcome says something.
///
/// The variants are ordered the way [`clipboard_paste`] prefers them: image or
/// PDF bytes first, then a copied *file* (a `text/uri-list`, which is how a file
/// manager spells "I copied this file"), then text. A clipboard that holds an
/// image and its own text description is being pasted for the image.
#[derive(Debug, Clone, PartialEq)]
pub enum ClipboardPaste {
    /// An image or PDF, already validated against its own bytes.
    Media(hrdr_tools::Attachment),
    /// Text, as `Ctrl+]` has always pasted it.
    Text(String),
    /// The clipboard is readable and holds nothing usable.
    Empty,
    /// There is no clipboard on this platform, or it cannot be read at all.
    Unavailable,
    /// Something was there and could not be taken: a type hrdr cannot attach, a
    /// file URI that would not read, or a backend that cannot do images. Carries
    /// the message to show — the one outcome that must never look like an empty
    /// clipboard.
    Refused(String),
}

/// The file extension for a media type, for naming bytes that arrived without a
/// file name of their own.
fn media_extension(mt: hrdr_tools::MediaType) -> &'static str {
    use hrdr_tools::MediaType;
    match mt {
        MediaType::Jpeg => "jpg",
        MediaType::Png => "png",
        MediaType::Gif => "gif",
        MediaType::Webp => "webp",
        MediaType::Pdf => "pdf",
    }
}

/// One attachment, as a person reads it: `shot.png (image/png, 12.4 KB)`.
///
/// The size is derived from the attachment's `encoded_len` — the base64 length, which is the number the request's own ceiling is checked
/// against — scaled back to raw bytes. That scaling is exact to within base64's
/// padding (at most two bytes), which no rendered size can show; the attachment
/// does not expose its raw length.
pub fn attachment_summary(a: &hrdr_tools::Attachment) -> String {
    let bytes = a.encoded_len() / 4 * 3;
    let size = if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    };
    format!("{} ({}, {size})", a.filename(), a.media_type().mime())
}

/// Take whatever is on the system clipboard, preferring an attachment over text.
///
/// Three shapes reach hrdr as "an image on the clipboard", and this handles all
/// three because a user cannot tell them apart: raw image bytes (a screenshot
/// tool, a browser's "copy image"), a `text/uri-list` naming a file (what a file
/// manager's copy puts there — the common case on Linux), and plain text, which
/// stays plain text.
///
/// `paste_stem` names the bytes that arrive without a file behind them; the
/// extension comes from the type the bytes actually sniff as, never from what
/// the clipboard called them. `cwd` resolves a relative URI, though a uri-list
/// entry is required by the format to be absolute.
pub fn clipboard_paste(
    cb: &Option<hjkl_clipboard::Clipboard>,
    cwd: &Path,
    paste_stem: &str,
    unix_style_paths: bool,
    policy: &hrdr_tools::SandboxPolicy,
) -> ClipboardPaste {
    use hjkl_clipboard::{
        Capabilities,
        MimeType,
        Selection,
    };

    let Some(cb) = cb.as_ref() else {
        return ClipboardPaste::Unavailable;
    };
    let caps = cb.capabilities();
    // A backend without AVAILABLE cannot enumerate, so an empty list is "don't
    // know", not "nothing there" — the probes below fall back to asking directly.
    let offered = cb.available(Selection::Clipboard).unwrap_or_default();

    if caps.contains(Capabilities::IMAGE)
        && let Some(found) = clipboard_media(cb, &offered, paste_stem)
    {
        return found;
    }
    if caps.contains(Capabilities::URI_LIST)
        && let Some(found) = clipboard_file_uri(cb, &offered, cwd, unix_style_paths, policy)
    {
        return found;
    }
    match cb.get(Selection::Clipboard, MimeType::Text) {
        Ok(bytes) if !bytes.is_empty() => {
            ClipboardPaste::Text(String::from_utf8_lossy(&bytes).into_owned())
        }
        // Readable, and holding nothing — unless the backend cannot do images at
        // all, in which case "empty" would be hiding the reason an image the user
        // can see on their clipboard did not arrive.
        Ok(_) if caps.contains(Capabilities::IMAGE) => ClipboardPaste::Empty,
        Ok(_) => ClipboardPaste::Refused(format!(
            "nothing to paste — the {} clipboard backend can't read images",
            cb.kind()
        )),
        Err(_) => ClipboardPaste::Unavailable,
    }
}

/// Image/PDF bytes off the clipboard proper, or `None` when it is offering none.
fn clipboard_media(
    cb: &hjkl_clipboard::Clipboard,
    offered: &[hjkl_clipboard::MimeType],
    paste_stem: &str,
) -> Option<ClipboardPaste> {
    use hjkl_clipboard::{
        MimeType,
        Selection,
    };

    // PNG first — the type every backend translates natively — then whatever
    // else the clipboard says it has. A backend that cannot enumerate still gets
    // the PNG probe, which is what a screenshot lands as on all three platforms.
    let mut candidates = vec![MimeType::Png];
    for m in offered {
        if let MimeType::Custom(name) = m
            && (name.starts_with("image/") || name == "application/pdf")
            && !candidates.contains(m)
        {
            candidates.push(m.clone());
        }
    }
    let mut refusal = None;
    for mime in candidates {
        let Ok(bytes) = cb.get(Selection::Clipboard, mime) else {
            continue;
        };
        if bytes.is_empty() {
            continue;
        }
        // The bytes decide, exactly as they do for a file: a clipboard flavour is
        // a claim, and a backend that hands back something else is why this is
        // sniffed rather than trusted.
        let Some(mt) = hrdr_tools::MediaType::sniff(&bytes) else {
            refusal = Some(ClipboardPaste::Refused(
                "the clipboard image isn't a type hrdr can attach \
                 (PNG, JPEG, GIF, WebP or PDF)"
                    .to_string(),
            ));
            continue;
        };
        let name = format!("{paste_stem}.{}", media_extension(mt));
        return match hrdr_tools::Attachment::new(bytes, mt, name) {
            Ok(a) => Some(ClipboardPaste::Media(a)),
            Err(e) => Some(ClipboardPaste::Refused(format!("can't attach: {e}"))),
        };
    }
    refusal
}

/// A file copied in a file manager: `text/uri-list` → the path → the same
/// byte-sniffing read an `@mention` gets. `None` when there is no file URI, or
/// when the file it names is not something hrdr attaches — a copied `.txt` falls
/// through to the text path rather than being refused.
fn clipboard_file_uri(
    cb: &hjkl_clipboard::Clipboard,
    offered: &[hjkl_clipboard::MimeType],
    cwd: &Path,
    unix_style_paths: bool,
    policy: &hrdr_tools::SandboxPolicy,
) -> Option<ClipboardPaste> {
    use hjkl_clipboard::{
        MimeType,
        Selection,
        Uri,
    };

    if !offered.is_empty() && !offered.contains(&MimeType::UriList) {
        return None;
    }
    let uris = cb.get_uri_list(Selection::Clipboard).ok()?;
    let mut refusal = None;
    for uri in uris {
        let Uri::File(path) = uri else {
            continue; // an https:// URI is a link, and pastes as its text
        };
        match hrdr_tools::read_attach_media(policy, &path, cwd, unix_style_paths) {
            Ok(Some(a)) => return Some(ClipboardPaste::Media(a)),
            // Not an image or PDF: the text path has the path itself to offer.
            Ok(None) => {}
            Err(e) => refusal = Some(ClipboardPaste::Refused(e.to_string())),
        }
    }
    refusal
}

/// The tools' working directory: the agent's cwd, read from the handle without
/// taking the agent lock so a turn holding it does not force a fallback to the
/// process cwd.
pub fn agent_cwd(agent: &hrdr_agent::AgentHandle) -> PathBuf {
    agent.cwd()
}

/// The names of sub-agents the live agent can delegate to (for `@name` mention
/// routing). Empty when the lock is held (a turn is running) or delegation is off.
pub fn agent_names(agent: &hrdr_agent::AgentHandle) -> Vec<String> {
    agent
        .try_lock()
        .map(|a| a.agent_names().to_vec())
        .unwrap_or_default()
}

/// The live agent's TODO list, for `todo#N` / `task#N` expansion in the send
/// path. Empty when the lock is held (a turn is running) or the list's own lock
/// is poisoned.
pub fn agent_todos(agent: &hrdr_agent::AgentHandle) -> Vec<hrdr_tools::TodoItem> {
    agent
        .try_lock()
        .map(|a| a.todos_owned())
        .unwrap_or_default()
}

/// [`crate::prepare_outgoing`] for frontends holding the shared agent handle:
/// fetches the sub-agent names ([`agent_names`]), cwd ([`agent_cwd`]) and todo
/// list ([`agent_todos`]) itself.
///
/// Use this for messages delivered **to** `agent` (so `todo#N` mentions resolve
/// against `agent`'s own list); for one merely prepared with its cwd/names and
/// delivered elsewhere, use [`prepare_outgoing_relayed`] so `todo#N` is not
/// expanded from the wrong agent's list.
///
/// `project` is `hrdr_agent::Agent::project_instructions`, which the caller has
/// to supply rather than have this read: the path that needs it most is the
/// *steer*, and there a turn is running and holding the very lock every
/// `try_lock` in this module goes through. The value is fixed for the agent's
/// life, so a frontend reads it once at construction and keeps it.
pub fn prepare_outgoing_via(
    agent: &hrdr_agent::AgentHandle,
    input: &str,
    project: hrdr_agent::ProjectInstructions,
    unix_style_paths: bool,
) -> crate::Outgoing {
    // Whole, attachments included: the caller turns it into one message with
    // `Outgoing::into_steer`, which carries the images *and* the label lines
    // naming them. A caller that genuinely cannot carry them takes
    // `Outgoing::into_text`, which drops both together — so an image mention
    // reads to the model as nothing at all rather than as a label for a picture
    // it never got.
    let policy = agent.sandbox_policy();
    let names = agent_names(agent);
    let todos = agent_todos(agent);
    let tools = agent.skill_tool_names();
    crate::prepare_outgoing_tracked(
        &policy,
        input,
        &crate::OutgoingAgent {
            names: &names,
            todos: &todos,
            tools: &tools,
        },
        &agent_cwd(agent),
        project,
        unix_style_paths,
    )
}

/// [`prepare_outgoing_via`] for a message expanded with `agent`'s cwd and
/// sub-agent names but delivered to a *different* agent (a sub-agent pane).
/// Identical `@file` / `@agent` expansion, but without expanding `todo#N`
/// against `agent`'s list (the expansion runs against the *receiving* agent's
/// list, not this one's).
pub fn prepare_outgoing_relayed(
    agent: &hrdr_agent::AgentHandle,
    input: &str,
    project: hrdr_agent::ProjectInstructions,
    unix_style_paths: bool,
) -> crate::Outgoing {
    // `&[]`: `todo#N` expansion resolves against the *receiving* agent's list, and
    // this message is not going to the one whose list is in reach here.
    let policy = agent.sandbox_policy();
    let names = agent_names(agent);
    let tools = agent.skill_tool_names();
    crate::prepare_outgoing_tracked(
        &policy,
        input,
        &crate::OutgoingAgent {
            names: &names,
            todos: &[],
            tools: &tools,
        },
        &agent_cwd(agent),
        project,
        unix_style_paths,
    )
}

#[cfg(test)]
mod startup_notice_tests {
    /// The notice is composed from the config the frontend is handed, not from a
    /// reload: a display flag's value lives only in that config, and this is the
    /// function the TUI's startup notice calls.
    #[test]
    fn the_startup_notice_reports_a_flag_applied_display_value() {
        let typo = crate::UiConfig {
            glyph_mode: Some("ansii".to_string()),
            ..Default::default()
        };
        let notice = super::startup_config_warning(&typo).expect("a typo is reported");
        assert!(
            notice.contains("glyph_mode = \"ansii\""),
            "the flag-applied value is in the notice: {notice}"
        );

        let good = crate::UiConfig {
            glyph_mode: Some("ascii".to_string()),
            ..Default::default()
        };
        let notice = super::startup_config_warning(&good);
        assert!(
            notice
                .as_ref()
                .is_none_or(|notice| !notice.contains("glyph_mode")),
            "a known value is not a warning: {notice:?}"
        );
    }
}

#[cfg(test)]
mod reload_message_tests {
    #[test]
    fn hot_reload_path_style_names_the_config_file() {
        // The message resolves the path again: under the lock, so that no
        // sibling test swaps the config root in between.
        hrdr_test_support::with_test_env(|_| {
            let path = hrdr_agent::config_file_path().expect("sandbox config path");
            for style in [true, false] {
                assert_eq!(
                    super::reload_hot_message(style),
                    format!(
                        "config reloaded ({})",
                        hrdr_agent::display_dir_with_style(&path, style)
                    )
                );
            }
        });
        let error = r"invalid user text C:\keep/this";
        assert_eq!(
            super::reload_invalid_message(&error),
            format!("config invalid — keeping current settings: {error}")
        );
    }

    #[test]
    fn a_saved_endpoint_is_compared_and_named_without_credentials() {
        let current = "https://host.invalid/v1?key=fake-query-key";
        let saved = |base_url: &str| crate::SessionState {
            base_url: base_url.to_string(),
            ..Default::default()
        };
        let cwd = std::path::Path::new(".");
        let same = super::resume_plan(&saved("https://host.invalid/v1"), cwd, current, false);
        assert!(
            !same.lines.iter().any(|line| line.contains("endpoint")),
            "{:?}",
            same.lines
        );
        let moved = super::resume_plan(&saved("https://other.invalid/v1"), cwd, current, false);
        let text = moved.lines.join("\n");
        assert!(
            text.contains("(current: https://host.invalid/v1)"),
            "{text}"
        );
        assert!(!text.contains("fake-query-key"), "{text}");
    }

    #[test]
    fn resume_path_style_preserves_state_and_notices() {
        hrdr_test_support::with_test_env(|_| {
            let dir = tempfile::tempdir().unwrap();
            let prev = dir.path().join("previous");
            let target = dir.path().join(if cfg!(unix) {
                r"literal\name"
            } else {
                "target"
            });
            std::fs::create_dir(&target).unwrap();
            // The session was saved where hrdr was opened, and opening it there
            // asked about the directory.
            hrdr_agent::trust::trust(&target, true).unwrap();
            for cwd in [&target, &dir.path().join("missing/child")] {
                let session = crate::SessionState {
                    cwd: cwd.display().to_string(),
                    name: r"user\name/unchanged".to_string(),
                    base_url: r"https://example.invalid/user\text".to_string(),
                    ..Default::default()
                };
                let before = serde_json::to_string(&session).unwrap();
                let slug = hrdr_agent::cwd_slug(&session.cwd);
                for style in [true, false] {
                    let plan = super::resume_plan(&session, &prev, "current", style);
                    assert_eq!(plan.lines[0], r"resumed 'user\name/unchanged' (0 messages)");
                    if cwd == &target {
                        assert_eq!(plan.new_cwd.as_ref(), Some(&target));
                        assert_eq!(
                            plan.lines[1],
                            format!("cwd → {}", hrdr_tools::display_path(cwd, style))
                        );
                    } else {
                        assert!(plan.new_cwd.is_none());
                        assert_eq!(
                            plan.lines[1],
                            format!(
                                "note: session cwd {} no longer exists; staying in {}",
                                hrdr_tools::display_path(cwd, style),
                                hrdr_tools::display_path(&prev, style)
                            )
                        );
                    }
                    assert_eq!(
                        plan.lines[2],
                        r"note: session endpoint was https://example.invalid/user\text (current: current)"
                    );
                    assert_eq!(serde_json::to_string(&session).unwrap(), before);
                    assert_eq!(hrdr_agent::cwd_slug(&session.cwd), slug);
                }
            }
        });
    }
}

#[cfg(test)]
mod resume_trust_tests {
    /// A directory trusted for this process only (`--trust`/`--trust-always`)
    /// is followed by resume, the same answer `/cwd` gives.
    #[test]
    fn resuming_into_a_directory_trusted_for_this_process_moves_there() {
        let dir = tempfile::tempdir().unwrap();
        let prev = dir.path().join("previous");
        let target = dir.path().join("process-trusted");
        std::fs::create_dir(&target).unwrap();
        hrdr_agent::trust::trust_for_process(&target);
        let session = crate::SessionState {
            cwd: target.display().to_string(),
            ..Default::default()
        };
        let plan = super::resume_plan(&session, &prev, "", true);
        assert_eq!(plan.new_cwd.as_ref(), Some(&target), "{:?}", plan.lines);
        assert!(
            plan.lines[1].starts_with("cwd → "),
            "the process-trusted directory is followed: {:?}",
            plan.lines
        );
    }

    /// A session saved in a directory nobody answered for does not move the
    /// tools there: the resume stays put and says why, as `/cwd` would.
    #[test]
    fn resuming_into_an_untrusted_directory_stays_put() {
        hrdr_test_support::with_test_env(|_| {
            let dir = tempfile::tempdir().unwrap();
            let prev = dir.path().join("previous");
            let untrusted = dir.path().join("never-answered");
            std::fs::create_dir(&untrusted).unwrap();
            let session = crate::SessionState {
                cwd: untrusted.display().to_string(),
                ..Default::default()
            };
            let plan = super::resume_plan(&session, &prev, "", true);
            assert!(plan.new_cwd.is_none(), "{:?}", plan.lines);
            assert!(
                plan.lines[1].contains("is not a trusted directory"),
                "{:?}",
                plan.lines
            );
        });
    }
}

#[cfg(test)]
mod clipboard_paste_tests {
    fn unconfined() -> hrdr_tools::SandboxPolicy {
        hrdr_tools::SandboxPolicy::unconfined()
    }

    use super::{
        ClipboardPaste,
        attachment_summary,
        clipboard_paste,
    };
    use hjkl_clipboard::backend::mock::MockBackend;
    use hjkl_clipboard::{
        BackendKind,
        Capabilities,
        Clipboard,
        MimeType,
        Selection,
        Uri,
    };
    use std::path::{
        Path,
        PathBuf,
    };

    /// A PNG header plus filler — the smallest byte string that sniffs as one.
    fn png(pad: usize) -> Vec<u8> {
        let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
        v.resize(v.len() + pad, 0);
        v
    }

    /// A clipboard backend advertising `caps` and answering nothing until the
    /// test programs it.
    fn mock(caps: Capabilities) -> MockBackend {
        MockBackend::new(BackendKind::Mock, caps)
    }

    /// Image bytes and a text description are both on the clipboard — the paste
    /// is for the image. (A browser's "copy image" leaves exactly this.)
    #[test]
    fn prefers_image_bytes_over_the_text_beside_them() {
        let dir = tempfile::tempdir().unwrap();
        let m = mock(Capabilities::all());
        m.preset_available(
            Selection::Clipboard,
            Ok(vec![MimeType::Png, MimeType::Text]),
        );
        m.preset_get(Selection::Clipboard, MimeType::Png, Ok(png(64)));
        m.preset_get(
            Selection::Clipboard,
            MimeType::Text,
            Ok(b"a screenshot".to_vec()),
        );
        let cb = Some(Clipboard::with_backend(Box::new(m)));

        match clipboard_paste(&cb, dir.path(), "pasted-1", true, &unconfined()) {
            ClipboardPaste::Media(a) => {
                assert_eq!(a.filename(), "pasted-1.png");
                assert_eq!(a.media_type(), hrdr_tools::MediaType::Png);
            }
            other => panic!("expected the image, got {other:?}"),
        }
    }

    /// A JPEG offered under a `Custom` mime is still named for what its bytes
    /// are, not for what the clipboard called it.
    #[test]
    fn names_a_pasted_image_after_the_type_its_bytes_sniff_as() {
        let dir = tempfile::tempdir().unwrap();
        let jpeg = MimeType::Custom("image/jpeg".to_string());
        let m = mock(Capabilities::all());
        m.preset_available(Selection::Clipboard, Ok(vec![jpeg.clone()]));
        m.preset_get(
            Selection::Clipboard,
            jpeg,
            Ok(b"\xFF\xD8\xFF\x00\x00\x00".to_vec()),
        );
        let cb = Some(Clipboard::with_backend(Box::new(m)));

        match clipboard_paste(&cb, dir.path(), "pasted-3", true, &unconfined()) {
            ClipboardPaste::Media(a) => assert_eq!(a.filename(), "pasted-3.jpg"),
            other => panic!("expected a jpeg, got {other:?}"),
        }
    }

    /// Text on its own pastes as text — the behaviour `Ctrl+]` has always had,
    /// and the one this must not disturb.
    #[test]
    fn text_alone_still_pastes_as_text() {
        let dir = tempfile::tempdir().unwrap();
        let m = mock(Capabilities::all());
        m.preset_available(Selection::Clipboard, Ok(vec![MimeType::Text]));
        m.preset_get(
            Selection::Clipboard,
            MimeType::Text,
            Ok(b"just some words".to_vec()),
        );
        let cb = Some(Clipboard::with_backend(Box::new(m)));

        assert_eq!(
            clipboard_paste(&cb, dir.path(), "pasted-1", true, &unconfined()),
            ClipboardPaste::Text("just some words".to_string())
        );
    }

    /// A file copied in a file manager arrives as a `text/uri-list`, and is read
    /// off disk by the same byte-sniffing path an `@mention` takes.
    #[test]
    fn resolves_a_copied_file_uri_to_the_image_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let shot = dir.path().join("shot.png");
        std::fs::write(&shot, png(32)).unwrap();

        // Encode the uri-list through the library's own writer, so the bytes are
        // spelled the way this platform spells them.
        let writer = mock(Capabilities::all());
        let handle = writer.handle();
        let scribe = Clipboard::with_backend(Box::new(writer));
        scribe
            .set_uri_list(Selection::Clipboard, &[Uri::File(shot.clone())])
            .unwrap();
        let uri_bytes = handle.set_calls()[0].bytes.clone();

        let m = mock(Capabilities::all());
        m.preset_available(Selection::Clipboard, Ok(vec![MimeType::UriList]));
        m.preset_get(Selection::Clipboard, MimeType::UriList, Ok(uri_bytes));
        let cb = Some(Clipboard::with_backend(Box::new(m)));

        match clipboard_paste(&cb, dir.path(), "pasted-1", true, &unconfined()) {
            // Named for the file it came from, not for the paste serial.
            ClipboardPaste::Media(a) => assert_eq!(a.filename(), "shot.png"),
            other => panic!("expected the copied file, got {other:?}"),
        }
    }

    /// A copied *text* file is not an attachment: it falls through to the text
    /// path rather than being refused, so the paste still does something.
    #[test]
    fn a_copied_non_image_file_falls_through_to_text() {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.txt");
        std::fs::write(&note, "not an image").unwrap();

        let writer = mock(Capabilities::all());
        let handle = writer.handle();
        let scribe = Clipboard::with_backend(Box::new(writer));
        scribe
            .set_uri_list(Selection::Clipboard, &[Uri::File(note)])
            .unwrap();
        let uri_bytes = handle.set_calls()[0].bytes.clone();

        let m = mock(Capabilities::all());
        m.preset_available(
            Selection::Clipboard,
            Ok(vec![MimeType::UriList, MimeType::Text]),
        );
        m.preset_get(Selection::Clipboard, MimeType::UriList, Ok(uri_bytes));
        m.preset_get(
            Selection::Clipboard,
            MimeType::Text,
            Ok(b"/tmp/note.txt".to_vec()),
        );
        let cb = Some(Clipboard::with_backend(Box::new(m)));

        assert_eq!(
            clipboard_paste(&cb, dir.path(), "pasted-1", true, &unconfined()),
            ClipboardPaste::Text("/tmp/note.txt".to_string())
        );
    }

    #[test]
    fn attachment_presentation_clipboard_uri_preserves_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/missing.png");
        let writer = mock(Capabilities::all());
        let handle = writer.handle();
        let scribe = Clipboard::with_backend(Box::new(writer));
        scribe
            .set_uri_list(Selection::Clipboard, &[Uri::File(path.clone())])
            .unwrap();
        let uri_bytes = handle.set_calls()[0].bytes.clone();
        let text = r"text\with/slashes file:///nested/missing.png";
        for style in [false, true] {
            let m = mock(Capabilities::all());
            let handle = m.handle();
            m.preset_available(
                Selection::Clipboard,
                Ok(vec![MimeType::UriList, MimeType::Text]),
            );
            m.preset_get(
                Selection::Clipboard,
                MimeType::UriList,
                Ok(uri_bytes.clone()),
            );
            m.preset_get(
                Selection::Clipboard,
                MimeType::Text,
                Ok(text.as_bytes().to_vec()),
            );
            let cb = Some(Clipboard::with_backend(Box::new(m)));
            let raw = path.display().to_string();
            let label = if cfg!(windows) {
                if style {
                    raw.replace('\\', "/")
                } else {
                    raw.replace('/', "\\")
                }
            } else {
                raw
            };
            let os_error = std::fs::File::open(&path).unwrap_err();
            assert_eq!(
                clipboard_paste(&cb, dir.path(), "pasted-1", style, &unconfined()),
                ClipboardPaste::Refused(format!("can't open {label}: {os_error}"))
            );
            let clipboard = cb.as_ref().unwrap();
            assert_eq!(
                clipboard
                    .get(Selection::Clipboard, MimeType::UriList)
                    .unwrap(),
                uri_bytes
            );
            assert_eq!(
                clipboard.get(Selection::Clipboard, MimeType::Text).unwrap(),
                text.as_bytes()
            );
            assert!(handle.set_calls().is_empty());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "not an image").unwrap();
            assert_eq!(
                clipboard_paste(&cb, dir.path(), "pasted-1", style, &unconfined()),
                ClipboardPaste::Text(text.to_string())
            );
            std::fs::remove_file(&path).unwrap();
        }
    }

    /// An image type hrdr cannot attach (a BMP, say) is refused by name rather
    /// than falling through as if the clipboard had been empty.
    #[test]
    fn refuses_an_image_type_it_cannot_attach() {
        let dir = tempfile::tempdir().unwrap();
        let bmp = MimeType::Custom("image/bmp".to_string());
        let m = mock(Capabilities::all());
        m.preset_available(Selection::Clipboard, Ok(vec![bmp.clone()]));
        m.preset_get(
            Selection::Clipboard,
            bmp,
            Ok(b"BM\x00\x00\x00\x00".to_vec()),
        );
        let cb = Some(Clipboard::with_backend(Box::new(m)));

        match clipboard_paste(&cb, dir.path(), "pasted-1", true, &unconfined()) {
            ClipboardPaste::Refused(why) => assert!(why.contains("PNG, JPEG"), "{why}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// A backend that cannot do images (OSC 52) says so instead of reporting an
    /// empty clipboard, so a user looking at an image they just copied is told
    /// why it did not arrive.
    #[test]
    fn says_so_when_the_backend_cannot_read_images() {
        let dir = tempfile::tempdir().unwrap();
        let m = mock(Capabilities::READ | Capabilities::WRITE);
        m.preset_get(Selection::Clipboard, MimeType::Text, Ok(Vec::new()));
        let cb = Some(Clipboard::with_backend(Box::new(m)));

        match clipboard_paste(&cb, dir.path(), "pasted-1", true, &unconfined()) {
            ClipboardPaste::Refused(why) => assert!(why.contains("can't read images"), "{why}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// An image-capable clipboard holding nothing is empty, and says only that.
    #[test]
    fn reports_an_empty_clipboard_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let m = mock(Capabilities::all());
        m.preset_get(Selection::Clipboard, MimeType::Text, Ok(Vec::new()));
        let cb = Some(Clipboard::with_backend(Box::new(m)));

        assert_eq!(
            clipboard_paste(&cb, dir.path(), "pasted-1", true, &unconfined()),
            ClipboardPaste::Empty
        );
    }

    /// No clipboard at all — the platform has none, or it failed to open.
    #[test]
    fn no_backend_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            clipboard_paste(&None, dir.path(), "pasted-1", true, &unconfined()),
            ClipboardPaste::Unavailable
        );
    }

    /// The summary names the file, its type and its size — what both the
    /// composer's status line and the transcript row are built from.
    #[test]
    fn summary_names_the_file_its_type_and_its_size() {
        let a =
            hrdr_tools::Attachment::new(png(2048), hrdr_tools::MediaType::Png, "shot.png").unwrap();
        assert_eq!(attachment_summary(&a), "shot.png (image/png, 2.0 KB)");

        // 24 raw bytes — a multiple of three, so the size back out of the base64
        // length is exact.
        let exact =
            hrdr_tools::Attachment::new(png(16), hrdr_tools::MediaType::Png, "tiny.png").unwrap();
        assert_eq!(attachment_summary(&exact), "tiny.png (image/png, 24 B)");

        // 16 raw bytes, which base64 pads out to 24 characters: reading the size
        // back off the encoded length rounds up by the padding, and never by more
        // than the two bytes pinned here. Invisible at any real attachment's size,
        // and the attachment does not carry its raw length to do better with.
        let padded =
            hrdr_tools::Attachment::new(png(8), hrdr_tools::MediaType::Png, "odd.png").unwrap();
        assert_eq!(attachment_summary(&padded), "odd.png (image/png, 18 B)");
    }

    /// A clipboard `text/uri-list` naming a file follows the shared path table
    /// through `read_attach_media`: inside, outside, secret, missing, link out
    /// and FIFO, jailed and not.
    #[test]
    fn clipboard_file_uri_follows_the_path_table_jailed_and_not() {
        let uri_clipboard = |path: &Path| {
            let writer = mock(Capabilities::all());
            let handle = writer.handle();
            let scribe = Clipboard::with_backend(Box::new(writer));
            scribe
                .set_uri_list(Selection::Clipboard, &[Uri::File(path.to_path_buf())])
                .unwrap();
            let uri_bytes = handle.set_calls()[0].bytes.clone();
            let m = mock(Capabilities::all());
            m.preset_available(Selection::Clipboard, Ok(vec![MimeType::UriList]));
            m.preset_get(Selection::Clipboard, MimeType::UriList, Ok(uri_bytes));
            Some(Clipboard::with_backend(Box::new(m)))
        };

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("inside.png"), png(32)).unwrap();
        let outside_file = outside.join("out.png");
        std::fs::write(&outside_file, png(32)).unwrap();
        std::fs::write(root.join(".env"), png(32)).unwrap();
        let link = root.join("link.png");
        let have_link = hrdr_test_support::symlink_or_skip(&outside_file, &link);
        let fifo = root.join("fifo");
        #[cfg(unix)]
        let have_fifo = {
            hrdr_test_support::mkfifo(&fifo);
            true
        };
        #[cfg(not(unix))]
        let have_fifo = false;

        let jail = hrdr_tools::SandboxPolicy::for_agent(hrdr_tools::SandboxMode::Jail, &root, &[]);
        let free = hrdr_tools::SandboxPolicy::unconfined();
        let mut cases: Vec<(PathBuf, bool, bool)> = vec![
            (root.join("inside.png"), true, true),
            (outside_file.clone(), false, true),
            (root.join(".env"), false, false),
            (root.join("missing.png"), false, false),
        ];
        if have_link {
            cases.push((link, false, true));
        }
        if have_fifo {
            cases.push((fifo, false, false));
        }
        for (path, jailed, unconfined) in cases {
            for (mode, policy, expected) in [("jail", &jail, jailed), ("none", &free, unconfined)] {
                let got = if path.file_name().is_some_and(|n| n == "fifo") {
                    let path = path.clone();
                    let root = root.clone();
                    let policy = policy.clone();
                    hrdr_test_support::bounded_call(move || {
                        let cb = {
                            let writer = mock(Capabilities::all());
                            let handle = writer.handle();
                            let scribe = Clipboard::with_backend(Box::new(writer));
                            scribe
                                .set_uri_list(Selection::Clipboard, &[Uri::File(path.clone())])
                                .unwrap();
                            let uri_bytes = handle.set_calls()[0].bytes.clone();
                            let m = mock(Capabilities::all());
                            m.preset_available(Selection::Clipboard, Ok(vec![MimeType::UriList]));
                            m.preset_get(Selection::Clipboard, MimeType::UriList, Ok(uri_bytes));
                            Some(Clipboard::with_backend(Box::new(m)))
                        };
                        matches!(
                            clipboard_paste(&cb, &root, "pasted-1", true, &policy),
                            ClipboardPaste::Refused(_)
                        )
                    })
                } else {
                    let cb = uri_clipboard(&path);
                    let got = clipboard_paste(&cb, &root, "pasted-1", true, policy);
                    assert_eq!(
                        matches!(got, ClipboardPaste::Media(_)),
                        expected,
                        "clipboard path {} in {mode} mode: {got:?}",
                        path.display()
                    );
                    if !expected {
                        assert!(matches!(got, ClipboardPaste::Refused(_)), "{got:?}");
                    }
                    continue;
                };
                assert!(
                    got,
                    "clipboard FIFO in {mode} must be refused without blocking"
                );
            }
        }
    }
}

#[cfg(test)]
mod goal_helpers_tests {
    use super::goal_popup_text;
    use hrdr_agent::Goal;

    /// The popup's heading is the goal's status, and the goal is its one row,
    /// marked `○` when pending and `⏸` when paused.
    #[test]
    fn the_goal_popup_shows_the_goal_under_its_status() {
        let mut goal = Goal::new("keep releases green".to_string());
        assert_eq!(
            goal_popup_text(&goal),
            "goal — pending\n\n○ keep releases green"
        );
        goal.pause();
        assert_eq!(
            goal_popup_text(&goal),
            "goal — paused\n\n⏸ keep releases green"
        );
    }

    /// A goal's text can carry the line breaks `normalize_goal_content`
    /// keeps; the popup is the only place the text is shown now, so it must not
    /// let one goal masquerade as two.
    #[test]
    fn a_goal_with_line_breaks_is_still_one_popup_row() {
        let goal = Goal::new("line one\nline two\tindented".to_string());
        let text = goal_popup_text(&goal);
        assert_eq!(text.lines().count(), 3, "header, blank, one row: {text:?}");
        assert!(text.contains("line one line two indented"), "{text:?}");
    }
}
