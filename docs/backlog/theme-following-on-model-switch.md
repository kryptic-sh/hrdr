# Theme following does not re-apply on a `/model` switch or auto-resume

2027-01-01

With `follow_model_theme` on, the focused agent's model theme applies at startup
and on a focus change (`App::apply_focused_theme` in
`crates/hrdr-tui/src/app/model_theme.rs`). Switching the model with `/model`, or
adopting a session on auto-resume, changes the agent's model without changing
focus, so the theme stays the old one until the next focus change — the gap was
documented in `docs/tui.md` and `docs/tui-guide.md` when following landed (owner
accepted it as a follow-up).

**What it would take:** re-apply the focused theme when the focused agent's
provider/model identity changes (after `/model`, after auto-resume adoption, and
anywhere else `model`/`provider` on the focused entry is replaced), without
touching the "a manual `/theme` pick turns following off" rule; test each of
those paths with following on.
