//! Key routing for the model, session, theme, effort and command pickers, what
//! each pick applies, refused-default recovery and held startup input.

use super::*;
use crate::app::selector::{
    SelectorKey,
    selector_key,
};
use hrdr_app::CommandHost;

impl super::App {
    /// A refused startup default: say why in the transcript, then open the model
    /// picker on that provider's usable models. `hrdr_tui::run` calls this once,
    /// before the first frame, when `main` recovered an access refusal instead
    /// of exiting. It never picks a model — a person is at the keyboard.
    ///
    /// Only the identity that was actually refused is answered: `App::new` may
    /// have auto-resumed a session, and that session's own model (and provider) is
    /// what the launch default no longer describes — nothing is shown or opened for
    /// a model this session is not on.
    pub(crate) fn recover_refused_default(&mut self, refusal: crate::RefusedDefault) {
        if self.state().model != refusal.refused {
            return;
        }
        {
            let mut host = TuiHost {
                app: self,
                from_hub: false,
                hub_error: None,
            };
            host.begin_model_selector_for(refusal.refused.provider().as_str());
        }
        if self.model_selector.is_some() {
            self.push_entry(Entry::notice(refusal.notice));
        } else {
            // The picker could not open (no choices for the provider yet), so do
            // not promise one: say what to run instead, and hold no launch line
            // behind a selector that is not on screen.
            self.push_entry(Entry::notice(format!(
                "{}\nrun /model to pick one, or edit `model` in the config file",
                refusal.notice
            )));
        }
    }

    /// Put a launch message held behind the refused-default picker back in the
    /// input box: the pick was cancelled (or refused), so the words are the user's
    /// again — unsent, and never on an identity the account rejected.
    pub(in crate::app) fn restore_held_startup_input(&mut self) {
        if let Some(input) = self.held_startup_input.take() {
            let typed = self.editor.content();
            if typed.trim().is_empty() {
                self.editor.set_content(&input);
            } else {
                // The user has typed while the picker was open: put the held line
                // above it instead of over it. One undoable edit, so undo brings
                // the typed text back.
                self.editor.replace_content(&format!("{input}\n{typed}"));
            }
        }
    }

    /// Route one key to the open `/model` selector: Esc/Ctrl+C closes it,
    /// Up/Down move the highlight, Enter applies the highlighted model (switching
    /// provider + model), and any other character edits the fuzzy filter. Caller
    /// checks `self.model_selector.is_some()` first.
    pub(in crate::app) fn model_selector_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::{
            KeyCode,
            KeyModifiers,
        };
        match selector_key(&mut self.model_selector, key) {
            SelectorKey::Close => {
                self.close_model_selector();
                // Esc/Ctrl+C is the user declining to pick: a launch message held
                // for that pick belongs back in the input box, unsent.
                self.restore_held_startup_input();
            }
            SelectorKey::Handled => {}
            SelectorKey::Other(key) => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    // Enter switches for this session; Ctrl+D also persists the pick as
                    // the config default (provider + model), so it sticks next launch.
                    KeyCode::Enter => self.apply_selected_model(false),
                    KeyCode::Char('d') if ctrl => self.apply_selected_model(true),
                    _ => {}
                }
            }
        }
    }

    /// Apply the highlighted model from the `/model` selector and close it. When
    /// `set_default` is true, also persist the pick as the config default
    /// (top-level `provider` + `model`), so it survives a restart.
    fn apply_selected_model(&mut self, set_default: bool) {
        let Some(c) = self
            .model_selector
            .as_ref()
            .and_then(|s| s.current())
            .cloned()
        else {
            // Nothing under the filter: no switch will come, so a held launch
            // message must not keep waiting for one.
            self.close_model_selector();
            self.restore_held_startup_input();
            return;
        };
        self.close_model_selector();
        if set_default {
            // One `provider://model` value — never a separate `provider` key, and
            // never a bare model that loses which provider it's on.
            self.persist_setting(
                "model",
                hrdr_agent::ConfigValue::Str(&format!("{}://{}", c.provider, c.model)),
            );
        }
        // Scope the host borrow so the confirmation line can be pushed after.
        let (line, switching) = {
            let mut host = TuiHost {
                app: self,
                from_hub: false,
                hub_error: None,
            };
            match hrdr_app::apply_choice(&mut host, &c.provider, c.model.clone(), c.context_window)
            {
                Ok(()) => {
                    // Bump the selection count (selector ordering).
                    hrdr_agent::record_model_use(&c.provider, &c.model);
                    let what = if set_default {
                        "default set"
                    } else {
                        "model →"
                    };
                    (
                        format!("{what} {} · {}", c.model_label, c.provider_label),
                        true,
                    )
                }
                // A turn is running: the live switch is rejected, but a default
                // written to config still took effect for next launch.
                Err(e) if set_default => (
                    format!(
                        "default set: {} · {} — {e}",
                        c.model_label, c.provider_label
                    ),
                    false,
                ),
                Err(e) => (e, false),
            }
        };
        if !switching {
            // Nothing was switched, so no completion will arrive to release a
            // launch message the picker was holding.
            self.restore_held_startup_input();
        }
        self.system(line);
    }

    /// Route one key to the open `/resume` session picker: Esc/Ctrl+C closes
    /// it, Up/Down move the highlight, Enter resumes the highlighted session,
    /// and any other character edits the fuzzy filter. Caller checks
    /// `self.session_selector.is_some()` first.
    pub(in crate::app) fn session_selector_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::KeyCode;
        match selector_key(&mut self.session_selector, key) {
            SelectorKey::Close => self.session_selector = None,
            SelectorKey::Handled => {}
            SelectorKey::Other(key) => {
                if key.code == KeyCode::Enter {
                    self.apply_selected_session();
                }
            }
        }
    }

    /// Resume the highlighted session from the `/resume` picker and close it.
    /// `apply_session` re-checks the busy guard, so a mid-turn Enter is
    /// rejected with the shared message rather than corrupting the swap.
    fn apply_selected_session(&mut self) {
        let Some(m) = self
            .session_selector
            .as_ref()
            .and_then(|s| s.current())
            .cloned()
        else {
            self.session_selector = None;
            return;
        };
        self.session_selector = None;
        // Take the session's open-lock before loading and before releasing the
        // current one: a session held open in another window is refused, and the
        // current session is left untouched.
        self.resume_locked_path(m.id, &m.path);
    }

    /// Route one key to the open `/theme` picker: Esc/Ctrl+C closes it and
    /// restores the original theme, Up/Down move the highlight (live-previewing
    /// the highlighted theme), Enter applies + persists it, and any other
    /// character edits the fuzzy filter. Caller checks
    /// `self.theme_selector.is_some()` first.
    pub(in crate::app) fn theme_selector_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::KeyCode;
        match selector_key(&mut self.theme_selector, key) {
            SelectorKey::Close => self.close_theme_selector(),
            SelectorKey::Handled => self.preview_selected_theme(),
            SelectorKey::Other(key) => {
                if key.code == KeyCode::Enter {
                    self.apply_selected_theme();
                }
            }
        }
    }

    /// Route one key to the open `/commands` picker: Esc/Ctrl+C closes it,
    /// Up/Down move the highlight, Enter inserts `:name ` into the input, and
    /// any other character edits the fuzzy filter. Caller checks
    /// `self.command_selector.is_some()` first.
    pub(in crate::app) fn command_selector_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::KeyCode;
        match selector_key(&mut self.command_selector, key) {
            SelectorKey::Close => self.command_selector = None,
            SelectorKey::Handled => {}
            SelectorKey::Other(key) => {
                // Enter inserts the invocation and hands the cursor back — the
                // user finishes the arguments and submits like any message.
                if key.code == KeyCode::Enter {
                    let chosen = self
                        .command_selector
                        .as_ref()
                        .and_then(|s| s.current())
                        .map(|sk| sk.name.clone());
                    self.command_selector = None;
                    if let Some(name) = chosen {
                        self.editor.set_content(&format!(":{name} "));
                    }
                }
            }
        }
    }

    /// Close the `/model` picker and bump the generation so any in-flight catalog
    /// load is ignored when it lands.
    pub(in crate::app) fn close_model_selector(&mut self) {
        self.model_selector = None;
        self.model_loading = false;
        self.acp_model_loading = false;
        self.model_source = None;
        self.model_chatgpt.clear();
        self.model_filter_provider = None;
        self.model_gen = self.model_gen.wrapping_add(1);
    }

    /// Cancel the `/theme` picker. If there was a preview, restore the theme it
    /// replaced, or the one reloaded since.
    fn close_theme_selector(&mut self) {
        if self.theme_selector.take().is_some()
            && let Some(orig) = self.theme_original.take()
        {
            self.theme = orig;
            crate::ui::clear_transcript_cache();
        }
    }

    /// Live preview: paint the highlighted theme (the whole UI redraws with it
    /// next frame). No row under the filter → show the original again.
    pub(in crate::app) fn preview_selected_theme(&mut self) {
        let Some(sel) = &self.theme_selector else {
            return;
        };
        let original = self
            .theme_original
            .get_or_insert_with(|| self.theme.clone());
        self.theme = match sel.current() {
            Some(c) => crate::theme::Theme::load(Some(&c.spec), self.color_depth),
            None => original.clone(),
        };
        crate::ui::clear_transcript_cache();
    }

    /// Apply the highlighted theme from the `/theme` picker, persist it as the
    /// config default, and close the picker.
    fn apply_selected_theme(&mut self) {
        let Some(sel) = self.theme_selector.take() else {
            return;
        };
        let original = self.theme_original.take();
        let Some(c) = sel.current().cloned() else {
            if let Some(orig) = original {
                self.theme = orig;
                crate::ui::clear_transcript_cache();
            }
            return;
        };
        self.theme = crate::theme::Theme::load(Some(&c.spec), self.color_depth);
        self.theme_spec = Some(c.spec.clone());
        crate::ui::clear_transcript_cache();
        // A picker choice is a manual pick like `/theme <name>`: it stops the
        // model's theme from taking the screen back.
        self.stop_following_model_theme();
        self.persist_setting("theme", hrdr_agent::ConfigValue::Str(&c.spec));
        self.system(format!("theme → {} ({})", c.name, c.source));
    }

    /// Route one key to the open `/effort` picker: Esc/Ctrl+C closes it,
    /// Up/Down move the highlight, Enter applies the highlighted level, and
    /// any other character edits the fuzzy filter. Caller checks
    /// `self.effort_selector.is_some()` first.
    pub(in crate::app) fn effort_selector_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::KeyCode;
        match selector_key(&mut self.effort_selector, key) {
            SelectorKey::Close => self.effort_selector = None,
            SelectorKey::Handled => {}
            SelectorKey::Other(key) => {
                if key.code == KeyCode::Enter {
                    self.apply_selected_effort();
                }
            }
        }
    }

    /// Apply the highlighted effort from the `/effort` picker and close it:
    /// set (or, for "Default", clear) the status-bar label, persist the pick
    /// as the config default, and push it to the model client so it's sent as
    /// `reasoning_effort` (or an Anthropic thinking budget) on the next call.
    fn apply_selected_effort(&mut self) {
        let Some(c) = self
            .effort_selector
            .as_ref()
            .and_then(|s| s.current())
            .cloned()
        else {
            self.effort_selector = None;
            return;
        };
        self.effort_selector = None;
        match &c.value {
            Some(v) => self.persist_setting("effort", hrdr_agent::ConfigValue::Str(v)),
            None => self.unpersist_setting("effort"),
        }
        // The agent you are looking at, like every other command — and the agent
        // publishes the new effort itself, so the chrome follows without a copy.
        // A restored (view-only) pane has no agent to set it on; the picker was
        // already refused at open, so this is the belt to that brace.
        let Some(agent) = self.active_agent() else {
            let notice = self.no_agent_notice();
            self.system(notice);
            return;
        };
        let value = c.value.clone();
        agent.mutate_process(move |a| a.set_effort(value));
        self.system(match &c.value {
            Some(v) => format!("effort → {} ({v})", c.label),
            None => "effort → default (the model/provider default)".to_string(),
        });
    }
}
