# Colour schemes modelled on the big AI harnesses, and following the focused model

2027-01-01

Owner request (2027-01-01): bundle colour schemes that imitate the big AI coding
harnesses — `claude`, `codex`, `opencode`, `agy` (Antigravity/Gemini) and `grok`
first, with `copilot`, `cursor`, `windsurf`, `amp` and `aider` as follow-ups
where they look distinct enough — and add optional theme switching that loads
the scheme for the model used by the focused agent.

**Where it fits:** bundled themes are `crates/hrdr-app/themes/*.toml` plus an
entry in `BUILTIN_THEMES` (`crates/hrdr-app/src/themes.rs`), loaded by name
through `Theme::load` (`crates/hrdr-tui/src/theme.rs`) from the `theme` config
key, `/theme` and the `/theme` picker; user themes come from
`~/.config/hrdr/themes/*.toml`.

**What it would take (shape agreed with the owner):**

- the five palettes as bundled TOMLs, registered and pickable;
- an opt-in switch: config key `follow_model_theme` (default off), env
  `HRDR_FOLLOW_MODEL_THEME`, CLI `--follow-model-theme`; optional
  `[model_themes]` override table mapping provider, `provider://model` or a bare
  model id to a theme name; provider-derived defaults when no rule matches
  (`claude`→`claude`, `openai`/`codex`→`codex`, `opencode`→`opencode`,
  `gemini`/`agy`→`agy`, `grok`/`xai`→`grok`), falling back to `theme`;
- while following is on, the focused agent's theme is applied at startup and on
  focus change; a manual `/theme` pick turns following off for the session;
- the default theme and README screenshots stay as they are;
- docs (`docs/tui.md`, `docs/tui-guide.md`, `docs/configuration.md`) and the
  `AGENTS.md` config-table and env lists updated.

**Evidence:** `crates/hrdr-app/src/themes.rs`, `crates/hrdr-tui/src/theme.rs`,
`crates/hrdr-app/themes/tokyonight.toml` (the palette keys a theme defines).
