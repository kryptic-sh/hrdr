//! Slash-command and `@` mention completion (sub-agent names + file paths),
//! sharing one popup.

use hrdr_app::{
    active_file_token,
    arg_completions_in,
    command_arg_offset,
    command_match_key,
    prompt_completions,
    rank_agent_matches,
    rank_file_matches,
    resolve_alias,
    slash_completions,
};

impl super::App {
    /// The active completion popup contents: slash commands when the line
    /// starts with `/`, else sub-agent names + `@file` paths when an `@…`
    /// token is being typed. Both feed the same popup; only how the accepted
    /// item is inserted differs (see [`CompletionKind`]).
    ///
    /// Memoized on the editor content + [`super::App::completion_generation`]:
    /// the `@file` branch re-scans and re-ranks the whole index (up to 20,000
    /// paths) per call, which used to happen on every frame and every
    /// keystroke. The cached value is cloned (it is small) and recomputed only
    /// when the content or a completion input (`commands`, `skills`, sub-agent
    /// names, `file_index`) changed.
    ///
    /// Only where text is typed: in vim's other modes the keys that the popup takes
    /// are vim's and the history's, and Enter sends. And only with the cursor in
    /// what gets completed, behind its first character, or at the end of the text:
    /// Enter before it, as in an upper line, is not about it.
    pub(crate) fn active_completions(&mut self) -> Option<Completions> {
        if self.suppress_completions || !self.editor.is_insert() {
            return None;
        }
        let content = self.editor.content();
        let after = self.editor.chars_after_cursor();
        let comp = self.completions_of(content.clone())?;
        let token = content.get(comp.token_start()..).unwrap_or("");
        (after == 0 || after < token.chars().count()).then_some(comp)
    }

    /// The completions of this input, from the memo when nothing changed.
    fn completions_of(&mut self, content: String) -> Option<Completions> {
        if let Some((cached_content, cached_gen, cached)) = &self.completion_cache
            && *cached_content == content
            && *cached_gen == self.completion_generation
        {
            return cached.clone();
        }
        // The picked row belongs to the text it was picked for. Rows that change
        // under the same text, as when the file index or the commands land, leave
        // it alone.
        if self
            .completion_cache
            .as_ref()
            .is_none_or(|(cached_content, ..)| *cached_content != content)
        {
            self.completion_idx = 0;
        }
        let result = self.compute_completions(&content);
        self.completion_cache = Some((content, self.completion_generation, result.clone()));
        result
    }

    /// Compute the completion popup from scratch — the expensive half of
    /// [`Self::active_completions`], which memoizes this.
    fn compute_completions(&mut self, content: &str) -> Option<Completions> {
        let slash = slash_completions(content);
        if !slash.is_empty() {
            return Some(Completions {
                kind: CompletionKind::Slash,
                anchor_col: 0,
                items: slash
                    .into_iter()
                    .map(|(n, d)| CompletionItem::from((n.to_string(), d.to_string())))
                    .collect(),
            });
        }
        let invocations = prompt_completions(content, &self.commands, &self.skills.skills);
        if !invocations.is_empty() {
            return Some(Completions {
                kind: CompletionKind::Command,
                anchor_col: 0,
                items: invocations.into_iter().map(CompletionItem::from).collect(),
            });
        }
        // Argument completion: "/cmd partial" / ":command partial" — enum
        // values, theme names, session ids, or a command's declared `args:`.
        if let Some((start, items)) = arg_completions_in(
            &self.sessions,
            content,
            &self.commands,
            self.unix_style_paths(),
        ) {
            return Some(Completions {
                kind: CompletionKind::Arg { token_start: start },
                anchor_col: content[..start].chars().count(),
                items: items.into_iter().map(CompletionItem::from).collect(),
            });
        }
        // File-path arguments for the commands that take one.
        if let Some((start, query)) = file_arg_token(content) {
            let items = self.file_completion_items(&query);
            if !items.is_empty() {
                return Some(Completions {
                    kind: CompletionKind::Arg { token_start: start },
                    anchor_col: content[..start].chars().count(),
                    items,
                });
            }
        }
        if let Some((start, query)) = active_file_token(content) {
            // Sub-agents first (an accepted `@name` routes the message to that
            // agent), then file paths.
            let mut items: Vec<CompletionItem> =
                rank_agent_matches(&hrdr_app::agent_names(&self.agent), &query)
                    .into_iter()
                    .map(|n| CompletionItem::from((n, "sub-agent".to_string())))
                    .collect();
            items.extend(self.file_completion_items(&query));
            if !items.is_empty() {
                return Some(Completions {
                    kind: CompletionKind::Mention { token_start: start },
                    // Anchor the popup at the `@` (char column within the
                    // token's own line).
                    anchor_col: content[..start]
                        .rsplit('\n')
                        .next()
                        .map_or(0, |line| line.chars().count()),
                    items,
                });
            }
        }
        None
    }
    /// Apply the selected completion. `trailing_space` adds a space after the
    /// inserted text — Tab and Enter both pass `true` (accept into the input and
    /// keep editing); the `false` path is kept for callers that want the bare
    /// token with no trailing space.
    pub(super) fn apply_completion(
        &mut self,
        comp: &Completions,
        idx: usize,
        trailing_space: bool,
    ) {
        let chosen = &comp.items[idx].insertion;
        match comp.kind {
            CompletionKind::Slash | CompletionKind::Command => {
                if trailing_space {
                    self.editor.replace_content(&format!("{chosen} "));
                } else {
                    self.editor.replace_content(chosen);
                }
            }
            CompletionKind::Arg { token_start } => {
                let content = self.editor.content();
                let prefix = content.get(..token_start).unwrap_or("");
                if trailing_space {
                    self.editor.replace_content(&format!("{prefix}{chosen} "));
                } else {
                    self.editor.replace_content(&format!("{prefix}{chosen}"));
                }
            }
            CompletionKind::Mention { token_start } => {
                let content = self.editor.content();
                let prefix = content.get(..token_start).unwrap_or("");
                // Replace the partial `@…` token with `@<path> ` — a space so the
                // next mention/word is separate. A DIRECTORY candidate ends in `/`
                // and gets no space: `@src/` is a complete mention on its own (it
                // attaches the listing), but the common next move is to keep typing
                // to descend into it, and a space would end the token instead.
                let sep = if chosen.ends_with('/') { "" } else { " " };
                self.editor
                    .replace_content(&format!("{prefix}@{chosen}{sep}"));
            }
        }
    }
    /// Whether the highlighted completion is one the user has already typed in
    /// full — so there is nothing left to accept and Enter should submit rather
    /// than re-insert it. Compares the chosen label against the token already in
    /// the input, per completion kind.
    pub(super) fn completion_is_exact(&self, comp: &Completions, idx: usize) -> bool {
        let chosen = comp.items[idx].insertion.as_str();
        let content = self.editor.content();
        match comp.kind {
            // A `/…` or `:…` command is "already typed in full" when it dispatches
            // as-is — NOT merely when it equals the highlighted suggestion. `/clear`
            // is a real command even though the popup surfaces its canonical `/new`,
            // so comparing against the suggestion would wrongly treat it as partial.
            // A row picked below the first is what the user wants instead. The quit
            // words are in no list of commands.
            CompletionKind::Slash => {
                let typed = content.trim();
                typed.eq_ignore_ascii_case(chosen)
                    || idx == 0
                        && (hrdr_app::is_quit_command(typed)
                            || hrdr_app::is_known_command(typed)
                            || self.is_acp_available_command(typed))
            }
            CompletionKind::Command => {
                let name = content.trim().trim_start_matches(':');
                let key = command_match_key(name);
                let typed_is = |name: &str| command_match_key(name) == key;
                let skills = self.skills.skills.iter().map(|s| &s.name);
                let mut names = self.commands.iter().map(|c| &c.name).chain(skills);
                !name.is_empty()
                    && (typed_is(chosen.trim_start_matches(':'))
                        || idx == 0
                            && (hrdr_app::is_quit_command(&content)
                                || names.any(|name| typed_is(name))))
            }
            CompletionKind::Arg { token_start } => {
                let typed = content.get(token_start..).unwrap_or("").trim();
                let command = content.split_whitespace().next().unwrap_or("");
                let resumes = resolve_alias(command.trim_start_matches('/')) == "resume";
                if typed == chosen {
                    true
                } else if idx != 0 || typed.is_empty() {
                    false
                } else if resumes {
                    // An id or a name, which sessions of one folder share. As typed
                    // only when one session can be meant and `/resume` takes the
                    // text for that one: it makes an id of it first, which can be
                    // that of a session renamed since.
                    let mut meant = comp.items.iter().filter(|item| {
                        item.insertion.eq_ignore_ascii_case(typed)
                            || item.description.eq_ignore_ascii_case(typed)
                    });
                    let (one, other) = (meant.next(), meant.next());
                    one.is_some_and(|one| {
                        other.is_none()
                            && hrdr_app::resolve_session_in(
                                &self.sessions,
                                &self.current_cwd(),
                                typed,
                                self.unix_style_paths(),
                            )
                            .is_some_and(|(id, _)| id == one.insertion)
                    })
                } else {
                    comp.items.iter().any(|item| item.insertion == typed)
                }
            }
            // Mentions never reach this (Enter always accepts them), but keep the
            // arm total: the `@…` token minus its sigil, already fully typed.
            CompletionKind::Mention { token_start } => {
                content
                    .get(token_start..)
                    .and_then(|t| t.strip_prefix('@'))
                    .map(str::trim)
                    == Some(chosen)
            }
        }
    }

    /// Build (and cache) the list of files under the cwd, then rank by `query`.
    fn file_completion_items(&mut self, query: &str) -> Vec<CompletionItem> {
        self.ensure_file_index();
        rank_file_matches(&self.file_index, query)
            .into_iter()
            .map(|insertion| CompletionItem {
                insertion,
                description: String::new(),
                is_filesystem_path: true,
            })
            .collect()
    }
    /// Kick off an off-thread rebuild of `file_index` if it's stale for the
    /// current cwd. The popup shows once the [`TurnMsg::FileIndex`] result
    /// lands — walking a big tree must not stall the frame.
    fn ensure_file_index(&mut self) {
        if self.file_index_building {
            return;
        }
        let cwd = self.tools_cwd();
        if self.file_index_cwd.as_deref() == Some(cwd.as_path()) {
            return;
        }
        self.file_index_building = true;
        // This walk runs after whatever invalidated the index, so it captures
        // the new state; a dirty marker set by a mid-build event is now moot
        // (the `FileIndex` handler re-invalidates if a *further* event lands).
        self.file_index_dirty = false;
        let tx = self.tx.clone();
        let sent_cwd = cwd.clone();
        let policy = self.agent.sandbox_policy();
        hrdr_app::spawn_file_index(cwd, policy, move |files| {
            // Sync (off-thread) callback — can't await; a one-shot index result
            // into an idle channel, so `try_send` suffices.
            let _ = tx.try_send(super::TurnMsg::FileIndex(sent_cwd, files));
        });
    }

    /// A filesystem change landed in the watched tree (create/rename/remove —
    /// external edits, a `git pull`, the agent's own writes). Invalidate the
    /// cached index; the next `@` keystroke rebuilds it. If a rebuild is
    /// already in flight, mark it so the `FileIndex` handler discards its
    /// result — the snapshot it walked predates this change.
    pub(super) fn on_file_index_dirty(&mut self) {
        self.file_index_dirty = true;
        self.file_index_cwd = None;
        self.bump_completion_generation();
    }

    /// (Re)start the recursive watcher on `dir` that feeds
    /// [`TurnMsg::FileIndexDirty`]. Any change that can alter the completion
    /// listing — creates, renames, removals, and modifies (some backends, e.g.
    /// FSEvents, surface a directory change that way) — invalidates the index;
    /// a pure read (`Access`) cannot. Invalidation is lazy (one walk on the
    /// next `@`), so a false positive is free. Dropping the previous watcher
    /// stops it; `None` when no watcher could be established.
    ///
    /// Runs recursive registration on a background blocking task when
    /// `defer_startup_io` is enabled and inside a Tokio runtime so large
    /// working trees never stall the UI thread; stale completions from an
    /// earlier directory are discarded by generation. Falls back to synchronous
    /// registration when deferred startup I/O is disabled or outside Tokio.
    pub(super) fn arm_file_watcher(&mut self, dir: &std::path::Path) {
        self.file_watcher_generation = self.file_watcher_generation.wrapping_add(1);
        self.file_watcher = None;
        let generation = self.file_watcher_generation;
        let tx = self.tx.clone();
        if self.defer_startup_io
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let dir = dir.to_path_buf();
            let watcher_tx = tx.clone();
            handle.spawn(async move {
                let watcher =
                    tokio::task::spawn_blocking(move || build_file_watcher(&dir, watcher_tx))
                        .await
                        .ok()
                        .flatten();
                if let Some(watcher) = watcher {
                    let _ = tx
                        .send(super::TurnMsg::FileWatcherReady {
                            generation,
                            watcher: Box::new(watcher),
                        })
                        .await;
                }
            });
        } else {
            self.file_watcher = build_file_watcher(dir, tx);
        }
    }
}

/// Build and register a recursive [`notify::RecommendedWatcher`] on `dir`
/// forwarding non-access filesystem events as [`super::TurnMsg::FileWatchEvents`]
/// (filtered against [`hrdr_app::WALK_SKIP_DIRS`]) or
/// [`super::TurnMsg::FileIndexDirty`] on pathless events / watcher errors.
fn build_file_watcher(
    dir: &std::path::Path,
    tx: tokio::sync::mpsc::Sender<super::TurnMsg>,
) -> Option<notify::RecommendedWatcher> {
    use notify::{
        RecursiveMode,
        Watcher,
    };
    let root = dir.to_path_buf();
    let canonical_root = std::fs::canonicalize(dir).unwrap_or_else(|_| root.clone());
    notify::recommended_watcher(move |res: notify::Result<notify::Event>| match res {
        Ok(ev) => {
            if matches!(ev.kind, notify::EventKind::Access(_)) {
                return;
            }
            if ev.paths.is_empty() {
                let _ = tx.try_send(super::TurnMsg::FileIndexDirty);
                return;
            }
            let kept = hrdr_app::filter_watch_paths(&ev.paths, &root, &canonical_root);
            if !kept.is_empty() {
                let _ = tx.try_send(super::TurnMsg::FileWatchEvents(kept));
            }
        }
        // A watcher error (e.g. a watch-limit hit) means events may be
        // missed — err towards invalidating.
        Err(_) => {
            let _ = tx.try_send(super::TurnMsg::FileIndexDirty);
        }
    })
    .ok()
    .and_then(|mut w| w.watch(dir, RecursiveMode::Recursive).ok().map(|()| w))
}

/// If `input` is a slash command whose argument is a file path (`/edit`,
/// `/add`) with the argument being typed, return the byte offset where the
/// argument starts and the partial path. Mirrors [`arg_completions`]'s
/// offset semantics; the candidate list comes from the frontend's file index.
fn file_arg_token(input: &str) -> Option<(usize, String)> {
    let rest = input.strip_prefix('/')?;
    let ws = rest.find(char::is_whitespace)?;
    if !matches!(resolve_alias(&rest[..ws]).as_str(), "edit" | "add") {
        return None;
    }
    let arg_start = command_arg_offset(rest)?;
    let partial = &input[arg_start..];
    // A path argument has no spaces; once one appears, stand down.
    if partial.chars().any(char::is_whitespace) {
        return None;
    }
    Some((arg_start, partial.to_string()))
}

/// The active completion popup's contents and kind.
#[derive(Clone)]
pub(crate) struct Completions {
    pub(crate) kind: CompletionKind,
    /// Char column (within the token's own line) where the completed token
    /// starts — the popup is anchored above this column of the input.
    pub(crate) anchor_col: usize,
    pub(crate) items: Vec<CompletionItem>,
}

impl Completions {
    /// The byte offset in the input where the completed token starts.
    fn token_start(&self) -> usize {
        match self.kind {
            CompletionKind::Slash | CompletionKind::Command => 0,
            CompletionKind::Arg { token_start } | CompletionKind::Mention { token_start } => {
                token_start
            }
        }
    }
}

/// Raw completion identity, kept separate from its render-time label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CompletionItem {
    pub(crate) insertion: String,
    pub(crate) description: String,
    pub(crate) is_filesystem_path: bool,
}

impl From<(String, String)> for CompletionItem {
    fn from((insertion, description): (String, String)) -> Self {
        Self {
            insertion,
            description,
            is_filesystem_path: false,
        }
    }
}
/// Which completion is active, and how to apply the selection.
#[derive(Clone)]
pub(crate) enum CompletionKind {
    /// Replace the whole input with the chosen command.
    Slash,
    /// Replace the whole input with the chosen `:command` invocation.
    Command,
    /// Replace the argument (everything from this byte offset on) with the
    /// chosen value — enum settings, theme names, session ids, command `args:`,
    /// and `/edit`/`/add` file paths.
    Arg { token_start: usize },
    /// Replace the `@…` token starting at this byte offset with `@<label> `
    /// (a sub-agent name or a file path — both insert the same way).
    Mention { token_start: usize },
}
