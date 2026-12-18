# 17 — `/buddy` companion

Status: **planned** (not started; no slices implemented).

A small local terminal companion that sits beside the message box, can be
hatched through `/buddy`, petted by clicking, and reacts to session events with
local remarks. It never enters the conversation history, never counts toward a
provider's usage, and sends nothing off the machine.

## Goal

Give hrdr a lightweight, optional mascot with the same shape as Claude Code's
`/buddy` feature — hatch/select in a picker, persists across sessions, one
companion per install, click to pet, occasional comments — while keeping hrdr's
principles: local-only by default, no transcript excerpts sent anywhere, no
extra model calls per turn, and no effect on the agent's context or token use.

## What exists today (verified 2026-12-18)

- **Slash commands:** `SLASH_COMMANDS` and `HELP_GROUPS` in
  `crates/hrdr-app/src/lib.rs` feed completions, `is_known_command` and `/help`;
  `hrdr_app::dispatch` handles shared commands, while the TUI intercepts
  TUI-local ones in `App::handle_slash` (`crates/hrdr-tui/src/app/commands.rs`)
  — `/background`, `/usage`, `/errors` are the closest precedents. Every new
  command must be added to both tables so help and completion agree.
- **Pickers:** `Selector<T>` in `crates/hrdr-tui/src/app/selector.rs` is the
  shared filterable list used by `/model`, `/theme`, `/effort`, `/resume` and
  the `/login` provider rows; each picker defines its choice type, haystack and
  key handler (`selector_key`), and stores a `Option<Selector<…>>` on `App`.
  Modal key precedence is in the TUI input loop and `App` key handling.
- **Persistence:** per-user data lives under `hjkl_xdg::data_dir("hrdr")` —
  `last_model.json` and `model_usage.json` in `crates/hrdr-agent/src/models.rs`,
  and the history file in `crates/hrdr-app/src/history.rs` — written atomically
  via `hrdr_llm::write_atomic` / `hrdr_agent::write_atomic`. The test harness
  (`hrdr-test-support`) redirects `HOME`/XDG roots before any test runs.
- **Drawing and mouse:** `ui::draw` lays out transcript, live panel, input and
  status-bar chunks; `draw_input` owns the input pane and publishes
  `App::input_rect`. Hit rects live on `App` (`input_rect`, `row_hits`,
  `background_button`, …) and resolve through `App::hovered_rect` and
  `App::on_mouse`; `draw_hover` → `paint_hover` currently underlines the hovered
  rect (the backlog has a pending change to a background tint instead).
  `glyphs::sanitize` runs after drawing and converts colour depth/ASCII mode.
- **Session events:** the main agent's `AgentEvent`s reach `App::apply_event`
  through `TurnMsg::Event`; an idle/timed ticker in `tui.rs` redrives the loop
  for animations and debounced work. `App` already knows when a turn is running,
  when the model selector/modal is open, and the active theme/width.
- **Local dependencies:** `hrdr-agent` already depends on `sha2` and `rand`
  (workspace crates); hrdr has no account identity and is multi-provider/local,
  so the companion's identity must be local rather than account-derived.

## Design

- **Local, deterministic traits.** Put the pure model in a new
  `crates/hrdr-agent/src/buddy.rs` (re-exported from the crate root):
  - `BuddyBones`: deterministic species, rarity, palette/sprite, and five stats
    — `debugging`, `patience`, `chaos`, `wisdom`, `snark` (0–100, one peak and
    one dump stat) — derived from a stored 32-byte seed via a fixed SHA-256
    stream. Bones are always recomputed from the seed; edited bone fields in a
    hand-edited file are ignored.
  - `BuddySoul`: name and one-line personality/description (default
    locally-generated from species/stats; optionally provider-generated in slice
    3).
  - `BuddyState`: `seed`, `hatched`, `enabled`, `muted`, `soul`, schema version.
    Stored at `$XDG_DATA_HOME/hrdr/buddy.json` with atomic writes. Hatching
    generates the seed once and stores it; the companion is never rerolled by
    `/buddy`. Turning it off keeps the record so turning it back on restores the
    same buddy.
- **Commands.** Register `/buddy` in both command tables and handle it in the
  TUI (shared text formatting can live in `hrdr-app` for headless status):
  - bare `/buddy` opens the buddy picker: when unhatched, the pre-generated
    buddy preview is selected and Enter/click hatches it; when hatched, rows
    offer "your buddy" and "no buddy" (turn off/on);
  - `/buddy pet` triggers the pet reaction;
  - `/buddy card` opens a notice popup with the ASCII sprite, name, species,
    rarity and the five stats;
  - `/buddy mute` / `/buddy unmute` silence or restore speech bubbles;
  - `/buddy off` / `/buddy on` hide or show without losing the buddy. Buddy
    commands are local state changes and may run while a turn is active.
- **Placement and interaction.** Draw the sprite beside the input pane (a
  reserved right-hand column inside the input area, only when hatched, enabled
  and the terminal is wide enough; never shrink the editor below its minimum).
  Publish a `buddy_rect` hit rect alongside `input_rect`; clicking it pets the
  companion (short hearts/sparkle animation, temporary UI state). Hover uses the
  clickable-target hover treatment (background tint, per the backlog item — no
  underline). Hide the sprite and its hit rect while an overlay modal owns the
  keyboard or when the layout is too narrow, so it cannot cover a prompt or
  steal a click. Sprites are ASCII/geometric-width frames that survive
  `glyphs::sanitize` in ASCII and monochrome modes.
- **Speech (local, no model call).** A small quip engine reacts to already
  emitted events — a failed `ToolEnd`, a long-running tool, `TurnDone`,
  compaction, a finished sub-agent, idle time — using species/stat-weighted
  canned lines. Speech is sampled with a cooldown and occasional breaks,
  respects `muted`/`off`, is rendered as a short bubble near the sprite, and is
  **never** pushed to the transcript, a session file, the agent's message queue
  or the usage ledger.
- **Privacy and cost.** Default path makes zero network requests and sends no
  transcript, tool output, folder name or commit titles. The optional soul
  generation (slice 3) is explicit opt-in at hatch, uses the user's configured
  provider with a visible cost notice, stores only the generated name/text, and
  never runs per turn.

## Slice 1 — core model, persistence, picker and static sprite

- Add `crates/hrdr-agent/src/buddy.rs` with `BuddyBones`, `BuddySoul`,
  `BuddyState`, deterministic derivation, serde schema, data path and atomic
  load/save; unit tests for determinism, stat bounds/peak-dump, corrupt/missing
  file fallback and state round-trip.
- Add buddy choices/haystack/labels in `hrdr-app` (like the login/theme choice
  types), register `/buddy` in `SLASH_COMMANDS` and `HELP_GROUPS`, and add the
  TUI `buddy_selector` plus key handling for the hatch / no-buddy picker and
  `/buddy pet|card|mute|unmute|off|on`.
- Load state at TUI startup; draw the static sprite in `draw_input` when
  hatched/enabled and wide enough; publish `buddy_rect` and click-to-pet state;
  hide under modal overlays and narrow terminals.
- Changelog entry and e2e coverage for picker hatch/turn-off, persistence across
  a restart, sprite presence/absence, hover/click rect, and ASCII/monochrome
  rendering.

## Slice 2 — living companion: animation, speech and card polish

- Idle animation frames driven by the existing ticker without waking an idle
  session unnecessarily; pet animation and temporary speech-bubble lifetime.
- Quip engine wired to `App::apply_event` / `TurnMsg` events with cooldown,
  breaks, mute/off gating and stat/species weighting; never recorded in
  transcript/session/history.
- `/buddy card` popup shows sprite, rarity/species, stats and a current
  mood/state line; suppress speech where it would collide with popups or the
  completion window.
- Deterministic tests inject turn/event counts (no sleeps) for cooldown, sample
  selection, muted/off and non-persistence of speech.

## Slice 3 — optional provider-generated soul (opt-in)

- At hatch (or `/buddy card`), an explicit opt-in action asks the configured
  provider once for a name and one-line personality, showing the model and that
  it is a normal priced call; failures fall back to the local soul.
- Store only the generated soul in `buddy.json`; no automatic per-turn model
  calls and no session excerpt upload.

## Traps

- **Do not render the buddy as a transcript entry.** It must not persist to the
  session file, pollute `/export` or selection/copy, or acquire a tool-group
  hover hit rect; keep it a chrome element with its own rect in the input area.
- **Never send speech through the agent.** A quip is not a `Steer`, `Envelope`
  or history message and must not cost tokens or alter the model's context.
- **`draw_input` owns the whole input pane.** Reserving a column must keep the
  editor usable and keep `input_rect` accurate for selection/copy; hide rather
  than clip on narrow terminals.
- **ASCII and monochrome passes run after draw.** Use narrow/ASCII-safe sprite
  glyphs and test through `glyphs::sanitize`; do not rely on wide emoji.
- **Modal precedence.** The buddy picker follows the same input-loop ordering as
  `model_selector`/`theme_selector`; Esc closes without changing state and other
  modals must not receive stray keys.
- **Deterministic state, deterministic tests.** Bones are recomputed from the
  seed; state writes are atomic and sandbox-safe; quips and animations use
  injected turn/clock values rather than real sleeps.
- **No account identity.** There is no hrdr account/Pro tier to derive traits
  from; use the locally generated seed and keep the feature opt-in for everyone.

## Tests

- Pure `buddy` tests: same seed → identical traits; all species/rarities/stat
  bounds reachable and stable; one peak + one dump stat; serde round-trip and
  forward-compatible unknown fields; missing/corrupt `buddy.json` behaves as
  unhatched; hatch/off/on/mute transitions keep the same seed.
- Command/picker tests: `/buddy` opens the picker; Enter hatches; reopening
  shows the buddy and "no buddy"; turning off hides the sprite but keeps the
  record; `/buddy pet` without a buddy is a harmless info line.
- TUI e2e: sprite + hit rect appear when hatched, disappear when off/unhatched
  or too narrow, survive ASCII/monochrome; click pets and hover uses the
  background tint; sheet is suppressed under open modals/popups.
- Speech tests: failure/turn-end triggers under cooldown; no duplicate quips;
  muted/off silence; nothing added to transcript, session state or usage.

## Open questions

- Species/rarity table naming and count (hrdr-flavored creatures/species vs a
  generic set); whether a rare "shiny" variant is wanted.
- Whether slice 3's provider-generated soul is desired at all, and which model
  it should default to.
- Whether a buddy should be per-install (proposed) or per-repository/profile.
- Whether `/buddy` should have a config key (`buddy = "on"|"off"`) in addition
  to picker commands.
