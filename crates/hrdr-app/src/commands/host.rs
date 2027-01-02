use std::path::{
    Path,
    PathBuf,
};

use crate::Session;
use hrdr_agent::Agent;

use super::dispatch::open_system_handler;
use super::helpers::goal_popup_text;
use super::types::{
    ExpandMode,
    LineFuture,
    LineKind,
};

/// The sink [`CommandHost::identity_poster`] hands to a switch task: the identity the
/// agent actually adopted, the endpoint it talks to after the switch (`None` from a
/// caller that does not know it), the window it adopted (`None` when unknown), and
/// any compaction performed before adoption.
pub type IdentityPoster = Box<
    dyn Fn(hrdr_agent::ModelRef, Option<String>, Option<u32>, Option<hrdr_agent::CompactionReport>)
        + Send,
>;

/// Event sink for model calls made by an out-of-turn switch compaction.
pub type AgentEventPoster = Box<dyn Fn(hrdr_agent::AgentEvent) + Send + Sync>;

/// What an agent is running on: its identity, the endpoint it talks to and its
/// context window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentIdentity {
    pub model: hrdr_agent::ModelRef,
    pub base_url: String,
    pub context_window: Option<u32>,
}

impl AgentIdentity {
    /// What `agent` is running on now.
    pub fn of(agent: &Agent) -> Self {
        Self {
            model: agent.model_ref().clone(),
            base_url: agent.client().base_url().to_string(),
            context_window: agent.context_window(),
        }
    }
}

/// State the UI needs once switch preparation has released the agent lock.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SwitchCompletion {
    pub succeeded: bool,
    pub usage_emitted: bool,
    pub history_changed: bool,
    /// On a refusal, what the agent stayed on, read under the switch's own lock
    /// so no switch queued before or after it can make it stale. `None` when the
    /// switch succeeded: its `Identity` carries what the agent adopted.
    pub stayed_on: Option<AgentIdentity>,
}

/// Completion sink for switch preparation, successful or failed.
pub type SwitchCompletionPoster = Box<dyn Fn(SwitchCompletion) + Send + Sync>;

/// What a command that acts on a conversation says when
/// [`CommandHost::agent`] returns `None`: the pane is showing a run **restored**
/// from a saved session — readable history with no agent behind it to act on.
pub const VIEW_ONLY_PANE_MSG: &str = "this is a restored transcript — it is view-only; that command applies to the agent \
     you are looking at";

/// The capabilities a frontend exposes so the shared commands can drive it.
pub trait CommandHost {
    /// Emit a system line immediately (on the UI thread).
    fn info(&mut self, line: String);
    /// Report a command refusal or invalid usage. Defaults to [`Self::info`];
    /// frontends that track command outcomes (the hub bridge) override this so
    /// a refused slash command is acknowledged as failed rather than handled.
    fn error(&mut self, line: String) {
        self.info(line);
    }
    /// Whether the command was originated by the remote hub. Frontends with a
    /// remote bridge override this so refusal early-returns apply only to hub
    /// commands, preserving local slash-command behavior.
    fn is_hub_origin(&self) -> bool {
        false
    }
    /// Show `text` in an Esc-dismissible popup (a slash command's data output:
    /// `/help`, `/status`, `/cost`, …) instead of a transcript line. A
    /// frontend with no popup drops it.
    fn popup(&mut self, _text: String) {}
    /// Spawn `fut`; when it resolves, show its non-empty string as a system line.
    fn spawn_line(&self, fut: LineFuture) {
        post_async(self.line_poster(), fut, |_| LineKind::System);
    }
    /// Spawn `fut`; when it resolves, show its non-empty string in a popup
    /// ([`Self::popup`]).
    fn spawn_popup(&self, fut: LineFuture) {
        post_async(self.line_poster(), fut, |_| LineKind::Popup);
    }
    /// The agent a command **acts on**: the one the user is looking at.
    ///
    /// A command that inspects or changes *a conversation* — `/compact`, `/model`,
    /// `/tools`, `/prompt`, `/status`, `/temp`, `/doctor` — acts on the agent on
    /// screen, exactly as the input box does. A frontend that shows only one agent
    /// simply returns it.
    ///
    /// `None` when the pane on screen has no agent behind it: a run **restored**
    /// from a saved session is that session's history, shown view-only. There is
    /// no right agent to substitute — the session's own is a different
    /// conversation — so a command that needs one refuses with
    /// [`VIEW_ONLY_PANE_MSG`] instead of acting on the wrong agent.
    fn agent(&self) -> Option<hrdr_agent::AgentHandle>;

    /// The pane [`Self::agent`] answers for — the one on screen. A command that
    /// addresses a specific pane instead (a resume concerns the session's main
    /// agent whatever pane is focused) passes that pane and agent itself.
    fn agent_pane(&self) -> crate::PaneId {
        crate::PaneId::MAIN
    }

    /// Why [`Self::agent`] answered `None` — the line a conversation-scoped
    /// command says instead of acting on some other agent.
    ///
    /// The default is the view-only case: a pane showing a run restored from a
    /// saved session. A frontend whose panes can also be released mid-read (the
    /// TUI) distinguishes the two, so the message never claims a cause it does
    /// not know.
    fn no_agent_notice(&self) -> String {
        VIEW_ONLY_PANE_MSG.to_string()
    }

    /// Working directory the tools operate in.
    fn cwd(&self) -> PathBuf;
    /// Whether the agent on screen — the one [`Self::agent`] returns — is a
    /// sub-agent rather than the session's own. `/cwd` reads the viewed agent's
    /// directory but moves only the session's, so it needs to know which it has.
    fn viewing_sub_agent(&self) -> bool {
        false
    }

    /// Path-label style currently used by the frontend's chrome.
    fn unix_style_paths(&self) -> bool;

    /// The session store this frontend reads, lists and resumes sessions
    /// through. Required, not defaulted: a host that forgot to answer would
    /// fall back to the local default root for a hub- or temp-rooted session.
    fn sessions(&self) -> hrdr_agent::SessionStore;

    /// Whether this session may read project-scoped instruction files out of
    /// [`Self::cwd`] — the session agent's own
    /// [`hrdr_agent::Agent::project_instructions`], and the only answer a
    /// frontend is allowed to give. Required rather than defaulted: a host that
    /// forgot to answer would silently offer an untrusted directory's commands
    /// and skills, which is the whole failure this exists to prevent.
    fn project_instructions(&self) -> hrdr_agent::ProjectInstructions;
    /// Current endpoint base URL (recorded into saved sessions).
    fn base_url(&self) -> String;

    // The chrome below describes **the agent `agent()` returns** — the one on
    // screen. `set_model_ref` must therefore write to *that* agent's state, not to
    // a display copy of the session's: `/model` in a sub-agent's view switches that
    // sub-agent, and the status bar shows it because it is reading the very same
    // state.

    /// What the agent on screen is running on: provider AND model, as one value.
    ///
    /// One accessor, because it is one thing. The old `model()`/`provider()` pair
    /// let a caller read half of it, act on that half, and leave the other half
    /// describing a provider the model has never been served by.
    fn model_ref(&self) -> hrdr_agent::ModelRef;

    /// Update the displayed identity (the agent itself is switched in the same step
    /// by `apply_reference` (`crate::commands::model`), under its lock).
    fn set_model_ref(&mut self, reference: hrdr_agent::ModelRef);

    /// The model id alone — for the places that only render it.
    fn model(&self) -> String {
        self.model_ref().model().to_string()
    }
    /// The provider name alone — for the places that only render it.
    fn provider(&self) -> String {
        self.model_ref().provider().to_string()
    }

    /// Reset to a fresh conversation (clear transcript + agent history + session).
    fn clear_conversation(&mut self);

    /// The active session's file id, if one has been assigned.
    fn session_id(&self) -> Option<String>;
    /// Override the session's display name (used by `/rename`).
    fn set_session_label(&mut self, name: String);
    /// Persist the current conversation (assigning/reusing the session id).
    fn autosave(&mut self);
    /// Restore a resolved session (rebuild the transcript, adopt id/model/label).
    fn resume(&mut self, id: String, session: Session);

    /// A `Send`able closure that delivers an async result line onto the UI
    /// thread through the frontend's channel — the one primitive behind the
    /// [`spawn_line`](Self::spawn_line)/[`spawn_diff`](Self::spawn_diff)
    /// defaults (the host itself isn't `Send`, so they capture this).
    fn line_poster(&self) -> Box<dyn Fn(LineKind, String) + Send>;

    /// Like [`spawn_line`](Self::spawn_line), but the resolved string may be a
    /// unified diff: a real diff routes to the frontend's diff rendering,
    /// status/error lines stay plain (one classification rule for both).
    fn spawn_diff(&self, fut: LineFuture) {
        post_async(self.line_poster(), fut, |line| {
            if line.starts_with("diff ") {
                LineKind::Diff
            } else {
                LineKind::System
            }
        });
    }

    /// Whether a turn is currently running — the busy-guard for commands that
    /// mutate turn-coupled state (`/compact`, `/cwd`, …).
    fn is_busy(&self) -> bool;
    /// Launch a model turn with `prompt`. `show_as_user` displays it as a user
    /// message; `false` keeps it out of the transcript (`/init`).
    fn send_prompt(&mut self, prompt: String, show_as_user: bool);
    /// The goal of the agent commands act on, copied under its own mutex.
    /// Nothing here blocks on the agent lock, so a command can read it while a
    /// turn runs.
    fn goal(&self) -> Option<hrdr_agent::Goal>;
    /// Show that agent's goal in the frontend popup, or say there is none. The
    /// one implementation behind a bare `/goal` and a click on the TODO panel's
    /// goal row.
    fn show_goal(&mut self) {
        match self.goal() {
            Some(goal) => self.popup(goal_popup_text(&goal)),
            None => self.info("no goal".to_string()),
        }
    }
    /// Change the goal from the frontend, with no model turn, through the one
    /// goal API the `goal_*` tools use ([`hrdr_agent::Goal::apply`]). `Set`
    /// (`/goal <text>`) acts on the session's main agent, which
    /// [`Self::send_goal_note`] then tells; `/goal pause`, `resume` and `clear`
    /// act on the agent the commands act on.
    fn apply_goal(&mut self, op: hrdr_agent::GoalOp) -> hrdr_agent::GoalOutcome;
    /// Replace the input buffer.
    fn set_input(&mut self, text: String);
    /// Prepend text to the input buffer (`/add` attaches a file block).
    fn prepend_input(&mut self, text: String);
    /// Insert text at the input cursor (`/paste`).
    fn insert_input(&mut self, text: String);
    /// Read the OS clipboard as text (`/paste`). `None` = unavailable.
    fn read_clipboard(&self) -> Option<String> {
        None
    }
    /// Whether the tool-output mode is on (every tool block expanded). The
    /// frontend owns the expansion state, so `/verbose` reads it back to
    /// toggle with no argument.
    fn tool_expansion_on(&self) -> bool {
        false
    }
    /// Apply a `/verbose` mode to the tool-output display, returning the
    /// status line to show (the expansion state lives in the frontend).
    fn set_tool_expansion(&mut self, mode: ExpandMode) -> String;
    /// Whether the model's reasoning blocks render in full (`/thinking`). The
    /// frontend owns the toggle state, so a bare `/thinking` reads it back to
    /// flip it.
    fn thinking(&self) -> bool {
        false
    }
    /// Apply a `/thinking` toggle to the reasoning-block display, returning the
    /// status line to show (the state lives in the frontend).
    fn set_thinking(&mut self, on: bool) -> String {
        if on {
            super::helpers::thinking_msg::ON.to_string()
        } else {
            super::helpers::thinking_msg::OFF.to_string()
        }
    }

    /// Persist one setting to the user config file. Default writes directly;
    /// the TUI overrides to also suppress its config hot-reload.
    fn persist_setting(&mut self, key: &str, value: hrdr_agent::ConfigValue) {
        if let Err(e) = hrdr_agent::persist_setting(key, value, self.unix_style_paths()) {
            // A malformed config is refused rather than overwritten, so this is
            // the only place the user learns the setting did not stick.
            self.info(format!("couldn't save '{key}' to config: {e}"));
        }
    }
    /// The reasoning-effort label shown in status chrome.
    fn effort(&self) -> Option<String> {
        None
    }
    /// The session's display-name override (`/rename`), for `/status`.
    fn session_label(&self) -> Option<String> {
        None
    }
    /// The latest model call's `(prompt, completion)` token usage.
    fn context_usage(&self) -> Option<(u32, u32)> {
        None
    }
    /// The model's context window in tokens, if known.
    fn context_window(&self) -> Option<u32> {
        None
    }
    /// Session-cumulative `(input, output)` token counters.
    fn session_tokens(&self) -> (usize, usize) {
        (0, 0)
    }
    /// Session-cumulative prompt-cache figures — `(hit_rate, read, written)`,
    /// where the rate is over the prompt tokens of the calls that actually
    /// reported cache use.
    ///
    /// `None` when nothing reported any: an endpoint that does not publish
    /// these is not an endpoint whose cache is missing, and displaying it as a
    /// 0% rate would say it was.
    fn session_cache(&self) -> Option<(f64, usize, usize)> {
        None
    }
    /// Session-cumulative estimated cost in USD (0 when nothing was priced).
    fn session_cost(&self) -> f64 {
        0.0
    }
    /// Whether [`session_cost`](Self::session_cost) is only a floor because some
    /// unpriced call was excluded from it (`allow_unpriced`). When `true`, the
    /// cost must be shown flagged (`≥ $X`), never as a complete figure.
    fn session_cost_partial(&self) -> bool {
        false
    }
    /// Update the effort label (`None` clears to the model/provider default;
    /// persistence is dispatch's job).
    fn set_effort(&mut self, label: Option<String>) {
        let _ = label;
    }

    /// Called after `/cwd` switched the working directory (update dir/branch
    /// displays and invalidate any `@file` index).
    fn cwd_changed(&mut self, new: &Path) {
        let _ = new;
    }
    /// Kick off a compaction pass on a background task (runs like a turn:
    /// input queues behind it, cancel aborts it). When it lands the frontend
    /// shows [`crate::commands::compaction_message`], resets stale context usage, autosaves on
    /// success, and resumes queued sends — same semantics in both.
    ///
    /// No "compacting…" announcement precedes it: the frontend's own loader
    /// (the spinner line that replaces the generating message) already shows
    /// the compaction in progress.
    fn start_compaction(&mut self, instructions: Option<String>);

    /// Tell the session's agent the user set its goal to `goal`, with one note
    /// ([`crate::goal_set_note`]) sent the way any input is: an idle agent
    /// opens a turn with it, a busy one takes it at its next round boundary.
    /// `Err` says why it was not sent; the goal stays set either way.
    fn send_goal_note(&mut self, goal: String) -> Result<(), String>;

    /// Queue a `/compact` requested while the agent is mid-turn: it runs after
    /// the current turn ends, instead of refusing or reaching the model like a
    /// steer, and messages sent after it wait for it. A host without a queue
    /// drops it (the default); the TUI queues it on the agent's `InputQueue`
    /// and announces it.
    fn queue_compaction(&mut self, _instructions: Option<String>) {}

    /// Turns a completed TODO stays visible before pruning.
    fn todo_ttl(&self) -> u64 {
        crate::DEFAULT_TODO_TTL_TURNS
    }
    /// Apply a TODO lifetime (persistence is dispatch's job).
    fn set_todo_ttl(&mut self, turns: u64) {
        let _ = turns;
    }

    /// Apply a theme (a path to an hjkl theme TOML; `None` = the bundled
    /// default). Persistence is dispatch's job.
    fn set_theme(&mut self, path: Option<String>) {
        let _ = path;
    }
    /// Remove one setting from the user config file (`/theme` reset). Default
    /// writes directly; the TUI overrides to suppress its hot-reload.
    fn unpersist_setting(&mut self, key: &str) {
        if let Err(e) = hrdr_agent::remove_setting(key, self.unix_style_paths()) {
            self.info(format!("couldn't update config: {e}"));
        }
    }

    /// Open `url` in the user's browser (a browser login's authorize page). The
    /// default launches the OS default handler; a test host records it instead.
    fn open_browser(&mut self, url: &str) {
        let _ = open_system_handler(std::path::Path::new(url));
    }

    /// Open `path` in an editor (`/edit`). The default launches the OS default
    /// handler (`xdg-open` / `open` / `start`); the TUI overrides to suspend the
    /// terminal and run `$EDITOR` instead.
    fn open_editor(&mut self, path: PathBuf) {
        let label = hrdr_tools::display_path(&path, self.unix_style_paths());
        let line = match open_system_handler(&path) {
            Ok(()) => format!("opened {label} in the system editor"),
            Err(e) => format!("couldn't open {label}: {e}"),
        };
        self.info(line);
    }

    /// Current status-bar mode (frontends with a status bar override the pair).
    fn statusbar_mode(&self) -> crate::StatusBarMode {
        crate::StatusBarMode::Truncate
    }
    /// Apply a status-bar mode (persistence is dispatch's job).
    fn set_statusbar_mode(&mut self, mode: crate::StatusBarMode) {
        let _ = mode;
    }

    /// Re-read config and apply the live-changeable settings (frontends decide
    /// what that covers and emit their own status lines).
    fn reload_config(&mut self) {
        self.info("reload isn't supported here".to_string());
    }

    /// Resolve a provider preset by name (built-ins + `[providers.<name>]`
    /// from config). `None` = unknown / no provider support.
    fn resolve_provider(&self, name: &str) -> Option<hrdr_agent::ResolvedProvider> {
        let _ = name;
        None
    }
    /// Update the displayed endpoint after a provider switch (`/model` picker or `/login`).
    fn set_base_url(&mut self, url: String) {
        let _ = url;
    }
    /// Update the displayed context window after a provider switch (`/model` picker or `/login`).
    fn set_context_window(&mut self, tokens: Option<u32>) {
        let _ = tokens;
    }

    /// A `Send`able sink that applies an identity the agent has ACTUALLY ADOPTED —
    /// model, and optionally the endpoint and window that moved with it — onto the
    /// chrome, from the background task that adopted it.
    ///
    /// The chrome must not run ahead of the agent. Settling a `/model` switch can
    /// need a network round-trip (confirming a ChatGPT entitlement the cache cannot
    /// vouch for), and a switch that is then refused must leave the status bar where
    /// the agent stayed — so nothing is displayed until the agent has taken it. The
    /// async analogue of [`set_model_ref`](Self::set_model_ref) +
    /// [`set_base_url`](Self::set_base_url) + [`set_context_window`](Self::set_context_window),
    /// the way [`line_poster`](Self::line_poster) is of a printed line.
    fn identity_poster(&self, pane: crate::PaneId) -> IdentityPoster {
        let _ = pane;
        Box::new(|_, _, _, _| {})
    }

    /// Record events emitted by compaction inside an interactive switch. The
    /// default is a no-op for frontends that do not track per-pane usage.
    fn agent_event_poster(&self, pane: crate::PaneId) -> AgentEventPoster {
        let _ = pane;
        Box::new(|_| {})
    }

    /// Report that switch preparation finished after its agent lock was released.
    /// The completion carries whether compaction emitted billable usage and whether
    /// successful preparation replaced the conversation history.
    fn switch_completion_poster(&self, pane: crate::PaneId) -> SwitchCompletionPoster {
        let _ = pane;
        Box::new(|_| {})
    }

    /// Begin the `/login` wizard. A frontend that supports it stashes
    /// [`LoginWizard::start`](crate::LoginWizard::start)'s result in a modal
    /// slot and routes subsequent submitted lines to
    /// [`LoginWizard::step`](crate::LoginWizard::step); the default reports it's
    /// unavailable.
    fn begin_login(&mut self) {
        self.info("/login isn't available in this frontend".to_string());
    }

    /// Open the ChatGPT sign-in: the saved accounts, or the browser when there
    /// are none.
    fn begin_chatgpt_login(&mut self) {
        self.info(format!(
            "{} isn't available in this frontend",
            crate::CHATGPT_SIGN_IN_LABEL
        ));
    }

    /// Sign the active ChatGPT account out (`/logout`).
    fn begin_logout(&mut self) {
        self.info("/logout isn't available in this frontend".to_string());
    }

    /// A credential was just saved for `provider` (`/login`, key replacement):
    /// refetch that provider's model list, ignoring the cache freshness window,
    /// and refresh any open model picker when it lands. The default is a no-op
    /// for frontends without a background refresh; the TUI overrides it.
    fn refresh_provider_models(&mut self, _provider: &str) {}

    /// Open the interactive `/model` selector — a filterable list of every model
    /// across the configured providers. A frontend that supports it stashes the
    /// selector in a modal slot; the default lists the models as text instead.
    fn begin_model_selector(&mut self) {
        self.info("model selector isn't available in this frontend".to_string());
    }

    /// Open the `/model` selector restricted to `provider`'s models.
    ///
    /// The UI's answer to "you named a provider, but a provider is not a model"
    /// (see [`apply_provider_or_pick`](crate::apply_provider_or_pick)): after a
    /// `/login` to a provider that declares no default and that you have never used,
    /// the useful thing is a list of its models, not an error. The default falls
    /// back to the unfiltered picker.
    fn begin_model_selector_for(&mut self, provider: &str) {
        let _ = provider;
        self.begin_model_selector();
    }

    /// Open the interactive `/resume` session picker — a filterable list of
    /// saved sessions, newest first. A frontend that supports it stashes the
    /// selector in a modal slot; the default falls back to the text listing.
    fn begin_session_selector(&mut self) {
        self.info(crate::session_list_text_in(
            &self.sessions(),
            self.unix_style_paths(),
        ));
    }

    /// Open the interactive `/commands` picker — the discovered `:name` prompt
    /// templates and skill bundles; picking one inserts `:name ` into the input.
    /// The default lists them as text.
    fn begin_command_selector(&mut self) {
        // `discover_commands` always returns hrdr's built-ins (`:commit`,
        // `:release`, `:review`) even with no command files on disk, so the list
        // is never empty — no "no commands yet" fallback needed here.
        let cwd = self.cwd();
        let project = self.project_instructions();
        let tool_names = self
            .agent()
            .map(|agent| agent.skill_tool_names())
            .unwrap_or_default();
        let mut skills = crate::discover_skills(&cwd, project);
        crate::retain_skills_for_tools(&mut skills, &tool_names);
        let entries = crate::prompt_entries(
            &crate::discover_commands(&cwd, project).commands,
            &skills,
            self.unix_style_paths(),
        );
        let mut s = format!(
            "{} commands and skills (invoke with :name [arguments]):",
            entries.len()
        );
        for entry in entries {
            s.push_str(&format!("\n  :{} — {}", entry.name, entry.detail()));
            s.push_str(&format!("  [{}]", entry.source));
        }
        self.info(s);
    }

    /// Open the interactive `/effort` picker — the reasoning levels the
    /// current model accepts (models.dev catalog), highest first, "Default"
    /// on top. A frontend that supports it stashes the selector in a modal
    /// slot; the default lists the levels as text.
    fn begin_effort_selector(&mut self) {
        let reference = self.model_ref();
        let choices = crate::effort_choices(Some(reference.provider().as_str()), reference.model());
        let mut s = format!(
            "effort: {} — levels for this model:",
            self.effort().unwrap_or_else(|| "default".into())
        );
        for c in choices {
            s.push_str(&format!("\n  {}", c.label));
            if !c.detail.is_empty() {
                s.push_str(&format!(" — {}", c.detail));
            }
        }
        self.info(s);
    }

    /// Open the interactive `/theme` picker — the baked-in themes plus any
    /// user theme files. A frontend that supports it stashes the selector in a
    /// modal slot; the default lists the choices as text.
    fn begin_theme_selector(&mut self) {
        let mut s = String::from("themes (apply with /theme <name or path>):");
        for c in crate::theme_choices(self.unix_style_paths()) {
            s.push_str(&format!("\n  {}  [{}]", c.name, c.source));
        }
        self.info(s);
    }

    /// Whether this frontend supports `cmd` (used to filter `/help`).
    fn supports_command(&self, _cmd: &str) -> bool {
        true
    }

    /// Frontend-specific keybinding tips shown at the top of `/help`, ahead of
    /// the command list.
    fn help_tips(&self) -> Option<String> {
        None
    }
}

/// The one async-result→chrome primitive behind the [`CommandHost`] spawn
/// defaults: await `fut`, and deliver its non-empty string through `poster`
/// (the host itself isn't `Send`, so the spawned task captures these instead).
fn post_async(
    poster: Box<dyn Fn(LineKind, String) + Send>,
    fut: LineFuture,
    classify: impl Fn(&str) -> LineKind + Send + 'static,
) {
    tokio::spawn(async move {
        let line = fut.await;
        if !line.is_empty() {
            poster(classify(&line), line);
        }
    });
}
