//! Representation-independent helpers shared by hrdr's frontends: path
//! resolution, `@file` discovery (gitignore-aware), git branch + cwd display,
//! and small argument parsers (`/goto` durations, `/copy` message ranges,
//! fenced-code extraction). No UI, no rendering — pure logic + filesystem.

use std::path::{
    Path,
    PathBuf,
};

/// Strip trailing punctuation that may follow a token in running prose
/// (`, . ; : ) ] }`) — an `@mention`, a `todo#N`/`task#N` reference — leaving
/// the resolvable name intact.
fn trim_token(s: &str) -> &str {
    s.trim_end_matches([',', '.', ';', ':', ')', ']', '}'])
}

/// If `input` mentions a known agent via `@name` (matching one of `names`,
/// case-insensitively), return `(canonical_name, input_without_that_token)`
/// with the doubled horizontal whitespace the splice leaves tidied (newlines
/// elsewhere are kept). `@`-tokens that don't match an agent are left alone
/// (they may be `@file` mentions). Only the first match is honored.
pub fn extract_agent_mention(input: &str, names: &[String]) -> Option<(String, String)> {
    // Track each token's byte offset through the iteration instead of
    // re-searching the input: the first occurrence of a token's bytes can live
    // inside an earlier word (`foo@explorer` contains `@explorer`), which a
    // `find` would splice out of the wrong place.
    let mut offset = 0;
    for raw in input.split_whitespace() {
        // split_whitespace skips the whitespace runs between tokens; mirror
        // that here (advancing by full chars) so `offset` lands on the start
        // of the current token.
        while offset < input.len() {
            let c = input[offset..].chars().next().unwrap();
            if !c.is_whitespace() {
                break;
            }
            offset += c.len_utf8();
        }
        let start = offset;
        offset += raw.len();
        let Some(tok) = raw.strip_prefix('@') else {
            continue;
        };
        let tok = trim_token(tok);
        if tok.is_empty() {
            continue;
        }
        if let Some(canon) = names.iter().find(|n| n.eq_ignore_ascii_case(tok)) {
            // Drop the matched `@name` token, then tidy only the doubled/edge
            // horizontal whitespace it leaves behind at the splice point.
            // Collapsing whitespace over the *whole* body (as a blanket
            // `split_whitespace().join(" ")` would) flattens every newline and
            // fenced code block in the message, not just the token's own
            // spacing — so only the splice site is touched, and only
            // spaces/tabs there, leaving newlines elsewhere intact.
            let end = start + raw.len();
            let before = &input[..start];
            let after = &input[end..];
            let before_trimmed = before.trim_end_matches([' ', '\t']);
            let after_trimmed = after.trim_start_matches([' ', '\t']);
            // Only re-insert a single space when *both* sides actually had
            // horizontal whitespace trimmed off (the "doubled space"
            // scenario). When a side borders a newline instead, that newline
            // is already the separator — don't add a stray space next to it.
            let both_sides_had_space =
                before_trimmed.len() != before.len() && after_trimmed.len() != after.len();
            let mut cleaned = String::with_capacity(before_trimmed.len() + after_trimmed.len() + 1);
            cleaned.push_str(before_trimmed);
            if both_sides_had_space {
                cleaned.push(' ');
            }
            cleaned.push_str(after_trimmed);
            return Some((canon.clone(), cleaned));
        }
    }
    None
}

/// Wrap a message directed at `@agent` with a directive that tells the main
/// agent to handle it by delegating to that sub-agent via the `agent` tool.
pub fn agent_mention_message(agent: &str, body: &str) -> String {
    format!(
        "[Directed to the `{agent}` agent — handle this request by delegating it to the \
         `{agent}` sub-agent via the agent tool (agent=\"{agent}\").]\n\n{body}"
    )
}

/// Size cap applied to file contents inlined from an `@file` mention: text past
/// this is cut on a char boundary and marked truncated. It is a context-window
/// guard for inlined text only — an image/PDF attachment is not capped by it
/// (the request's own attachment ceiling applies instead).
pub const MAX_ATTACH_BYTES: usize = 100 * 1024;

/// Expand `@path` mentions in `input` (resolved under `cwd`) for sending to the
/// model: a **file** contributes its contents, truncated at
/// [`MAX_ATTACH_BYTES`] on a char boundary; a file whose **bytes** are an image
/// or a PDF contributes an [`Outgoing::attachments`] entry instead, since those
/// bytes are not text and never were; a **directory** contributes a
/// one-level listing of what it holds, since a directory is a pointer at files
/// to read rather than content itself.
/// Each distinct path is attached once under a trailing "Referenced paths"
/// section; a missing path or an ordinary word is quiet, while an existing path
/// that cannot be attached (refused, unreadable or not text) is reported in
/// [`Outgoing::notices`]. Returns `input` unchanged when nothing resolves. The
/// display copy should keep the bare `@path`; only the sent copy carries the
/// expansion.
pub fn expand_mentions(
    policy: &hrdr_tools::SandboxPolicy,
    input: &str,
    cwd: &Path,
    unix_style_paths: bool,
) -> String {
    expand_mentions_tracked(policy, input, cwd, unix_style_paths).into_text()
}

/// A prepared outgoing message: the text the model reads and the image/PDF
/// [`hrdr_tools::Attachment`]s that ride **beside** that text.
///
/// The fields are private on purpose, because the two halves are only correct
/// together. [`Self::into_steer`] hands over the attachments *and* the label line
/// each one needs ("Image 1: shot.png") so the model can tell which file it is
/// looking at; [`Self::into_text`] is for a caller that cannot carry them, and
/// drops the labels along with the bytes. Text that names an image the request
/// never carried would tell the model it had been shown something it had not.
///
/// The label block itself is rendered by
/// [`hrdr_agent::Steer::with_labelled_attachments`] — the same call the main
/// agent's own `task` / `session_message` messages go through, so a sub-agent's
/// message reads the same whoever sent it.
#[derive(Debug, Clone, Default)]
pub struct Outgoing {
    /// The expanded text, *without* the attachment labels — those are appended by
    /// [`Self::into_steer`], and only when the attachments travel with it.
    text: String,
    attachments: Vec<hrdr_tools::Attachment>,
    /// One line per mention that named an existing path hrdr could not attach
    /// (refused, unreadable, not text), so a caller can tell the user instead of
    /// dropping it silently.
    notices: Vec<String>,
}

impl Outgoing {
    /// The expanded text on its own, as a caller that carries no attachments
    /// sees it.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The image/PDF attachments this message carries, in mention order.
    pub fn attachments(&self) -> &[hrdr_tools::Attachment] {
        &self.attachments
    }

    /// Lines naming mentions that named an existing path but were not attached,
    /// with the reason; a missing mention or an ordinary word stays empty.
    pub fn notices(&self) -> &[String] {
        &self.notices
    }

    /// Attach `more` alongside whatever the text's own `@mentions` produced.
    ///
    /// For attachments that have no mention to come from — bytes pasted off the
    /// clipboard, which never had a path — so they pick up the same labels and
    /// travel on the same [`Self::into_steer`] as a mentioned file. They land
    /// after the mentioned ones, which is the order the labels then number them
    /// in.
    pub fn attach(&mut self, more: Vec<hrdr_tools::Attachment>) {
        self.attachments.extend(more);
    }

    /// The text alone, for a caller with no way to carry attachments.
    ///
    /// The attachments are dropped **and so are their labels**, leaving the text
    /// exactly as it would have been had the mention resolved to nothing — which
    /// is what an `@shot.png` did before attachments existed.
    pub fn into_text(self) -> String {
        self.text
    }

    /// The message as one queued [`hrdr_agent::Steer`] — labelled text and the
    /// attachments it names, together. `display` is what the user typed.
    ///
    /// The labelling is [`hrdr_agent::Steer::with_labelled_attachments`], the
    /// one renderer of that block: the same call `task` and `session_message` make
    /// for a message the main agent sends on the user's behalf. Nothing about
    /// the message a sub-agent receives may depend on which of the two sent it.
    pub fn into_steer(self, display: impl Into<String>) -> hrdr_agent::Steer {
        hrdr_agent::Steer::new(self.text, display).with_labelled_attachments(self.attachments)
    }
}

/// A mention that names a missing path stays quiet, and so does a relative prose
/// token refused only because of a colon (`@alice:hello`, `@click="a:b"`): on
/// Windows a colon in a relative component is a form refusal, not an existing
/// file worth reporting.
fn mention_error_is_quiet(rel: &str, err: &anyhow::Error) -> bool {
    hrdr_tools::is_missing_read_error(err)
        || is_relative_colon_form_refusal(rel, hrdr_tools::is_read_form_refusal(err))
}

fn is_relative_colon_form_refusal(rel: &str, form_refused: bool) -> bool {
    form_refused && rel.contains(':') && !Path::new(rel).is_absolute()
}

/// [`expand_mentions`], plus the attachments the text cannot carry (see
/// [`Outgoing`]).
pub fn expand_mentions_tracked(
    policy: &hrdr_tools::SandboxPolicy,
    input: &str,
    cwd: &Path,
    unix_style_paths: bool,
) -> Outgoing {
    // (label, body). A directory listing is a pointer at files, not their content.
    let mut attached: Vec<(String, String)> = Vec::new();
    let mut attachments: Vec<hrdr_tools::Attachment> = Vec::new();
    let mut notices: Vec<String> = Vec::new();
    // Every mention that resolved to something, so a path mentioned twice is
    // carried once whichever half of the message it landed in.
    let mut seen: Vec<String> = Vec::new();
    for raw in input.split_whitespace() {
        let Some(rel) = raw.strip_prefix('@') else {
            continue;
        };
        // A trailing `/` is how a directory is spelled (and what completion
        // inserts); strip it for resolution but keep the label honest below.
        let rel = trim_token(rel);
        let rel = rel.strip_suffix('/').unwrap_or(rel);
        if rel.is_empty() || seen.iter().any(|s| s == rel) {
            continue;
        }
        // A directory is pointed at, not inlined: attach what it contains so the
        // model can pick what to read, instead of the mention silently doing
        // nothing. What the listing names stays a name: a directory of
        // screenshots is a pointer at fifty files, not an instruction to send
        // fifty images.
        match hrdr_tools::read_attach_dir(policy, rel, cwd, unix_style_paths) {
            Ok(listing) => {
                seen.push(rel.to_string());
                attached.push((format!("{rel}/"), listing));
                continue;
            }
            // A regular file is tried as a file below; a missing path stays
            // quiet (a word that only looks like a mention).
            Err(e) if hrdr_tools::is_not_a_directory_error(&e) => {}
            Err(e) if mention_error_is_quiet(rel, &e) => continue,
            Err(e) => {
                seen.push(rel.to_string());
                notices.push(format!("can't attach @{rel}: {e}"));
                continue;
            }
        }
        // The bytes decide, not the extension: an image or PDF rides beside the
        // text as an attachment, and everything else — including a `.png` that
        // holds text — goes down the text path below.
        match hrdr_tools::read_attach_media(policy, rel, cwd, unix_style_paths) {
            Ok(Some(a)) => {
                seen.push(rel.to_string());
                attachments.push(a);
                continue;
            }
            // Not a type hrdr can attach: read it as text.
            Ok(None) => {}
            Err(e) if mention_error_is_quiet(rel, &e) => continue,
            Err(e) => {
                seen.push(rel.to_string());
                notices.push(format!("can't attach @{rel}: {e}"));
                continue;
            }
        }
        match hrdr_tools::read_attach_file(
            policy,
            rel,
            cwd,
            Some(MAX_ATTACH_BYTES),
            unix_style_paths,
        ) {
            Ok(text) => {
                seen.push(rel.to_string());
                attached.push((rel.to_string(), text));
            }
            Err(e) if mention_error_is_quiet(rel, &e) => {}
            Err(e) => {
                seen.push(rel.to_string());
                notices.push(format!("can't attach @{rel}: {e}"));
            }
        }
    }
    if attached.is_empty() {
        return Outgoing {
            text: input.to_string(),
            attachments,
            notices,
        };
    }
    let mut out = String::from(input);
    out.push_str("\n\n--- Referenced paths (via @) ---\n");
    for (rel, text) in attached {
        // A directory's block says what it is, so a listing is never mistaken for
        // the file content the same syntax attaches.
        let what = if rel.ends_with('/') {
            " (directory listing, one level)"
        } else {
            ""
        };
        let label = hrdr_tools::display_path(Path::new(&rel), unix_style_paths);
        out.push_str(&format!("\n=== {label}{what} ===\n{text}\n"));
    }
    Outgoing {
        text: out,
        attachments,
        notices,
    }
}

/// The receiving agent's inputs to message preparation besides its cwd and
/// project policy: the sub-agent names `@name` routes to, its TODO list for
/// `todo#N` references, and its registered tool names for the built-in skill
/// gate ([`crate::retain_skills_for_tools`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct OutgoingAgent<'a> {
    /// Sub-agent names for `@name` mention routing.
    pub names: &'a [String],
    /// The agent's TODO list for `todo#N` / `task#N` expansion.
    pub todos: &'a [hrdr_tools::TodoItem],
    /// The agent's registered tool names
    /// ([`hrdr_agent::AgentHandle::skill_tool_names`]), which gate built-in
    /// skills.
    pub tools: &'a [String],
}

/// Prepare an outgoing user message for sending to the model: expand a
/// `:command` invocation into its prompt template (via [`crate::expand_command`]),
/// then `@file` mentions into their contents (via [`expand_mentions`]) and,
/// when an `@agent` mention matches a known sub-agent name, wrap the body in a
/// delegation directive (via [`agent_mention_message`]). This is the canonical
/// "input → sent" transform shared by the TUI and the headless runner; the
/// display copy keeps the raw input.
///
/// `project` is the session's own answer to "may this directory's files steer
/// it" — see [`prepare_outgoing_tracked`].
pub fn prepare_outgoing(
    policy: &hrdr_tools::SandboxPolicy,
    input: &str,
    agent: &OutgoingAgent<'_>,
    cwd: &Path,
    project: hrdr_agent::ProjectInstructions,
    unix_style_paths: bool,
) -> String {
    prepare_outgoing_tracked(
        policy,
        input,
        &OutgoingAgent {
            todos: &[],
            ..*agent
        },
        cwd,
        project,
        unix_style_paths,
    )
    .into_text()
}

/// [`prepare_outgoing`], as the [`Outgoing`] it really is: the text and the
/// attachments an `@image.png` / `@doc.pdf` mention produced. `agent.todos` is
/// the agent's TODO list, used to expand `todo#N` / `task#N` references (see
/// [`expand_todo_refs`]).
///
/// `project` decides whether a `:name` may resolve to a **project** command or
/// skill (`.hrdr/commands`, `.claude/skills`, …). It is the receiving agent's
/// own [`hrdr_agent::Agent::project_instructions`], never re-derived here: this
/// is the path that turns a typed `:name` into the text the model receives, so
/// a session the user declined to trust must not expand the repository's own
/// files through it. Built-ins resolve either way.
///
/// `agent.tools` is the receiving agent's registered tool names: discovered
/// skills pass through [`crate::retain_skills_for_tools`], so a built-in skill
/// the agent cannot load is not expanded from a typed `:name` either.
pub fn prepare_outgoing_tracked(
    policy: &hrdr_tools::SandboxPolicy,
    input: &str,
    agent: &OutgoingAgent<'_>,
    cwd: &Path,
    project: hrdr_agent::ProjectInstructions,
    unix_style_paths: bool,
) -> Outgoing {
    // A `:command` template or `:skill` body may itself carry `@file` / `@agent`
    // mentions — they get the same expansion below.
    let expanded;
    let input = if input.trim_start().starts_with(':') {
        let commands = crate::discover_commands(cwd, project);
        let mut skills = crate::discover_skills(cwd, project);
        crate::retain_skills_for_tools(&mut skills, agent.tools);
        match crate::expand_invocation(input, &commands.commands, &skills.skills, unix_style_paths)
        {
            Some(prompt) => {
                expanded = prompt;
                expanded.as_str()
            }
            None => input, // not a known command or skill: send verbatim
        }
    } else {
        input
    };
    match extract_agent_mention(input, agent.names) {
        Some((agent_name, body)) => {
            let mut out = expand_mentions_tracked(policy, &body, cwd, unix_style_paths);
            out.text =
                agent_mention_message(&agent_name, &expand_todo_refs(&out.text, agent.todos));
            out
        }
        None => {
            let mut out = expand_mentions_tracked(policy, input, cwd, unix_style_paths);
            out.text = expand_todo_refs(&out.text, agent.todos);
            out
        }
    }
}

/// Expand `todo#N` / `task#N` mentions in `input` by appending each distinct
/// referenced item's content under a "Referenced todos" section, mirroring the
/// `@file` section style. A token is resolved against the item with `id == N`;
/// tokens that match no item (or reference an id-0, unassigned legacy item) are
/// left alone, like an unresolved `@path`. Returns `input` unchanged when
/// nothing matches.
pub fn expand_todo_refs(input: &str, todos: &[hrdr_tools::TodoItem]) -> String {
    let mut matched: Vec<&hrdr_tools::TodoItem> = Vec::new();
    for raw in input.split_whitespace() {
        let Some(num) = raw
            .strip_prefix("todo#")
            .or_else(|| raw.strip_prefix("task#"))
        else {
            continue;
        };
        let num = trim_token(num);
        let Ok(id) = num.parse::<u64>() else {
            continue;
        };
        if id == 0 {
            continue; // unassigned — nothing to reference
        }
        let Some(t) = todos.iter().find(|t| t.id == id) else {
            continue; // unknown id: leave the token alone
        };
        if !matched.iter().any(|m| m.id == id) {
            matched.push(t);
        }
    }
    if matched.is_empty() {
        return input.to_string();
    }
    let mut out = String::from(input);
    out.push_str("\n\n--- Referenced todos ---\n");
    for t in matched {
        out.push_str(&format!(
            "\n=== #{}: {} ===\n{}\n",
            t.id, t.status, t.content
        ));
    }
    out
}

/// Largest byte index `<= index` that lands on a UTF-8 char boundary of `s`.
pub use hrdr_tools::floor_char_boundary;

/// Resolve `path` against `base`: absolute paths pass through unchanged,
/// relative ones are joined onto `base`.
pub use hrdr_tools::resolve_under;

/// Display form of a directory, with the home directory collapsed to `~`.
///
/// Lives in `hrdr-agent` because command discovery labels each command's source
/// with it, and the agent owns command discovery; re-exported so the frontends
/// (chrome, pickers) render paths identically.
pub use hrdr_agent::display_dir;

/// Keeps a config watch alive; drop it to stop watching.
///
/// Field order is the drop order, and it matters: the watcher (and the poller,
/// aborted in `Drop`) must release their `Sender` clones before `_debounce_tx`
/// does, or the debounce thread's channel never disconnects and the thread
/// leaks.
pub struct ConfigWatcherGuard {
    _watcher: Option<notify::RecommendedWatcher>,
    poller: Option<tokio::task::JoinHandle<()>>,
    _debounce_tx: Option<std::sync::mpsc::Sender<()>>,
}

impl Drop for ConfigWatcherGuard {
    fn drop(&mut self) {
        if let Some(p) = self.poller.take() {
            p.abort();
        }
    }
}

/// How long the config watcher waits for the dust to settle before reloading.
/// A single editor save emits a burst of filesystem events (truncate, write,
/// chmod, rename); reacting to each one would reload — and announce the reload —
/// several times per save.
pub const CONFIG_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(100);

/// Coalesce a stream of change pings into one `on_change` call per quiet period.
///
/// Blocks until a ping arrives, then keeps swallowing pings until `window`
/// passes with none — so a burst of ten events 50ms apart fires exactly once,
/// `window` after the *last* of them. Returns when the sender is dropped.
fn debounce_loop(
    rx: std::sync::mpsc::Receiver<()>,
    window: std::time::Duration,
    on_change: impl Fn(),
) {
    use std::sync::mpsc::RecvTimeoutError;
    while rx.recv().is_ok() {
        // Swallow the rest of the burst; each new ping restarts the window.
        loop {
            match rx.recv_timeout(window) {
                Ok(()) => continue,
                Err(RecvTimeoutError::Timeout) => break,
                // Watcher dropped mid-burst: fire nothing, we're shutting down.
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        on_change();
    }
}

/// The directory a config file lives in: a relative path without one
/// (`config.toml`) is in `.`.
fn config_dir_of(file: &Path) -> Option<&Path> {
    let dir = file.parent()?;
    Some(if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    })
}

/// A file's stamp: the path `canonicalize` resolves it to (`None` while it
/// does not resolve), its modified time and its byte length. The one stamp of
/// a file — the config poller compares it, and so does the TUI's reload guard.
/// The resolved path is what tells a link that now names another file from the
/// one it named before, when time and length are equal; a missing file is
/// `(None, None, None)`, so its appearance is a change too.
pub fn file_stamp(path: &Path) -> (Option<PathBuf>, Option<std::time::SystemTime>, Option<u64>) {
    let resolved = std::fs::canonicalize(path).ok();
    let (modified, len) = match std::fs::metadata(path) {
        Ok(meta) => (meta.modified().ok(), Some(meta.len())),
        Err(_) => (None, None),
    };
    (resolved, modified, len)
}

/// Watch the user config file, invoking `on_change` (from a background thread)
/// once per burst of modifications — the unified hot-reload source for both
/// frontends.
///
/// One rule for every file, hrdr's own first: every file is polled every 2 s
/// for a stamp change — the path `canonicalize` resolves it to, its modified
/// time and its length — and the directories the files live in are watched as
/// well where that works, which only makes a change land sooner. The resolved
/// path in the stamp is what catches a link that is swapped, a file that
/// becomes a link and a directory made later; the poll catches an event that
/// never arrived. hrdr's own config directory is created; no other directory
/// is.
///
/// An event and the next poll can both call back for one edit: hrdr's reload
/// has a stamp guard and hudr's only drops a cache, so the second call is
/// harmless.
///
/// `extra_files` are covered by the same rule: an event naming one of them
/// fires `on_change` too, while other files in a watched directory do not.
///
/// Must be called inside a tokio runtime: the poller is a tokio task.
///
/// Events are debounced by [`CONFIG_DEBOUNCE`], so one editor save triggers one
/// reload no matter how many filesystem events it emits. The callback should
/// just ping the frontend's channel; dedup of self-inflicted writes (persisting
/// a setting) is still the receiver's job.
pub fn watch_config(
    on_change: impl Fn() + Send + Sync + 'static,
    extra_files: &[PathBuf],
) -> ConfigWatcherGuard {
    use notify::{
        RecursiveMode,
        Watcher,
    };
    // Every event source pings this channel; the debounce thread is the only
    // caller of `on_change`.
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || debounce_loop(rx, CONFIG_DEBOUNCE, on_change));

    // hrdr's own config first, then the further files.
    let mut files: Vec<PathBuf> = Vec::new();
    if let Some(path) = hrdr_agent::config_file_path() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        files.push(path);
    }
    files.extend_from_slice(extra_files);

    // The directories the files live in — a relative path without one is in
    // `.` — each attempted once, in file order.
    let mut dirs: Vec<PathBuf> = Vec::new();
    for file in &files {
        if let Some(dir) = config_dir_of(file)
            && !dirs.iter().any(|watched| watched == dir)
        {
            dirs.push(dir.to_path_buf());
        }
    }

    // The file names whose events fire the callback. An event's path need not
    // be spelled like ours (on macOS, for example), so a name is matched in any
    // watched directory; a needless call is harmless, the receivers dedup.
    let names: Vec<std::ffi::OsString> = files
        .iter()
        .filter_map(|file| file.file_name().map(std::ffi::OsStr::to_os_string))
        .collect();

    // Each directory is watched on its own: one that cannot be watched —
    // missing at this point or unwatchable — only loses its events, which the
    // poller below covers either way.
    let mut watcher = None;
    if !dirs.is_empty() {
        let tx = tx.clone();
        if let Ok(mut created) =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                if let Ok(event) = res
                    && event.paths.iter().any(|path| {
                        let file_name = path.file_name();
                        names.iter().any(|name| Some(name.as_os_str()) == file_name)
                    })
                {
                    let _ = tx.send(());
                }
            })
        {
            let mut watched_any = false;
            for dir in &dirs {
                if created.watch(dir, RecursiveMode::NonRecursive).is_ok() {
                    watched_any = true;
                }
            }
            if watched_any {
                watcher = Some(created);
            }
        }
    }

    // Every file is polled, watch or no watch. The first stamp is taken here,
    // before returning, so an edit before the task's first tick is already in
    // the baseline it compares against.
    let initial: Vec<_> = files.iter().map(|path| file_stamp(path)).collect();
    let poller = if files.is_empty() {
        None
    } else {
        let tx = tx.clone();
        Some(tokio::spawn(async move {
            let mut last = initial;
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
            loop {
                tick.tick().await;
                let now: Vec<_> = files.iter().map(|path| file_stamp(path)).collect();
                if now != last {
                    last = now;
                    if tx.send(()).is_err() {
                        return; // guard dropped
                    }
                }
            }
        }))
    };
    ConfigWatcherGuard {
        _watcher: watcher,
        poller,
        _debounce_tx: Some(tx),
    }
}

/// Build the `@file` completion index off the UI thread — [`walk_files`] can
/// touch tens of thousands of directory entries, which would stall a frame if
/// run inline. Runs on a blocking task; `on_done` receives the file list there
/// (send it back through your UI channel).
///
/// Each entry is `(path, lowercase_path)`: the lowercase form is computed once
/// here, so a keystroke's ranking pass ([`crate::rank_file_matches`]) never
/// re-lowercases the index. Memory trade: one extra String per indexed path,
/// built once per tree walk.
pub fn spawn_file_index(
    cwd: PathBuf,
    policy: std::sync::Arc<hrdr_tools::SandboxPolicy>,
    on_done: impl FnOnce(Vec<(String, String)>) + Send + 'static,
) {
    tokio::task::spawn_blocking(move || {
        on_done(
            walk_files(&cwd, &policy)
                .into_iter()
                .map(|p| {
                    let lower = p.to_ascii_lowercase();
                    (p, lower)
                })
                .collect(),
        );
    });
}

/// Largest `HEAD` file worth reading for the status bar; a real one is tiny.
const GIT_HEAD_MAX_BYTES: u64 = 4096;

/// Read one small git metadata file through the guarded read seam, bounded.
fn read_git_metadata(
    policy: &hrdr_tools::SandboxPolicy,
    cwd: &Path,
    path: &Path,
    unix_style_paths: bool,
) -> Option<String> {
    let (file, _canon) = hrdr_tools::open_read_file(policy, cwd, path, unix_style_paths).ok()?;
    read_small_utf8(file)
}

/// Read a small metadata handle as UTF-8, refusing anything past the cap.
fn read_small_utf8(file: std::fs::File) -> Option<String> {
    use std::io::Read;

    let mut bytes = Vec::new();
    file.take(GIT_HEAD_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > GIT_HEAD_MAX_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Current git branch (or short detached-HEAD sha) by walking up from `cwd` to
/// the repo root and reading `.git/HEAD`. Cheap, no subprocess; every read
/// goes through the sandbox's guarded open, so a jailed session does not follow
/// a git link outside its readable roots and a non-regular/oversized `HEAD`
/// cannot hang or eat memory.
pub fn git_branch(
    cwd: &Path,
    policy: &hrdr_tools::SandboxPolicy,
    unix_style_paths: bool,
) -> Option<String> {
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        let git = d.join(".git");
        match hrdr_tools::open_read_file(policy, d, &git, unix_style_paths) {
            Ok((file, _canon)) => {
                // A `.git` file (worktree/submodule) holds a gitdir pointer.
                if let Some(content) = read_small_utf8(file)
                    && let Some(p) = content.strip_prefix("gitdir:")
                {
                    // A relative gitdir is relative to the directory containing
                    // the `.git` file, not the process cwd.
                    let gitdir = Path::new(p.trim());
                    let head = gitdir.join("HEAD");
                    let head = if head.is_absolute() {
                        head
                    } else {
                        d.join(head)
                    };
                    return read_git_metadata(policy, d, &head, unix_style_paths)
                        .and_then(|h| parse_head(&h));
                }
            }
            // `.git` is a directory: its HEAD decides, and an unreadable one is
            // None rather than a walk to a parent repository.
            Err(e) if hrdr_tools::is_not_a_regular_file_error(&e) => {
                return read_git_metadata(policy, d, Path::new(".git/HEAD"), unix_style_paths)
                    .and_then(|h| parse_head(&h));
            }
            Err(_) => {}
        }
        dir = d.parent();
    }
    None
}

fn parse_head(head: &str) -> Option<String> {
    let head = head.trim();
    match head.strip_prefix("ref: refs/heads/") {
        Some(branch) => Some(branch.to_string()),
        None if !head.is_empty() => Some(head.chars().take(7).collect()),
        None => None,
    }
}

/// The last fenced (```…```) code block in markdown `md`, without the fences.
pub fn last_fenced_block(md: &str) -> Option<String> {
    let mut blocks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_block = false;
    for line in md.lines() {
        if line.trim_start().starts_with("```") {
            if in_block {
                blocks.push(std::mem::take(&mut cur));
                in_block = false;
            } else {
                in_block = true;
                cur.clear();
            }
        } else if in_block {
            cur.push_str(line);
            cur.push('\n');
        }
    }
    blocks
        .into_iter()
        .next_back()
        .map(|b| b.trim_end().to_string())
        .filter(|b| !b.is_empty())
}

/// Parse a relative duration like `30s`, `5m`, `1h`, `2d` into seconds.
pub fn parse_duration(s: &str) -> Option<i64> {
    let s = s.trim();
    let (digits, mult) = if let Some(n) = s.strip_suffix('s') {
        (n, 1)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3600)
    } else {
        let n = s.strip_suffix('d')?;
        (n, 86_400)
    };
    digits.trim().parse::<i64>().ok().map(|v| v * mult)
}

/// Parse a message spec: `N` → `(N, N)`, or `N-M` → `(N, M)` (1-based,
/// inclusive). Returns `None` for invalid or zero/reversed ranges.
pub fn parse_msg_range(spec: &str) -> Option<(usize, usize)> {
    if let Some((a, b)) = spec.split_once('-') {
        let a: usize = a.trim().parse().ok()?;
        let b: usize = b.trim().parse().ok()?;
        (a >= 1 && b >= a).then_some((a, b))
    } else {
        let n: usize = spec.trim().parse().ok()?;
        (n >= 1).then_some((n, n))
    }
}

/// Max files indexed and max directory depth walked for `@file` completion.
const WALK_MAX_FILES: usize = 20_000;
const WALK_MAX_DEPTH: usize = 12;

/// Directory names skipped by the fallback walk (non-git projects) and by the
/// recursive file watcher.
pub const WALK_SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".cache",
    "dist",
    "build",
    ".next",
    "vendor",
    ".venv",
    "__pycache__",
];

/// Collect relative paths under `root` for `@` completion — files, plus
/// **directories with a trailing `/`**, since `@dir/` attaches a listing and so
/// has to be selectable. In a git repo, walks through `TreeWalkBuilder`:
/// `.gitignore`/`.ignore` apply, global gitignore rules are off everywhere, and
/// parent rules and `.git/info/exclude` are off both in jail and when an
/// ancestor fails the guard; outside a git repo, falls back to a manual walk
/// that skips known VCS/build and hidden directories.
pub fn walk_files(root: &Path, policy: &hrdr_tools::SandboxPolicy) -> Vec<String> {
    if hrdr_agent::in_git_repo(root) {
        walk_files_gitignore(root, policy)
    } else {
        walk_files_fallback(root)
    }
}

/// Gitignore-aware walk (ripgrep's walker) behind the shared guarded builder.
pub fn walk_files_gitignore(root: &Path, policy: &hrdr_tools::SandboxPolicy) -> Vec<String> {
    let mut out = Vec::new();
    let walker = hrdr_tools::TreeWalkBuilder::new(root, policy)
        .max_depth(WALK_MAX_DEPTH)
        .hidden(true) // skip dotfiles/dotdirs
        .build();
    for entry in walker.flatten() {
        if out.len() >= WALK_MAX_FILES {
            break;
        }
        let Some(ft) = entry.file_type() else {
            continue;
        };
        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        // `root` itself walks first and strips to an empty path — an `@` candidate
        // of "/" is meaningless.
        if rel.as_os_str().is_empty() {
            continue;
        }
        let rel = rel
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        if ft.is_file() {
            out.push(rel);
        } else if ft.is_dir() {
            out.push(format!("{rel}/"));
        }
    }
    out.sort();
    out
}

/// Fallback walk for non-git directories: skip hidden + known build/VCS dirs.
fn walk_files_fallback(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > WALK_MAX_DEPTH || out.len() >= WALK_MAX_FILES {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                if name.starts_with('.') || WALK_SKIP_DIRS.contains(&name.as_ref()) {
                    continue;
                }
                if let Ok(rel) = path.strip_prefix(root) {
                    // Selectable itself — `@dir/` attaches its listing.
                    out.push(format!(
                        "{}/",
                        rel.to_string_lossy()
                            .replace(std::path::MAIN_SEPARATOR, "/")
                    ));
                }
                stack.push((path, depth + 1));
            } else if ft.is_file()
                && let Ok(rel) = path.strip_prefix(root)
            {
                out.push(
                    rel.to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/"),
                );
            }
            if out.len() >= WALK_MAX_FILES {
                break;
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    fn unconfined() -> hrdr_tools::SandboxPolicy {
        hrdr_tools::SandboxPolicy::unconfined()
    }

    use super::*;

    /// A trusted session — what every test here that is not *about* trust wants.
    const LOAD: hrdr_agent::ProjectInstructions = hrdr_agent::ProjectInstructions::Load;
    /// The answer a directory the user declined gets (see [`hrdr_agent::trust`]).
    const SKIP: hrdr_agent::ProjectInstructions = hrdr_agent::ProjectInstructions::Skip;

    /// The receiving agent's inputs for a test message: `names` sub-agent names
    /// for `@mention` routing and `todos` for `todo#N`, with no registered tool
    /// names (the built-in skill gate has its own test).
    fn agent_inputs<'a>(
        names: &'a [String],
        todos: &'a [hrdr_tools::TodoItem],
    ) -> OutgoingAgent<'a> {
        OutgoingAgent {
            names,
            todos,
            tools: &[],
        }
    }

    #[test]
    fn expand_mentions_attaches_readable_files_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.txt"), "hello from a").unwrap();

        // No mentions → unchanged.
        assert_eq!(
            expand_mentions(&unconfined(), "just text", root, true),
            "just text"
        );

        // A readable mention is attached (trailing punctuation trimmed), once,
        // while the original line is preserved.
        let out = expand_mentions(
            &unconfined(),
            "look at @a.txt, and @a.txt again",
            root,
            true,
        );
        assert!(out.starts_with("look at @a.txt, and @a.txt again"));
        assert!(out.contains("--- Referenced paths (via @) ---"));
        assert_eq!(out.matches("=== a.txt ===").count(), 1);
        assert!(out.contains("hello from a"));

        // A missing mention resolves nothing → unchanged.
        assert_eq!(
            expand_mentions(&unconfined(), "@nope.txt", root, true),
            "@nope.txt"
        );
    }

    /// `@dir` attaches what the directory holds, spelled with or without the
    /// trailing slash. Before this it silently did nothing: the attach path only
    /// accepted regular files, and the rejection was swallowed, so the mention
    /// reached the model as bare text.
    #[test]
    fn expand_mentions_attaches_a_directory_listing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("src/lib.rs"), "//! lib").unwrap();

        for spelling in ["@src", "@src/"] {
            let out = expand_mentions(&unconfined(), &format!("look at {spelling}"), root, true);
            assert!(
                out.contains("=== src/ (directory listing, one level) ==="),
                "{spelling} labels the block as a listing: {out}"
            );
            assert!(
                out.contains("main.rs") && out.contains("lib.rs"),
                "{spelling} lists the files: {out}"
            );
            assert!(
                out.contains("nested/"),
                "{spelling} marks subdirectories: {out}"
            );
            assert!(
                !out.contains("fn main()"),
                "a listing is not the files' content: {out}"
            );
        }

        // Both spellings in one message describe the same directory — attach once.
        let out = expand_mentions(&unconfined(), "@src and @src/ again", root, true);
        assert_eq!(out.matches("=== src/").count(), 1, "{out}");
    }

    /// `@` completion offers directories too — a candidate you cannot select is a
    /// feature that doesn't exist.
    #[test]
    fn the_completion_index_offers_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("crates/inner")).unwrap();
        std::fs::write(root.join("crates/inner/x.rs"), "").unwrap();
        std::fs::write(root.join("top.txt"), "").unwrap();

        let items = walk_files(root, &unconfined());
        assert!(items.contains(&"top.txt".to_string()), "{items:?}");
        assert!(
            items.contains(&"crates/inner/x.rs".to_string()),
            "{items:?}"
        );
        assert!(
            items.contains(&"crates/".to_string()) && items.contains(&"crates/inner/".to_string()),
            "directories are candidates, slash-suffixed: {items:?}"
        );
        assert!(
            !items.iter().any(|i| i == "/" || i.is_empty()),
            "the root itself is not a candidate: {items:?}"
        );
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn completion_walkers_preserve_platform_path_identity() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("d/e")).unwrap();
        std::fs::write(root.join("a/b.txt"), r"nested\body").unwrap();
        #[cfg(unix)]
        {
            std::fs::write(root.join(r"a\b.txt"), r"literal\body").unwrap();
            std::fs::create_dir(root.join(r"d\e")).unwrap();
        }
        #[cfg(unix)]
        let expected = ["a/", "a/b.txt", r"a\b.txt", "d/", "d/e/", "d\\e/"];
        #[cfg(windows)]
        let expected = ["a/", "a/b.txt", "d/", "d/e/"];
        let policy = unconfined();
        assert_eq!(walk_files_gitignore(root, &policy), expected);
        assert_eq!(walk_files_fallback(root), expected);
        let (tx, rx) = tokio::sync::oneshot::channel();
        spawn_file_index(
            root.to_path_buf(),
            std::sync::Arc::new(policy),
            move |index| tx.send(index).unwrap(),
        );
        let index = rx.await.unwrap();
        assert_eq!(
            index,
            expected.map(|p| (p.to_owned(), p.to_ascii_lowercase()))
        );
        for path in expected {
            assert_eq!(
                crate::rank_file_matches(&index, &path.to_ascii_uppercase())[0],
                path
            );
        }
        #[cfg(unix)]
        assert_eq!(
            crate::rank_file_matches(&index, "B.TXT"),
            ["a/b.txt", r"a\b.txt"]
        );
        for style in [false, true] {
            let files = [
                ("a/b.txt", r"nested\body"),
                #[cfg(unix)]
                (r"a\b.txt", r"literal\body"),
            ];
            let mentions = files.map(|(p, _)| format!("@{p} @{p}")).join(" ");
            let out = expand_mentions_tracked(&unconfined(), &mentions, root, style);
            for (_, body) in files {
                assert_eq!(out.text().matches(body).count(), 1, "{}", out.text());
            }
        }
    }

    #[test]
    fn attachment_presentation_outgoing_changes_only_generated_labels() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let folder = if cfg!(unix) {
            r"nested\literal"
        } else {
            "nested"
        };
        std::fs::create_dir_all(root.join(folder).join("child")).unwrap();
        let body = r"body\keeps/its separators";
        let rel = format!("{folder}/note.txt");
        std::fs::write(root.join(&rel), body).unwrap();
        let image = format!("{folder}/shot.png");
        let bytes = png_bytes(16);
        std::fs::write(root.join(&image), &bytes).unwrap();
        let names = vec!["explorer".to_string()];
        let prose = format!(
            r"prose\keeps/its separators @{rel} @{rel} @{folder}/ @{folder} @{image} @{image}"
        );
        for style in [false, true] {
            let native = cfg!(windows) && !style;
            let label = if native {
                rel.replace('/', "\\")
            } else {
                rel.clone()
            };
            let directory = if native {
                format!("{folder}\\")
            } else {
                format!("{folder}/")
            };
            let child = if native { "child\\" } else { "child/" };
            let expanded = format!(
                "{prose}\n\n--- Referenced paths (via @) ---\n\n=== {label} ===\n{body}\n\n=== {directory} (directory listing, one level) ===\n{child}\nnote.txt\nshot.png\n"
            );
            for routed in [false, true] {
                let input = if routed {
                    format!("@explorer {prose}")
                } else {
                    prose.clone()
                };
                let out = prepare_outgoing_tracked(
                    &unconfined(),
                    &input,
                    &agent_inputs(&names, &[]),
                    root,
                    LOAD,
                    style,
                );
                assert_eq!(
                    out.text(),
                    if routed {
                        agent_mention_message("explorer", &expanded)
                    } else {
                        expanded.clone()
                    }
                );
                assert_eq!(
                    out.attachments(),
                    [hrdr_tools::Attachment::new(
                        bytes.clone(),
                        hrdr_tools::MediaType::Png,
                        "shot.png"
                    )
                    .unwrap()]
                );
                assert_eq!(out.into_steer(&input).display, input);
            }
            let media_input = format!(r"prose\with/slashes @{image} @{image}");
            let out = prepare_outgoing_tracked(
                &unconfined(),
                &media_input,
                &agent_inputs(&names, &[]),
                root,
                LOAD,
                style,
            );
            assert_eq!(out.text(), media_input);
            assert_eq!(out.attachments().len(), 1);
            assert_eq!(
                expand_mentions(&unconfined(), &format!("@{rel}"), root, style),
                format!("@{rel}\n\n--- Referenced paths (via @) ---\n\n=== {label} ===\n{body}\n")
            );
        }
    }

    /// `prepare_outgoing_tracked` expands `@file` mentions through both of its
    /// shapes — a plain message and one routed at an `@agent`.
    #[test]
    fn prepare_outgoing_tracked_expands_file_mentions_through_agent_routing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("note.txt"), "the note").unwrap();
        let names = vec!["explorer".to_string()];

        let out = prepare_outgoing_tracked(
            &unconfined(),
            "read @note.txt",
            &agent_inputs(&names, &[]),
            root,
            LOAD,
            true,
        );
        assert!(out.text().contains("the note"));

        let out = prepare_outgoing_tracked(
            &unconfined(),
            "@explorer read @note.txt",
            &agent_inputs(&names, &[]),
            root,
            LOAD,
            true,
        );
        assert!(out.text().contains("`explorer`") && out.text().contains("the note"));
    }

    #[test]
    fn expand_todo_refs_appends_referenced_items() {
        let todos = vec![
            hrdr_tools::TodoItem {
                content: "fix the bug".to_string(),
                id: 1,
                status: "pending".to_string(),
                evidence: None,
                waits_on: None,
            },
            hrdr_tools::TodoItem {
                content: "add a test".to_string(),
                id: 2,
                status: "in_progress".to_string(),
                evidence: None,
                waits_on: None,
            },
        ];

        // A `todo#N` / `task#N` mix, each resolved against its item.
        let out = expand_todo_refs("do task#1 then todo#2", &todos);
        assert!(out.starts_with("do task#1 then todo#2"), "{out}");
        assert!(out.contains("--- Referenced todos ---"), "{out}");
        assert!(out.contains("=== #1: pending ==="), "{out}");
        assert!(out.contains("fix the bug"), "{out}");
        assert!(out.contains("=== #2: in_progress ==="), "{out}");
        assert!(out.contains("add a test"), "{out}");

        // Trailing punctuation on the token is tolerated.
        let out = expand_todo_refs("see todo#2.", &todos);
        assert!(out.contains("=== #2: in_progress ==="), "{out}");

        // Duplicate references append the item once.
        let out = expand_todo_refs("todo#2 and again todo#2", &todos);
        assert_eq!(out.matches("=== #2: in_progress ===").count(), 1, "{out}");

        // An unknown number is left alone, like an unresolved `@path`.
        assert_eq!(expand_todo_refs("see todo#99", &todos), "see todo#99");
        // A non-numeric suffix too.
        assert_eq!(expand_todo_refs("see todo#x", &todos), "see todo#x");
        // id 0 is unassigned — nothing to reference.
        assert_eq!(expand_todo_refs("see todo#0", &todos), "see todo#0");
        // A plain message without tokens is unchanged.
        assert_eq!(expand_todo_refs("just some text", &todos), "just some text");
    }

    /// `prepare_outgoing_tracked` expands `todo#N` after `@file`, in both its
    /// shapes — a plain message and one routed at an `@agent`.
    #[test]
    fn prepare_outgoing_tracked_expands_todo_refs_after_file_mentions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("note.txt"), "the note").unwrap();
        let names = vec!["explorer".to_string()];
        let todos = vec![hrdr_tools::TodoItem {
            content: "add a test".to_string(),
            id: 2,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        }];

        let sent = prepare_outgoing_tracked(
            &unconfined(),
            "read @note.txt then todo#2",
            &agent_inputs(&names, &todos),
            root,
            LOAD,
            true,
        )
        .into_text();
        // The todo section comes after the @file section.
        let file_at = sent.find("--- Referenced paths (via @) ---").unwrap();
        let todo_at = sent.find("--- Referenced todos ---").unwrap();
        assert!(todo_at > file_at, "{sent}");
        assert!(sent.contains("add a test"), "{sent}");

        // Routed at a sub-agent: same expansion, wrapped in the directive.
        let sent = prepare_outgoing_tracked(
            &unconfined(),
            "@explorer do todo#2",
            &agent_inputs(&names, &todos),
            root,
            LOAD,
            true,
        )
        .into_text();
        assert!(
            sent.contains("`explorer`") && sent.contains("add a test"),
            "{sent}"
        );
        assert!(sent.contains("--- Referenced todos ---"), "{sent}");
    }

    #[test]
    fn extract_agent_mention_routes_known_agents_only() {
        let names = vec!["explorer".to_string(), "reviewer".to_string()];
        // A known agent is matched (case-insensitive) and stripped from the body.
        let (a, body) = extract_agent_mention("@Explorer find the auth flow", &names).unwrap();
        assert_eq!(a, "explorer");
        assert_eq!(body, "find the auth flow");
        // Trailing punctuation on the token is tolerated.
        let (a, _) = extract_agent_mention("hey @reviewer, look here", &names).unwrap();
        assert_eq!(a, "reviewer");
        // An unknown `@token` (e.g. a file mention) is left for file expansion.
        assert!(extract_agent_mention("open @src/main.rs", &names).is_none());
        assert!(extract_agent_mention("no mention here", &names).is_none());
        // The directive names the agent and carries the body.
        let msg = agent_mention_message("explorer", "find X");
        assert!(
            msg.contains("`explorer`")
                && msg.contains("via the agent tool")
                && msg.ends_with("find X")
        );
    }

    #[test]
    fn extract_agent_mention_splices_the_matched_token_not_the_first_occurrence() {
        let names = vec!["explorer".to_string()];
        // `foo@explorer` contains the token's bytes but is not a mention; the real
        // mention is the last token. The old code spliced `input.find("@explorer")`
        // — the occurrence inside the email — gutting it, keeping the mention, and
        // jamming the words ("contact foothen @explorer run audit").
        let input = "contact foo@explorer then @explorer run audit";
        let (a, body) = extract_agent_mention(input, &names).unwrap();
        assert_eq!(a, "explorer");
        assert_eq!(body, "contact foo@explorer then run audit");
    }

    /// Stripping the `@name` token must only tidy the whitespace it leaves
    /// behind at its own splice point — not collapse the whole message onto
    /// one line. A blanket `split_whitespace().join(" ")` cleanup used to
    /// flatten newlines and fenced code blocks anywhere in the body.
    #[test]
    fn extract_agent_mention_preserves_newlines_and_code_fences() {
        let names = vec!["bot".to_string()];
        let input = "@bot fix this:\n```\nfn main(){}\n```";
        let (a, body) = extract_agent_mention(input, &names).unwrap();
        assert_eq!(a, "bot");
        assert_eq!(body, "fix this:\n```\nfn main(){}\n```");

        // A mention in the middle of a line still collapses just its own
        // doubled space, not anything else in the message.
        let input = "hello @bot world\nsecond line stays intact";
        let (_, body) = extract_agent_mention(input, &names).unwrap();
        assert_eq!(body, "hello world\nsecond line stays intact");
    }

    #[test]
    fn skill_footer_path_style_through_outgoing_preserves_authored_text() {
        let dir = tempfile::tempdir().unwrap();
        let root = if cfg!(unix) {
            dir.path().join(r"literal\name")
        } else {
            dir.path().join("nested")
        };
        let base = root.join(".hrdr/skills/footer-style");
        std::fs::create_dir_all(&base).unwrap();
        let body = r"Run scripts\build.sh and scripts/build.sh. $ARGUMENTS";
        let description = r"Description\with/slashes";
        std::fs::write(
            base.join("SKILL.md"),
            format!("---\nname: footer-style\ndescription: {description}\n---\n{body}"),
        )
        .unwrap();
        let commands = root.join(".hrdr/commands");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(
            commands.join("footer-command.md"),
            r"Command\with/slashes $ARGUMENTS",
        )
        .unwrap();
        let trailing = r"trailing\with/slashes";
        for style in [false, true] {
            let out = prepare_outgoing_tracked(
                &unconfined(),
                &format!(":footer-style {trailing}"),
                &OutgoingAgent::default(),
                &root,
                LOAD,
                style,
            );
            let raw = base.display().to_string();
            let expected = if cfg!(windows) {
                if style {
                    raw.replace('\\', "/")
                } else {
                    raw.replace('/', "\\")
                }
            } else {
                raw
            };
            assert_eq!(
                out.text(),
                format!(
                    "{body}\n\n{trailing}\n\nBase directory for this skill: {expected}\nRelative paths in this skill (e.g. `scripts/`, \
                 `references/`) are relative to that directory — resolve them against it before reading \
                 or running anything."
                )
            );
            let found = crate::discover_skills(&root, LOAD);
            let skill = found
                .skills
                .iter()
                .find(|s| s.name == "footer-style")
                .unwrap();
            assert_eq!(skill.base_dir, base);
            assert_eq!(skill.body, body);
            assert_eq!(skill.description, description);
            assert_eq!(
                prepare_outgoing_tracked(
                    &unconfined(),
                    &format!(":footer-command {trailing}"),
                    &OutgoingAgent::default(),
                    &root,
                    LOAD,
                    style
                )
                .text(),
                format!(r"Command\with/slashes {trailing}")
            );
        }
    }

    #[test]
    fn prepare_outgoing_expands_a_command_invocation() {
        let dir = tempfile::tempdir().unwrap();
        let commands = dir.path().join(".hrdr/commands");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(commands.join("ship.md"), "Run the checklist for $ARGUMENTS").unwrap();

        let out = prepare_outgoing(
            &unconfined(),
            ":ship v2",
            &OutgoingAgent::default(),
            dir.path(),
            LOAD,
            true,
        );
        assert_eq!(out, "Run the checklist for v2");
        // An unknown :name goes to the model verbatim.
        assert_eq!(
            prepare_outgoing(
                &unconfined(),
                ":nope",
                &OutgoingAgent::default(),
                dir.path(),
                LOAD,
                true
            ),
            ":nope"
        );
        // A command body's own @file mentions expand too.
        std::fs::write(dir.path().join("notes.txt"), "note body").unwrap();
        std::fs::write(commands.join("verify.md"), "Check @notes.txt please").unwrap();
        let out = prepare_outgoing(
            &unconfined(),
            ":verify",
            &OutgoingAgent::default(),
            dir.path(),
            LOAD,
            true,
        );
        assert!(out.contains("note body"), "{out}");
    }

    /// **An untrusted directory's `:name` is not expanded on the send path.**
    ///
    /// The trust gate's promise is that a declined directory contributes nothing
    /// to what the model is told, and `prepare_outgoing_tracked` is where a typed
    /// `:name` becomes the text the model receives — so a project command and a
    /// project skill both have to go verbatim there, while the vetted built-ins
    /// keep working. The control half runs the identical fixture with `Load` and
    /// is what makes the `Skip` half mean something: without it, an assertion
    /// that "the body did not appear" would also pass on a typo in the fixture.
    #[test]
    fn a_skipped_project_expands_neither_its_commands_nor_its_skills() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let commands = root.join(".hrdr/commands");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(commands.join("ship.md"), "PROJECT-COMMAND-BODY").unwrap();
        let skill = root.join(".hrdr/skills/proj-skill");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: proj-skill\ndescription: d\n---\nPROJECT-SKILL-BODY",
        )
        .unwrap();

        // Control: a trusted session expands both.
        assert!(
            prepare_outgoing(
                &unconfined(),
                ":ship",
                &OutgoingAgent::default(),
                root,
                LOAD,
                true
            )
            .contains("PROJECT-COMMAND-BODY"),
            "control: a trusted project's command expands"
        );
        assert!(
            prepare_outgoing(
                &unconfined(),
                ":proj-skill",
                &OutgoingAgent::default(),
                root,
                LOAD,
                true
            )
            .contains("PROJECT-SKILL-BODY"),
            "control: a trusted project's skill expands"
        );

        // Declined: the repository's own files reach the model through neither.
        assert_eq!(
            prepare_outgoing(
                &unconfined(),
                ":ship",
                &OutgoingAgent::default(),
                root,
                SKIP,
                true
            ),
            ":ship",
            "an untrusted project's command must go verbatim"
        );
        assert_eq!(
            prepare_outgoing(
                &unconfined(),
                ":proj-skill",
                &OutgoingAgent::default(),
                root,
                SKIP,
                true
            ),
            ":proj-skill",
            "an untrusted project's skill must go verbatim"
        );

        // The vetted built-ins are unaffected — a jailed session still has them.
        let built_in = prepare_outgoing(
            &unconfined(),
            ":commit",
            &OutgoingAgent::default(),
            root,
            SKIP,
            true,
        );
        assert_ne!(
            built_in, ":commit",
            "the built-in still expands: {built_in}"
        );
    }

    /// The built-in skill gate reaches the `:name` send path: `:nurture` expands
    /// only when the receiving agent's tool set holds every tool it requires,
    /// and goes verbatim when it lacks even one.
    #[test]
    fn prepare_outgoing_gates_a_builtin_skill_on_the_agents_tools() {
        hrdr_test_support::with_test_env(|tmp| {
            // User scope: a project-root bundle named `nurture` is refused as a
            // built-in shadow, which is a different gate.
            let bundle = tmp
                .path()
                .join("config")
                .join("hrdr")
                .join("skills")
                .join("nurture");
            std::fs::create_dir_all(&bundle).unwrap();
            std::fs::write(
                bundle.join("SKILL.md"),
                "---\nname: nurture\ndescription: watch github\n---\nNURTURE-BODY",
            )
            .unwrap();
            let root = tempfile::tempdir().unwrap();
            let tools = |names: &[&str]| -> Vec<String> {
                names.iter().map(|name| (*name).to_string()).collect()
            };
            let full = tools(&[
                "nurture_arm",
                "nurture_poll",
                "nurture_status",
                "nurture_ack",
            ]);

            let expanded = prepare_outgoing(
                &unconfined(),
                ":nurture",
                &OutgoingAgent {
                    tools: &full,
                    ..Default::default()
                },
                root.path(),
                LOAD,
                true,
            );
            assert!(
                expanded.contains("NURTURE-BODY"),
                "all four tools expand the built-in: {expanded}"
            );

            for missing in [
                tools(&[]),
                tools(&["nurture_arm"]),
                tools(&["nurture_arm", "nurture_poll"]),
                tools(&["nurture_arm", "nurture_poll", "nurture_status"]),
            ] {
                assert_eq!(
                    prepare_outgoing(
                        &unconfined(),
                        ":nurture",
                        &OutgoingAgent {
                            tools: &missing,
                            ..Default::default()
                        },
                        root.path(),
                        LOAD,
                        true
                    ),
                    ":nurture",
                    "a profile missing a required tool ({missing:?}) must not expand it"
                );
            }
        });
    }

    #[test]
    fn prepare_outgoing_routes_and_expands() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("note.txt"), "content of note").unwrap();

        let names = vec!["bot".to_string()];

        // Known @agent mention: body gets expand_mentions treatment and a routing
        // directive is prepended.
        let out = prepare_outgoing(
            &unconfined(),
            "@bot check @note.txt please",
            &agent_inputs(&names, &[]),
            root,
            LOAD,
            true,
        );
        assert!(
            out.contains("[Directed to the `bot` agent"),
            "delegation directive missing: {out}"
        );
        assert!(
            out.contains("content of note"),
            "@file expansion missing: {out}"
        );

        // Plain input with a resolvable @file: no delegation, just expansion.
        let out = prepare_outgoing(
            &unconfined(),
            "look at @note.txt",
            &agent_inputs(&names, &[]),
            root,
            LOAD,
            true,
        );
        assert!(
            !out.contains("[Directed to"),
            "no agent mention, should not route: {out}"
        );
        assert!(
            out.contains("content of note"),
            "@file expansion missing: {out}"
        );

        // No matches at all: passes through unchanged.
        let out = prepare_outgoing(
            &unconfined(),
            "just some text",
            &agent_inputs(&names, &[]),
            root,
            LOAD,
            true,
        );
        assert_eq!(out, "just some text");
    }

    #[test]
    fn parse_duration_specs() {
        assert_eq!(parse_duration("30s"), Some(30));
        assert_eq!(parse_duration("5m"), Some(300));
        assert_eq!(parse_duration("1h"), Some(3600));
        assert_eq!(parse_duration("2d"), Some(172_800));
        assert_eq!(parse_duration("5"), None); // no unit
        assert_eq!(parse_duration("xm"), None);
    }

    #[test]
    fn parse_msg_range_specs() {
        assert_eq!(parse_msg_range("3"), Some((3, 3)));
        assert_eq!(parse_msg_range("2-5"), Some((2, 5)));
        assert_eq!(parse_msg_range(" 2 - 5 "), Some((2, 5)));
        assert_eq!(parse_msg_range("0"), None); // 1-based
        assert_eq!(parse_msg_range("5-2"), None); // reversed
        assert_eq!(parse_msg_range("x"), None);
    }

    #[test]
    fn last_fenced_block_extraction() {
        let md = "intro\n```rust\nfn a() {}\n```\nmid\n```\nlast block\nline2\n```\nend";
        assert_eq!(last_fenced_block(md).as_deref(), Some("last block\nline2"));
        assert_eq!(last_fenced_block("no code here"), None);
        assert_eq!(last_fenced_block("```\n\n```"), None); // empty block
    }

    #[test]
    fn resolve_under_absolute_and_relative() {
        assert_eq!(
            resolve_under(Path::new("/base"), "/abs/x"),
            PathBuf::from("/abs/x")
        );
        assert_eq!(
            resolve_under(Path::new("/base"), "rel/x"),
            PathBuf::from("/base/rel/x")
        );
    }

    #[test]
    fn gitignore_walk_honors_nested_ignore_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // A `.git` dir so the `ignore` crate applies gitignore rules.
        std::fs::create_dir_all(root.join(".git")).unwrap();
        // Root-level ignore.
        std::fs::write(root.join(".gitignore"), "root_ignored.txt\n").unwrap();
        std::fs::write(root.join("keep_root.txt"), "").unwrap();
        std::fs::write(root.join("root_ignored.txt"), "").unwrap();
        // Nested ignore in a subdirectory.
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(sub.join("keep_sub.txt"), "").unwrap();
        std::fs::write(sub.join("ignored.txt"), "").unwrap();

        let files = walk_files_gitignore(root, &unconfined());
        assert!(files.iter().any(|f| f == "keep_root.txt"), "{files:?}");
        assert!(files.iter().any(|f| f == "sub/keep_sub.txt"), "{files:?}");
        assert!(
            !files.iter().any(|f| f == "root_ignored.txt"),
            "root .gitignore not honored: {files:?}"
        );
        assert!(
            !files.iter().any(|f| f == "sub/ignored.txt"),
            "nested sub/.gitignore not honored: {files:?}"
        );
    }

    /// `@file` mentions are no longer confined to cwd (full-access default): a
    /// `..` escape and an absolute path both attach their contents.
    #[test]
    fn expand_mentions_accepts_paths_outside_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        let outside = dir.path().join("leak.txt");
        std::fs::write(&outside, "outside content").unwrap();

        // Relative `..` escape.
        let out = expand_mentions(&unconfined(), "check @../leak.txt", &root, true);
        assert!(out.starts_with("check @../leak.txt"));
        assert!(out.contains("outside content"), "got: {out}");

        // Absolute path outside cwd.
        let out = expand_mentions(
            &unconfined(),
            &format!("check @{}", outside.display()),
            &root,
            true,
        );
        assert!(out.contains("outside content"), "got: {out}");
    }

    /// `@file` mention of a secret file is gracefully skipped.
    #[test]
    fn expand_mentions_skips_secret_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".env"), "SECRET=1").unwrap();

        let out = expand_mentions(&unconfined(), "check @.env", &root, true);
        assert_eq!(out, "check @.env");
    }

    /// `@file` mention of a valid nested file works normally.
    #[test]
    fn expand_mentions_accepts_nested_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("notes.txt"), "nested content").unwrap();

        let out = expand_mentions(&unconfined(), "show @sub/notes.txt", &root, true);
        assert!(out.starts_with("show @sub/notes.txt"));
        assert!(out.contains("nested content"));
    }

    // ---- image / PDF mentions ----

    /// A genuine PNG header plus `pad` filler bytes — enough for the sniffer,
    /// and (deliberately) not valid UTF-8, which is why the text path used to
    /// drop it on the floor.
    fn png_bytes(pad: usize) -> Vec<u8> {
        let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
        v.resize(v.len() + pad, 0);
        v
    }

    /// A PDF whose body is plain ASCII — the case that used to be *worse* than a
    /// dropped mention: it read as text and the model saw `%PDF-1.7` and raw
    /// object soup.
    const PDF_BYTES: &[u8] = b"%PDF-1.7\nplain-ascii-object-soup\n%%EOF\n";

    /// An `@image` / `@doc` mention rides beside the text as an attachment: the
    /// bytes never enter the message, and the text carries only a short label
    /// naming what the model has been shown.
    ///
    /// Before this, `@shot.png` was **silently skipped** — `read_attach_file`
    /// fails on non-UTF-8 bytes and the error was swallowed — while a
    /// plain-ASCII PDF was inlined as text.
    #[test]
    fn an_image_and_a_pdf_mention_become_attachments_beside_the_text() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("shot.png"), png_bytes(256)).unwrap();
        std::fs::write(root.join("report.pdf"), PDF_BYTES).unwrap();

        let out = expand_mentions_tracked(
            &unconfined(),
            "what is @shot.png and @report.pdf",
            root,
            true,
        );
        let kinds: Vec<_> = out
            .attachments()
            .iter()
            .map(|a| (a.filename(), a.media_type()))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("shot.png", hrdr_tools::MediaType::Png),
                ("report.pdf", hrdr_tools::MediaType::Pdf),
            ],
            "both attach, in mention order"
        );

        // Nothing of either file's bytes reached the text.
        assert_eq!(out.text(), "what is @shot.png and @report.pdf");
        assert!(!out.text().contains("%PDF"), "{:?}", out.text());
        assert!(
            !out.text().contains("=== shot.png ==="),
            "an attachment is not a referenced-paths block: {:?}",
            out.text()
        );

        // Delivered as a message, the text gains one label line per file so the
        // model can say which image it is describing.
        let steer = out.into_steer("what is @shot.png and @report.pdf");
        assert_eq!(
            steer.sent,
            "what is @shot.png and @report.pdf\n\n--- Attached files ---\n\
             Image 1: `shot.png`\nDocument 1: `report.pdf`\n"
        );
        assert_eq!(steer.attachments.len(), 2);
    }

    /// The regression that matters most: a text mention, and a message with no
    /// mention at all, produce byte-identical output to the pre-attachment path.
    #[test]
    fn a_text_mention_is_untouched_by_the_attachment_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("notes.md"), "# notes\nbody\n").unwrap();

        let out = expand_mentions_tracked(&unconfined(), "look at @notes.md", root, true);
        assert_eq!(
            out.text(),
            "look at @notes.md\n\n--- Referenced paths (via @) ---\n\n=== notes.md ===\n\
             # notes\nbody\n\n"
        );
        assert!(out.attachments().is_empty());
        // And with attachments empty, delivery adds no label block.
        assert_eq!(
            expand_mentions_tracked(&unconfined(), "look at @notes.md", root, true)
                .into_steer("look at @notes.md")
                .sent,
            out.text()
        );

        let plain = expand_mentions_tracked(&unconfined(), "just some text", root, true);
        assert_eq!(plain.text(), "just some text");
        assert!(plain.attachments().is_empty());
    }

    /// The **bytes** decide. A `.png` extension over text is read as text — the
    /// file lands in the referenced-paths block, not in an image block a provider
    /// would reject — and a screenshot saved with no extension still attaches.
    #[test]
    fn the_extension_never_decides_what_is_attached() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("liar.png"), "not an image at all\n").unwrap();
        std::fs::write(root.join("screenshot"), png_bytes(32)).unwrap();

        let out = expand_mentions_tracked(&unconfined(), "see @liar.png", root, true);
        assert!(
            out.attachments().is_empty(),
            "bytes that are not an image are not attached as one"
        );
        assert!(
            out.text().contains("=== liar.png ===") && out.text().contains("not an image at all"),
            "it takes the text path instead: {:?}",
            out.text()
        );

        let out = expand_mentions_tracked(&unconfined(), "see @screenshot", root, true);
        assert_eq!(out.attachments().len(), 1, "the bytes are a PNG");
    }

    /// Bytes matching no supported type keep the behaviour they had: the text
    /// path, whatever it makes of them. Readable-as-UTF-8 bytes are inlined; the
    /// rest are skipped, exactly as before attachments existed.
    #[test]
    fn unsupported_bytes_stay_on_the_text_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // A RIFF container that is not WebP: a near-miss for the sniffer, and not
        // valid UTF-8 either.
        std::fs::write(
            root.join("clip.wav"),
            b"RIFF\x24\x08\x00\x00WAVEfmt \xff\xfe",
        )
        .unwrap();
        std::fs::write(root.join("data.csv"), "a,b\n1,2\n").unwrap();

        let out = expand_mentions_tracked(&unconfined(), "hear @clip.wav", root, true);
        assert!(out.attachments().is_empty());
        assert_eq!(
            out.text(),
            "hear @clip.wav",
            "unreadable as text → skipped, as before"
        );

        let out = expand_mentions_tracked(&unconfined(), "read @data.csv", root, true);
        assert!(out.attachments().is_empty());
        assert!(out.text().contains("a,b"), "{:?}", out.text());
    }

    /// A mention that resolves to nothing is left alone, image or not — the
    /// pre-existing miss behaviour, unchanged.
    #[test]
    fn a_missing_image_mention_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let out = expand_mentions_tracked(&unconfined(), "what is @missing.png", root, true);
        assert_eq!(out.text(), "what is @missing.png");
        assert!(out.attachments().is_empty());
    }

    /// A directory of screenshots is a listing, not fifty images: `@dir` points
    /// at files, and what it names stays a name.
    #[test]
    fn a_directory_of_images_attaches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let shots = root.join("shots");
        std::fs::create_dir_all(&shots).unwrap();
        for n in 0..3 {
            std::fs::write(shots.join(format!("s{n}.png")), png_bytes(16)).unwrap();
        }

        let out = expand_mentions_tracked(&unconfined(), "look at @shots/", root, true);
        assert!(
            out.attachments().is_empty(),
            "a listed directory sends no images"
        );
        assert!(
            out.text()
                .contains("=== shots/ (directory listing, one level) ===")
                && out.text().contains("s0.png"),
            "the files are named, not sent: {:?}",
            out.text()
        );
    }

    /// The 100 KB text cap is a *context-window* guard for inlined text and has
    /// no say over an image, whose bytes never enter the text. A 200 KB
    /// screenshot — over that cap, and the size a real one actually is — attaches
    /// whole; the size ceiling that applies to it (`max_attachment_bytes`) is
    /// enforced at the request gate.
    #[test]
    fn the_text_attach_cap_does_not_reject_an_image() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let raw = MAX_ATTACH_BYTES * 2;
        std::fs::write(root.join("big.png"), png_bytes(raw)).unwrap();

        let out = expand_mentions_tracked(&unconfined(), "what is @big.png", root, true);
        assert_eq!(out.attachments().len(), 1, "an image is not text");
        assert_eq!(
            out.attachments()[0].encoded_len(),
            (raw + 8).div_ceil(3) * 4,
            "the whole file attached, not a prefix"
        );
    }

    /// A caller that cannot carry attachments takes the text alone — and gets
    /// **no label** for the images it is not sending, so the model is never told
    /// about a picture it did not receive.
    #[test]
    fn into_text_drops_the_labels_with_the_attachments() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("shot.png"), png_bytes(16)).unwrap();

        let text =
            expand_mentions_tracked(&unconfined(), "what is @shot.png", root, true).into_text();
        assert_eq!(text, "what is @shot.png");
        assert!(!text.contains("Attached files"), "{text}");
    }

    /// Attachments survive both shapes of `prepare_outgoing_tracked` — a plain
    /// message and one routed at an `@agent` — alongside the text expansion.
    #[test]
    fn prepare_outgoing_tracked_carries_attachments_through_agent_routing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("shot.png"), png_bytes(16)).unwrap();
        std::fs::write(root.join("note.txt"), "the note").unwrap();
        let names = vec!["explorer".to_string()];

        let out = prepare_outgoing_tracked(
            &unconfined(),
            "read @note.txt and @shot.png",
            &agent_inputs(&names, &[]),
            root,
            LOAD,
            true,
        );
        assert!(out.text().contains("the note"));
        assert_eq!(out.attachments().len(), 1);

        let out = prepare_outgoing_tracked(
            &unconfined(),
            "@explorer what is @shot.png",
            &agent_inputs(&names, &[]),
            root,
            LOAD,
            true,
        );
        assert!(out.text().contains("`explorer`"), "{:?}", out.text());
        assert_eq!(out.attachments().len(), 1);
        // The label block trails the delegation directive it belongs to.
        let sent = out.into_steer("@explorer what is @shot.png").sent;
        assert!(
            sent.ends_with("--- Attached files ---\nImage 1: `shot.png`\n"),
            "{sent}"
        );
    }

    /// `attach` puts an attachment with no mention behind it — clipboard bytes —
    /// on the same footing as a mentioned file: it rides the same `Steer` and
    /// earns its own label line, numbered after the mentioned ones.
    #[test]
    fn attach_adds_unmentioned_attachments_with_their_labels() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("shot.png"), png_bytes(16)).unwrap();

        let mut out =
            expand_mentions_tracked(&unconfined(), "compare @shot.png with this", root, true);
        let pasted =
            hrdr_tools::Attachment::new(png_bytes(8), hrdr_tools::MediaType::Png, "pasted-1.png")
                .unwrap();
        out.attach(vec![pasted]);
        assert_eq!(out.attachments().len(), 2);

        let steer = out.into_steer("compare @shot.png with this");
        assert!(
            steer.sent.ends_with(
                "--- Attached files ---\nImage 1: `shot.png`\nImage 2: `pasted-1.png`\n"
            ),
            "{}",
            steer.sent
        );
        assert_eq!(steer.attachments.len(), 2);
    }

    /// **The user's path and the main agent's path build the same message.** A
    /// message the main agent sends to a sub-agent is a message from the user in
    /// lieu of the user, so the same text and the same file must reach that
    /// sub-agent as the same `Steer` — same content string including the label
    /// block, same attachments — whichever of the two sent it.
    ///
    /// The two are compared as whole values against each other, never against a
    /// written-out expectation: the failure this exists to catch is the two paths
    /// agreeing with two copies of the format until one copy is edited.
    ///
    /// * the user's side is the real thing: `expand_mentions_tracked` on typed
    ///   input, then `into_steer`.
    /// * the model's side is `Steer::plain(prompt).with_labelled_attachments(…)`
    ///   over `read_attach_media`, which is what `task` and `session_message`
    ///   (own-sub-agent target) do with their `prompt`/`message` and
    ///   `attachments` arguments. That those tools do exactly this — and add
    ///   nothing of their own — is pinned next to them, by `hrdr_agent`'s
    ///   `a_steer_is_the_shared_builders_own_output`; their public
    ///   `SessionMessageTool` lives in hrdr-agent and cannot be driven from here.
    #[test]
    fn the_two_paths_build_the_same_message() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("shot.png"), png_bytes(16)).unwrap();
        // One text, carrying one file. The user names it with a mention; the
        // model passes the same text and names the file in `attachments`. That
        // difference is in the *input* — it is how each says which file it means
        // — and is the only difference there is.
        let text = "what is this @shot.png";

        let user = expand_mentions_tracked(&unconfined(), text, root, true).into_steer(text);

        let attached = hrdr_tools::read_attach_media(&unconfined(), "shot.png", root, true)
            .unwrap()
            .expect("a png");
        let agent = hrdr_agent::Steer::plain(text).with_labelled_attachments(vec![attached]);

        assert_eq!(
            user, agent,
            "the same message, whichever of the two sent it"
        );
        assert!(
            user.sent.contains("--- Attached files ---"),
            "and it really carries the block being compared: {:?}",
            user.sent
        );
    }

    /// The same comparison with nothing attached: no label block on either path,
    /// so a plain message is untouched by the labelling both now go through.
    #[test]
    fn the_two_paths_agree_on_a_message_with_no_attachments() {
        let dir = tempfile::tempdir().unwrap();
        let text = "just a question";

        let user = expand_mentions_tracked(&unconfined(), text, dir.path(), true).into_steer(text);
        let agent = hrdr_agent::Steer::plain(text).with_labelled_attachments(Vec::new());

        assert_eq!(user, agent);
        assert_eq!(user.sent, text, "and nothing was appended to it");
        assert!(user.attachments.is_empty());
    }

    /// `attach` on a message with no mentions at all is the pure clipboard case:
    /// the text is untouched and the label block is the attachment's only trace.
    #[test]
    fn attach_alone_labels_the_message_that_had_no_mentions() {
        let dir = tempfile::tempdir().unwrap();
        let mut out = expand_mentions_tracked(&unconfined(), "what is this", dir.path(), true);
        assert!(out.attachments().is_empty());
        out.attach(vec![
            hrdr_tools::Attachment::new(png_bytes(8), hrdr_tools::MediaType::Png, "pasted-1.png")
                .unwrap(),
        ]);
        let steer = out.into_steer("what is this");
        assert_eq!(
            steer.sent,
            "what is this\n\n--- Attached files ---\nImage 1: `pasted-1.png`\n"
        );
    }

    /// On unix `d\e` is one directory name, not `d/e`: each mention attaches
    /// its own directory's listing, never the other's. Unix by nature —
    /// Windows has no backslash in a file name.
    #[cfg(unix)]
    #[test]
    fn colliding_directory_mentions_list_their_own_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("d/e/nested-child")).unwrap();
        std::fs::create_dir_all(root.join(r"d\e/literal-child")).unwrap();
        for style in [false, true] {
            for (mention, own, other) in [
                ("@d/e/", "nested-child", "literal-child"),
                (r"@d\e/", "literal-child", "nested-child"),
            ] {
                let out = expand_mentions(&unconfined(), &format!("see {mention}"), root, style);
                assert!(out.contains(own), "{mention} lists {own}:\n{out}");
                assert!(!out.contains(other), "{mention} lists only its own:\n{out}");
            }
        }
    }
}

/// The config-watcher debounce. `debounce_loop` is the whole of the coalescing
/// logic, and it's pure w.r.t. the filesystem — drive it with a channel.
#[cfg(test)]
mod debounce_tests {
    use super::{
        CONFIG_DEBOUNCE,
        debounce_loop,
    };
    use std::sync::Arc;
    use std::sync::atomic::{
        AtomicUsize,
        Ordering,
    };
    use std::time::Duration;

    /// Run `debounce_loop` on a thread with a short window; returns the sender,
    /// the fire counter, and the thread handle.
    fn spawn(
        window: Duration,
    ) -> (
        std::sync::mpsc::Sender<()>,
        Arc<AtomicUsize>,
        std::thread::JoinHandle<()>,
    ) {
        let (tx, rx) = std::sync::mpsc::channel();
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let handle = std::thread::spawn(move || {
            debounce_loop(rx, window, || {
                h.fetch_add(1, Ordering::SeqCst);
            })
        });
        (tx, hits, handle)
    }

    /// Wait until `hits` reaches `want`, or time out. Returns the final count.
    fn wait_for(hits: &AtomicUsize, want: usize, timeout: Duration) -> usize {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if hits.load(Ordering::SeqCst) >= want {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        hits.load(Ordering::SeqCst)
    }

    /// A burst of events closer together than the window fires exactly once,
    /// after the last of them.
    ///
    /// Regression: one editor save emits several filesystem events (truncate,
    /// write, chmod, rename). Reacting per-event reloaded the config — and
    /// printed the "config reloaded" notice — a handful of times per save.
    #[test]
    fn a_burst_of_events_fires_once() {
        // A wide window relative to the 20ms gaps: on a loaded CI runner a
        // `sleep(20ms)` can overshoot by a lot, and any gap that outgrows the
        // window would fire mid-burst and fail the assert below.
        let window = Duration::from_millis(750);
        let (tx, hits, handle) = spawn(window);

        // 10 pings, 20ms apart — every gap is well inside the window.
        for _ in 0..10 {
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        // Still quiet-period; nothing should have fired during the burst.
        assert_eq!(hits.load(Ordering::SeqCst), 0, "fired mid-burst");

        assert_eq!(wait_for(&hits, 1, Duration::from_secs(5)), 1);
        // And it stays at one — no trailing fire per swallowed event.
        std::thread::sleep(window);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "one reload per burst");

        drop(tx);
        handle.join().unwrap();
    }

    /// Two bursts separated by more than the window fire once each — debouncing
    /// must not swallow a genuinely later edit.
    #[test]
    fn separate_bursts_each_fire() {
        let window = Duration::from_millis(40);
        let (tx, hits, handle) = spawn(window);

        tx.send(()).unwrap();
        tx.send(()).unwrap();
        assert_eq!(wait_for(&hits, 1, Duration::from_secs(2)), 1);

        // Well after the first burst settled.
        std::thread::sleep(window * 3);
        tx.send(()).unwrap();
        assert_eq!(wait_for(&hits, 2, Duration::from_secs(2)), 2);

        drop(tx);
        handle.join().unwrap();
    }

    /// Dropping the sender ends the loop rather than leaking the thread —
    /// including while a burst is still pending, where the pending reload is
    /// abandoned (we're shutting down).
    #[test]
    fn dropping_the_sender_stops_the_loop() {
        // Idle → disconnect.
        let (tx, _hits, handle) = spawn(CONFIG_DEBOUNCE);
        drop(tx);
        handle.join().expect("loop exits when idle");

        // Mid-burst → disconnect.
        let (tx, hits, handle) = spawn(Duration::from_secs(30));
        tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        drop(tx);
        handle.join().expect("loop exits mid-burst");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "a pending reload is abandoned on shutdown, not fired"
        );
    }
}

#[cfg(test)]
mod mention_seam_tests {
    use super::*;

    fn unconfined() -> hrdr_tools::SandboxPolicy {
        hrdr_tools::SandboxPolicy::unconfined()
    }

    fn jail(root: &Path) -> hrdr_tools::SandboxPolicy {
        hrdr_tools::SandboxPolicy {
            mode: hrdr_tools::SandboxMode::Jail,
            writable_roots: Vec::new(),
            dropped_default_roots: Vec::new(),
            readable_roots: vec![hrdr_tools::canonicalize_nearest(root)],
            cache_roots: Vec::new(),
            wrap_tool_results: false,
        }
    }

    #[test]
    fn a_refused_existing_mention_is_reported_and_missing_or_plain_words_are_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".env"), "SECRET=1").unwrap();
        std::fs::write(root.join("bad.txt"), [0xff]).unwrap();

        for (mention, reason) in [
            ("@.env", "secret/credential"),
            ("@bad.txt", "stream did not contain valid UTF-8"),
        ] {
            let out = expand_mentions_tracked(&unconfined(), mention, root, true);
            assert!(out.attachments().is_empty(), "{mention} must not attach");
            assert_eq!(out.text(), mention, "{mention} text stays raw");
            assert_eq!(out.notices().len(), 1, "{mention}: {:?}", out.notices());
            assert!(
                out.notices()[0].contains(&mention[1..]) && out.notices()[0].contains(reason),
                "{mention}: {:?}",
                out.notices()
            );
        }

        for quiet in [
            "@missing.txt",
            "@someone",
            "just text",
            "@alice:hello",
            r#"@click="a:b""#,
        ] {
            let out = expand_mentions_tracked(&unconfined(), quiet, root, true);
            assert!(out.attachments().is_empty(), "{quiet}");
            assert_eq!(out.text(), quiet, "{quiet}");
            assert!(out.notices().is_empty(), "{quiet}: {:?}", out.notices());
        }
    }

    #[test]
    fn only_relative_colon_form_refusals_are_quiet() {
        assert!(is_relative_colon_form_refusal("alice:hello", true));
        assert!(is_relative_colon_form_refusal(r#"click="a:b""#, true));
        assert!(!is_relative_colon_form_refusal("/net/host/x", true));
        assert!(!is_relative_colon_form_refusal("notes.txt", true));
        assert!(!is_relative_colon_form_refusal("alice:hello", false));
    }

    #[test]
    fn a_huge_text_mention_truncates_at_the_attach_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let body = "x".repeat(MAX_ATTACH_BYTES + 100);
        std::fs::write(root.join("huge.log"), &body).unwrap();

        let out = expand_mentions_tracked(&unconfined(), "read @huge.log", root, true);
        assert!(out.notices().is_empty(), "{:?}", out.notices());
        assert!(out.attachments().is_empty());
        assert!(out.text().contains("=== huge.log ==="), "{}", out.text());
        assert!(out.text().contains("…[truncated]"), "{}", out.text());
        let included = out.text().matches('x').count();
        assert!(
            included <= MAX_ATTACH_BYTES && included > MAX_ATTACH_BYTES - 16,
            "included {included} x bytes"
        );
    }

    #[test]
    fn mention_paths_agree_jailed_and_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("inside.txt"), "inside").unwrap();
        let outside_file = outside.join("out.txt");
        std::fs::write(&outside_file, "outside").unwrap();
        std::fs::write(root.join(".env"), "TOKEN=1").unwrap();
        let link_out = root.join("link.txt");
        let have_link = hrdr_test_support::symlink_or_skip(&outside_file, &link_out);
        #[cfg(unix)]
        let have_fifo = {
            let fifo = root.join("fifo");
            hrdr_test_support::mkfifo(&fifo);
            true
        };
        #[cfg(not(unix))]
        let have_fifo = false;
        let long = format!("@{}", "a".repeat(300));

        let jail_policy = jail(&root);
        let free_policy = unconfined();
        // (mention token, jailed attached?, unconfined attached?, quiet when unattached)
        let mut cases: Vec<(&str, bool, bool, bool)> = vec![
            ("@inside.txt", true, true, false),
            ("@../outside/out.txt", false, true, false),
            ("@../outside/missing.txt", false, false, true),
            ("@.env", false, false, false),
            ("@inside.txt/sub", false, false, true),
            ("@bad<name", false, false, true),
            ("@missing.txt", false, false, true),
            ("@someone", false, false, true),
            ("@alice:hello", false, false, true),
            (r#"@click="a:b""#, false, false, true),
            (&long, false, false, true),
        ];
        if have_link {
            cases.push(("@link.txt", false, true, false));
        }
        if have_fifo {
            cases.push(("@fifo", false, false, false));
        }
        for (mention, jailed_attached, free_attached, quiet) in cases {
            for (mode, policy, attached) in [
                ("jail", &jail_policy, jailed_attached),
                ("none", &free_policy, free_attached),
            ] {
                let out = expand_mentions_tracked(policy, mention, &root, true);
                let inline_attached = out.text().contains("--- Referenced paths (via @) ---");
                assert_eq!(
                    inline_attached || !out.attachments().is_empty(),
                    attached,
                    "{mention} in {mode}: text={:?} attachments={} notices={:?}",
                    out.text(),
                    out.attachments().len(),
                    out.notices()
                );
                if attached || quiet {
                    assert!(
                        out.notices().is_empty(),
                        "{mention} in {mode} must stay quiet: {:?}",
                        out.notices()
                    );
                } else {
                    assert_eq!(
                        out.notices().len(),
                        1,
                        "{mention} in {mode} must be reported: {:?}",
                        out.notices()
                    );
                }
            }
        }
    }

    #[test]
    fn mention_notices_survive_agent_routing_and_prepare_outgoing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".env"), "SECRET=1").unwrap();
        let names = vec!["explorer".to_string()];

        for input in ["@.env", "@explorer @.env"] {
            let out = prepare_outgoing_tracked(
                &unconfined(),
                input,
                &OutgoingAgent {
                    names: &names,
                    ..Default::default()
                },
                root,
                hrdr_agent::ProjectInstructions::Load,
                true,
            );
            assert_eq!(out.notices().len(), 1, "{input}: {:?}", out.notices());
            assert!(out.notices()[0].contains(".env"), "{input}");
        }
    }
}

#[cfg(test)]
mod git_branch_seam_tests {
    use super::*;

    #[test]
    fn git_branch_reads_head_bounded_and_not_through_an_outside_link_in_jail() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(
            git_branch(&root, &hrdr_tools::SandboxPolicy::unconfined(), true).as_deref(),
            Some("main")
        );

        // A huge HEAD is not read whole.
        let huge = std::fs::File::create(root.join(".git/HEAD")).unwrap();
        huge.set_len(1024 * 1024).unwrap();
        drop(huge);
        assert_eq!(
            git_branch(&root, &hrdr_tools::SandboxPolicy::unconfined(), true),
            None
        );

        // In jail, a .git link leaving the folder is not followed.
        std::fs::remove_dir_all(root.join(".git")).unwrap();
        let outside = dir.path().join("outside-git");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("HEAD"), "ref: refs/heads/outside\n").unwrap();
        if !hrdr_test_support::symlink_or_skip(&outside, &root.join(".git")) {
            return;
        }
        let jail = hrdr_tools::SandboxPolicy {
            mode: hrdr_tools::SandboxMode::Jail,
            writable_roots: Vec::new(),
            dropped_default_roots: Vec::new(),
            readable_roots: vec![hrdr_tools::canonicalize_nearest(&root)],
            cache_roots: Vec::new(),
            wrap_tool_results: false,
        };
        assert_eq!(git_branch(&root, &jail, true), None);
        assert_eq!(
            git_branch(&root, &hrdr_tools::SandboxPolicy::unconfined(), true).as_deref(),
            Some("outside")
        );

        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("root");
            std::fs::create_dir_all(root.join(".git")).unwrap();
            if hrdr_test_support::symlink_or_skip(Path::new("/dev/zero"), &root.join(".git/HEAD")) {
                let (tx, rx) = std::sync::mpsc::channel();
                let root = root.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(git_branch(
                        &root,
                        &hrdr_tools::SandboxPolicy::unconfined(),
                        true,
                    ));
                });
                assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(2)), Ok(None));
            }
        }
    }

    /// A `.git` file's relative `gitdir:` is joined without a lossy display
    /// round-trip, and an unreadable inner `HEAD` is `None` rather than a walk
    /// up to a parent repository's branch.
    #[test]
    fn git_branch_reads_a_gitdir_file_and_stops_on_an_unreadable_inner_head() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let gitdir = dir.path().join("actual-git");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(root.join(".git"), "gitdir: ../actual-git\n").unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/from-file\n").unwrap();
        assert_eq!(
            git_branch(&root, &hrdr_tools::SandboxPolicy::unconfined(), true).as_deref(),
            Some("from-file")
        );

        // A parent repository must not answer for a broken inner HEAD.
        let parent_git = dir.path().join(".git");
        std::fs::create_dir_all(&parent_git).unwrap();
        std::fs::write(parent_git.join("HEAD"), "ref: refs/heads/parent\n").unwrap();
        std::fs::remove_file(gitdir.join("HEAD")).unwrap();
        assert_eq!(
            git_branch(&root, &hrdr_tools::SandboxPolicy::unconfined(), true),
            None
        );
    }
}
