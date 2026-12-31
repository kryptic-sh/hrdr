# `/buddy` companion

Status: **parked** — the owner's go/no-go is in the backlog
([buddy-companion](../backlog/buddy-companion.md)); not started, no slices
implemented.

A small local terminal companion that sits beside the message box, hatched
through `/buddy`, petted by clicking, and given occasional local remarks. It
ships with **three built-in buddy defaults** and lets users (and hrdr's model
through agent tools) create new buddy files in hrdr's config directory — each
with its own personality and ASCII art. It never enters conversation history,
never counts toward provider usage, and sends nothing off the machine.

## Goal

Give hrdr an optional mascot with the shape of Claude Code's `/buddy` feature —
hatch/select in a picker, persists across sessions, click to pet, occasional
comments — while keeping hrdr's principles: local-only by default, no transcript
excerpts sent anywhere, no extra model calls per turn, and no effect on the
agent's context or token use.

Buddies are selectable definitions, not one account-bound pet: three curated
defaults ship in hrdr, and users can add buddy files under
`$XDG_CONFIG_HOME/hrdr/buddies/` by hand or through agent tools that take a
name, personality and ASCII art. A buddy may render at up to 100% of the
transcript area's width and 100% of its height, so a large buddy plus the input
box can occupy the whole TUI.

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
  via `hrdr_llm::write_atomic` / `hrdr_agent::write_atomic`. Config-dir content
  (`config.toml`, `auth.json`) lives under `hjkl_xdg::config_dir("hrdr")`. The
  test harness (`hrdr-test-support`) redirects `HOME`/XDG roots before any test
  runs.
- **Drawing and mouse:** `ui::draw` lays out transcript, live panel, input and
  status-bar chunks; `draw_input` owns the input pane and publishes
  `App::input_rect`. Hit rects live on `App` (`input_rect`, `row_hits`,
  `background_button`, …) and resolve through `App::hovered_rect` and
  `App::on_mouse`; `draw_hover` → `paint_hover` shifts the hovered rect's
  background (`theme::hover_colors`) instead of underlining it.
  `glyphs::sanitize` runs after drawing and converts colour depth/ASCII mode.
- **Session events:** the main agent's `AgentEvent`s reach `App::apply_event`
  through `TurnMsg::Event`; an idle/timed ticker in `tui.rs` redrives the loop
  for animations and debounced work. `App` already knows when a turn is running,
  when the model selector/modal is open, and the active theme/width.
- **Agent tools:** `hrdr-agent` registers tools on an agent in
  `agent_impl/construction.rs` (e.g. `models`, delegation tools, memory, ask)
  and exposes pure formatting helpers in `hrdr-app`. Tool output is returned to
  the model as a string; writing tools live in `hrdr-tools` / `hrdr-agent` and
  must confine paths.
- **Local dependencies:** `hrdr-agent` already depends on `sha2` and `rand`
  (workspace crates); hrdr has no account identity and is multi-provider/local,
  so buddy definitions are local files/constants rather than account-derived.

## Design

- **Buddy definition (`BuddyDef`).** Put the pure model in
  `crates/hrdr-agent/src/buddy.rs` (re-exported from the crate root):
  - `name`, `personality` (one-line description/tone), `frames`: one or more
    ASCII-art frames (bounded dimensions, printable ASCII/geometric-width cells,
    no ANSI/control sequences), optional `quips`/stat hints.
  - The three **built-in defaults** are packaged immutable definitions shipped
    with hrdr (distinct species/characters, personalities and ASCII art); always
    present in the picker and never edited on disk by tools.
  - **Buddy files** live under `$XDG_CONFIG_HOME/hrdr/buddies/<slug>.toml` (or
    `.json`; choose one schema and document it). Loading validates name length,
    slug/path, frame count/size, printable glyphs and bounded bytes. Invalid
    files are skipped with a notice, not fatal. Users can create/edit/delete
    files by hand; changes appear on the next picker open/reload.
  - Active selection is stored in `buddy.json` under the data dir as a reference
    (`builtin:<id>` or `file:<slug>`) plus local mutable state (`enabled`,
    `muted`, optional seed). Missing/deleted active file falls back with a clear
    notice; default selection is the first built-in.
  - Deterministic traits/stats (`debugging`, `patience`, `chaos`, `wisdom`,
    `snark`) are derived from the buddy id/slug + local seed when a definition
    does not specify them; authored personality/art/quips always win over
    generated values. Hatching/selection is persistent and explicit.
- **Commands.** Register `/buddy` in both command tables and handle it in the
  TUI (shared text formatting can live in `hrdr-app` for headless status):
  - bare `/buddy` opens the buddy picker listing the three built-ins, every
    config-dir buddy file, and "no buddy" (plus the current buddy); Enter/click
    hatches/activates the highlighted buddy. `no buddy` turns the sprite off
    without deleting definitions.
  - `/buddy pet` triggers the pet reaction;
  - `/buddy card` opens a notice popup with the ASCII sprite, name, personality
    and stats;
  - `/buddy mute` / `/buddy unmute` silence or restore speech bubbles;
  - `/buddy off` / `/buddy on` hide or show without losing the selection. Buddy
    commands are local state changes and may run while a turn is active.
- **Agent tools for creating buddies on demand.** Register tools on hrdr's model
  so users can ask hrdr to make a buddy (e.g. "create a buddy called Mochi, a
  sleepy tea-drinking cat"):
  - `buddy_list`: returns built-in defaults and config-dir buddy files (name,
    id/path, personality summary) so the model can pick a target.
  - `buddy_create`: takes `name`, `personality`, and ASCII-art `frames` (plus
    optional quips/description), validates them with the same validator as disk
    loading, and atomically writes a new buddy file inside
    `$XDG_CONFIG_HOME/hrdr/buddies/` (slug derived from name; refuse path
    traversal/overwrite unless explicitly allowed). Returns the created file
    path/id. The tool never reads/writes outside the buddies directory and never
    executes content; the model supplies personality and art in the tool
    arguments, so no extra LLM call or network is made by the tool itself.
  - Tools are available to the main agent (and allowed write-capable sub-agents
    unless restricted by profile/sandbox); read-only/jailed agents do not get
    the write tool. Newly created buddy files are listed by `/buddy` on next
    open and can be hatched immediately.
- **Placement, sizing and interaction.** The buddy renders in the transcript
  area / beside the input, and its frame may be up to **100% of the transcript
  width and 100% of the transcript window height** — a large buddy can take the
  entire transcript area so the TUI is just the buddy plus the input box (and
  status row). Compute a buddy viewport from the active frame and available
  transcript area: clamp to that area (never overflow), let the buddy claim up
  to the full width/height, and give the remaining space to the transcript (a
  full-size buddy leaves the transcript zero rows). The input pane/editor and
  its minimum height, status bar, and `input_rect` remain intact and usable.
  Publish a `buddy_rect` hit rect matching the rendered cells; clicking pets it
  (short hearts/sparkle animation). Hover uses the clickable-target hover
  treatment (background tint, per the backlog item — no underline). Hide the
  sprite and its hit rect while an overlay modal owns the keyboard or when the
  layout has no room; reflow cleanly on resize. Frames are ASCII/geometric-width
  cells that survive `glyphs::sanitize` in ASCII and monochrome modes.
- **Speech (local, no model call).** A small quip engine reacts to already
  emitted events — a failed `ToolEnd`, a long-running tool, `TurnDone`,
  compaction, a finished sub-agent, idle time — using the buddy's own
  personality/quips and stat weighting. Speech is sampled with a cooldown and
  occasional breaks, respects `muted`/`off`, is rendered as a short bubble near
  the sprite, and is **never** pushed to the transcript, a session file, the
  agent's message queue or the usage ledger.
- **Privacy and cost.** Default path makes zero network requests and sends no
  transcript, tool output, folder name or commit titles. Buddy creation is a
  local file write from model-supplied tool arguments; there is no automatic
  provider call per turn.

## Slice 1 — core definitions, three defaults, file loader, picker and sprite

- Add `crates/hrdr-agent/src/buddy.rs` with `BuddyDef`, validation, built-in
  default definitions (three curated buddies with names, personalities and ASCII
  art), config-dir buddy file load/save, active-state path/load/save and
  deterministic stats fallback; unit tests for validation, determinism,
  corrupt/missing files and state round-trip.
- Add buddy choices/haystack/labels in `hrdr-app` (like login/theme choice
  types), register `/buddy` in `SLASH_COMMANDS` and `HELP_GROUPS`, and add the
  TUI `buddy_selector` plus key handling for hatch/select/no-buddy and
  `/buddy pet|card|mute|unmute|off|on`.
- Load state at TUI startup; lay out the selected buddy's static frame in the
  transcript/buddy viewport (up to 100% of transcript width and height, leaving
  the input pane and status bar intact); publish `buddy_rect` and click-to-pet
  state; hide under modal overlays and when the layout has no room.
- Changelog entry and e2e coverage for picker listing built-ins + files,
  hatch/turn-off, persistence across restart, sprite presence/absence, sizing
  from small up to full transcript width/height (including the whole TUI as
  buddy + input box), reflow on resize, hover/click rect, and ASCII/monochrome
  rendering.

## Slice 2 — agent tools to create buddy files on demand

- Register `buddy_list` and `buddy_create` tools on the main agent (and
  write-capable sub-agents subject to profile/sandbox rules; never read-only or
  jailed agents): validate name/personality/frames, derive a safe slug under
  `$XDG_CONFIG_HOME/hrdr/buddies/`, write atomically with no path traversal or
  overwrite without explicit permission, return the new id/path; never touch
  other config files.
- Make `/buddy` picker load newly created files when next opened and surface
  invalid-file notices; test tool → file → picker → hatch → render round trip.
- Tool tests: good buddy with personality + multi-frame ASCII art written and
  listed; reject path traversal/unsafe slugs, oversize frames, control/escape
  characters, invalid names, excessive frames; overwrite policy; read-only
  agents do not receive the create tool; user-edited files load.

## Slice 3 — living companion: animation, speech and card polish

- Idle animation frames driven by the existing ticker without waking an idle
  session unnecessarily; pet animation and temporary speech-bubble lifetime.
- Quip engine wired to `App::apply_event` / `TurnMsg` events with cooldown,
  breaks, mute/off gating and buddy-definition/stat weighting; never recorded in
  transcript/session/history.
- `/buddy card` popup shows sprite, name, personality, stats and a current
  mood/state line; suppress speech where it would collide with popups or the
  completion window.
- Deterministic tests inject turn/event counts (no sleeps) for cooldown, sample
  selection, muted/off and non-persistence of speech.

## Slice 4 — optional polish / decisions

- Optional opt-in provider-generated personality/art for `buddy_create` is
  unnecessary: the model already supplies args. If a user wants one-click
  generation, that remains an explicit future option, never automatic.
- Decide whether `buddy_create` can update an existing buddy (explicit
  overwrite/update flag) or only create new files.

## Traps

- **Do not render the buddy as a transcript entry.** It must not persist to the
  session file, pollute `/export` or selection/copy, or acquire a tool-group
  hover hit rect; keep it a chrome element with its own rect in the input area.
- **Never send speech through the agent.** A quip is not a `Steer`, `Envelope`
  or history message and must not cost tokens or alter the model's context.
- **The buddy viewport can consume the whole transcript.** It may claim up to
  100% of transcript width and height, leaving the input pane/status row intact
  (and transcript zero rows at full size); clamp to available space, reflow on
  resize, keep `input_rect`/selection/copy accurate, and never overflow into the
  input or status bar. Frame validation must allow large ASCII art (bounded by
  cells/bytes, not a tiny fixed size).
- **ASCII and monochrome passes run after draw.** Validate buddy frames as
  bounded printable ASCII/geometric-width cells, strip/reject ANSI/control
  characters, and test through `glyphs::sanitize`; do not rely on wide emoji.
- **Buddy files are data, not code.** The loader must bound file count/size and
  frame dimensions, reject invalid slugs/path traversal, and never execute file
  content. Tools write only inside the config-dir `buddies/` directory; errors
  leave no partial file.
- **Modal precedence.** The buddy picker follows the same input-loop ordering as
  `model_selector`/`theme_selector`; Esc closes without changing state and other
  modals must not receive stray keys.
- **Deterministic state, deterministic tests.** Stats fallback is derived from
  id/slug + local seed; authored fields win; state writes are atomic and
  sandbox-safe; quips and animations use injected turn/clock values rather than
  real sleeps.
- **No account identity.** There is no hrdr account/Pro tier to derive traits
  from; ship the three defaults and keep everything local/opt-in.

## Tests

- Pure `buddy` tests: the three built-ins load with valid personalities/art;
  same id+seed → identical fallback traits/stat bounds; buddy-file schema
  round-trip and forward-compatible unknown fields; missing/corrupt/invalid
  config-dir files are skipped with notices; active-state refs resolve or fall
  back cleanly; hatch/switch/off/on/mute transitions persist.
- Command/picker tests: `/buddy` opens the picker listing three built-ins, user
  files and "no buddy"; Enter hatches/activates; reopening shows current and
  selection; `/buddy pet` without a buddy is a harmless info line.
- Tool tests: `buddy_create` writes a valid TOML/JSON buddy with model-supplied
  personality + ASCII art into the config dir and returns its id; `buddy_list`
  lists built-ins + created files; reject unsafe names/slugs/paths, control
  characters, oversize/malformed frames and write errors; read-only/jailed
  agents lack the create tool; the new file appears in `/buddy` and renders.
- TUI e2e: sprite + hit rect appear when active/enabled, disappear when
  off/unhatched or the layout has no room, survive ASCII/monochrome; sizing up
  to full transcript width/height (buddy + input box only) and reflow on resize;
  click pets and hover uses the background tint; sheet is suppressed under open
  modals/popups.
- Speech tests: failure/turn-end triggers under cooldown; no duplicate quips;
  muted/off silence; nothing added to transcript, session state or usage.

## Open questions

- File format for buddy files (TOML vs JSON), final location
  (`$XDG_CONFIG_HOME/hrdr/buddies/<slug>.toml`) and the exact schema keys for
  frames/quips/stats.
- Exact trio of built-in default buddies (names, personalities, ASCII art).
- Overwrite/update policy for `buddy_create` (create-only vs explicit update).
- Whether users can freely switch active buddy in `/buddy` (proposed yes: picker
  selects among built-ins/files/no buddy).
- Whether write-capable sub-agents should get `buddy_create` or only the main
  agent should.
- Whether `/buddy` should have a config key (`buddy = "on"|"off"`) in addition
  to picker commands.
