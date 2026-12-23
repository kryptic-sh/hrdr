# The model-switch e2e window tracks the prompt's size by hand

Raised 2026-12-21.

**Open:** `switched_identity_reaches_autosave_after_agent_unlock`
(`crates/hrdr-tui/src/app/e2e/models.rs`) needs a model window just above the
fixed prompt plus tool schemas, so every prompt or tool addition breaks it;
three slices raised it on 2026-12-21 alone. Derive the window from the measured
fixed cost instead of a literal.

**What it takes:** compute the window from the same measured cost the test
already has, and keep the test discriminating.
