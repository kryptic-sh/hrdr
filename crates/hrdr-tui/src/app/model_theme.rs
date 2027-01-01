//! Following the focused agent's model with a theme: the `follow_model_theme`
//! switch and `[model_themes]` table the config hands over, the one function
//! that turns them into the theme on screen, and turning following off when the
//! user picks a theme by hand.

use super::*;

impl App {
    /// Take the model-theme settings from a freshly loaded
    /// [`hrdr_app::UiConfig`] (startup and config reload alike).
    ///
    /// A stop the user asked for this session survives the reload: a manual
    /// `/theme` pick turned following off for the session, so a config write —
    /// `/reload`, an editor save, another hrdr session — must not turn it back
    /// on.
    pub(crate) fn set_model_theme_config(&mut self, ui: &hrdr_app::UiConfig) {
        self.theme_spec = ui.theme.clone();
        self.follow_model_theme = ui.follow_model_theme && !self.follow_model_theme_stopped;
        self.model_themes = ui.model_themes.clone();
    }

    /// The theme spec in force: the focused agent's model theme while following
    /// is on and the model names one (an explicit `[model_themes]` rule, else
    /// its provider's harness palette), and otherwise the configured `theme`.
    /// `None` is the baked-in default theme.
    pub(crate) fn focused_theme_spec(&self) -> Option<String> {
        if self.follow_model_theme
            && let Some(spec) =
                hrdr_app::followed_theme(&self.active_model_ref(), &self.model_themes)
        {
            return Some(spec);
        }
        self.theme_spec.clone()
    }

    /// Make the theme [`Self::focused_theme_spec`] selects. Every path that
    /// re-decides the theme — startup, a focus change, a focused identity change,
    /// a config reload — goes through here, so the transcript cache is dropped in
    /// one place.
    pub(crate) fn apply_focused_theme(&mut self) {
        self.theme =
            crate::theme::Theme::load(self.focused_theme_spec().as_deref(), self.color_depth);
        crate::ui::clear_transcript_cache();
    }

    /// Re-make the theme when the focused agent's `provider://model` identity
    /// moved from `before` without a focus change — a `/model` switch, an adopted
    /// session, or the agent publishing its own chrome into the registry. An
    /// unchanged identity, and a session with following off, leave the theme (and
    /// the transcript cache) alone.
    pub(crate) fn retheme_if_model_changed(&mut self, before: &hrdr_agent::ModelRef) {
        if self.follow_model_theme && self.active_model_ref() != *before {
            self.apply_focused_theme();
        }
    }

    /// A manual `/theme` pick is explicit user intent: stop following the
    /// focused agent's model for the rest of the session, and say so. The stop
    /// is remembered so a config reload keeps following off — but only a
    /// session that was actually following latches it: a pick in a default-off
    /// session had nothing to stop, so a later `follow_model_theme = true` from
    /// the config still takes effect on the next reload.
    pub(crate) fn stop_following_model_theme(&mut self) {
        if self.follow_model_theme {
            self.follow_model_theme = false;
            self.follow_model_theme_stopped = true;
            self.system("model theme following off for this session");
        }
    }
}
