# 07 — ASCII mode for the whole TUI

Status: **in progress** (requested 2026-12-12). Slice 1 (the two configuration
knobs and their detection) and slice 2 (the buffer glyph pass, the colour-depth
mapping, the `icons`/hudr integration and `force_color_output`) are implemented.
Slice 3 is down to the pty test pin, the startup-notice typo, the trust prompt's
own glyph/colour pass and the backlog cleanup; the [backlog](../backlog.md)
entry stays until those close.

## Goal

Let hrdr run on a terminal that cannot render its glyphs or colours: a Linux
console on a non-UTF-8 locale, a serial console, `TERM=dumb`, a restricted
remote shell. When the terminal cannot take the UI as drawn, hrdr should fall
back to strict-ASCII symbols and the colour depth the terminal actually has —
automatically, with a flag/env/config override for both when detection is wrong.
The Unicode/truecolour default must stay byte-for-byte what it is today.

Two orthogonal knobs, both flat top-level `config.toml` keys (hrdr's UI keys are
flat; `[hudr]` is the only table):

| key          | env               | flag           | values                                 | default |
| ------------ | ----------------- | -------------- | -------------------------------------- | ------- |
| `glyph_mode` | `HRDR_GLYPH_MODE` | `--glyph-mode` | `auto`, `unicode`, `ascii`             | `auto`  |
| `color`      | `HRDR_COLOR`      | `--color`      | `auto`, `always`, `256`, `16`, `never` | `auto`  |

Precedence is the existing one: env > file > default, with a CLI flag applied
after the load (exactly where `--icons` lands today). The two knobs do not
interact: ASCII glyphs on a truecolour terminal is a valid combination, and so
is Unicode glyphs with `color = "256"`. Both knobs decide what the TUI draws;
the headless paths (`hrdr run`, `hrdr models`) keep their own `colour_stderr()`
policy in `apps/hrdr/src/main.rs` and never read `color`.

## Glyph inventory

Every non-ASCII rune hrdr's TUI actually draws, with the 1:1 ASCII replacement.
Replacement is **per cell**, not per string, so each entry below must be exactly
one cell wide as drawn (a wide source rune keeps its two cells; the second is
left as the renderer laid it out). The pass maps this set and the
braille/box/block ranges; any other non-ASCII rune — a Japanese transcript, a
non-ASCII file name — becomes `?`, while ASCII user text is untouched. A
grapheme of several scalars keeps its first scalar when that scalar is ASCII (an
NFD `e` plus its accent is still `e`), and is `?` otherwise.

The file column is where the literal is written, not where it is drawn.

| file (`crates/hrdr-tui/src/`) | runes                   | site                                                                                     | ASCII                                                  |
| ----------------------------- | ----------------------- | ---------------------------------------------------------------------------------------- | ------------------------------------------------------ |
| `ui.rs`                       | `⠹ ⢸ ⣰ ⣤ ⣆ ⡇ ⠏ ⠛`       | braille spinner: `SPINNER` / `SPINNER_PADDED`, used by the loader, todo rows, sub-agents | `\| / - \` cycled by frame index                       |
| `ui.rs`                       | `✓` `✗`                 | tool-result marks, todo rows, thinking summary, sub-agent status                         | `+` / `x`                                              |
| `ui.rs`                       | `○`                     | goal row marker (`○ /goal …`)                                                            | `o`                                                    |
| `ui.rs`                       | `●`                     | agent-switcher active marker                                                             | `o`                                                    |
| `ui.rs`                       | `▾` `▸`                 | expand / collapse markers                                                                | `v` / `>`                                              |
| `ui.rs`                       | `↑` `↓`                 | scrollbar begin/end symbols and key-hint text                                            | `^` / `v`                                              |
| `ui.rs`                       | `→`                     | arrow in command output (`model → …`)                                                    | `>`                                                    |
| `ui.rs`                       | `×`                     | count suffix (`{what} ×{n}`)                                                             | `x`                                                    |
| `ui.rs`                       | `…`                     | truncation ellipsis in `truncate_spans` / `truncate_columns`                             | `~`                                                    |
| `ui.rs`                       | `·`                     | segment and status separators, hint lines                                                | `\|`                                                   |
| `ui.rs`                       | `—`                     | em dash in status and message prose                                                      | `-`                                                    |
| `ui.rs`                       | `⋮`                     | live-panel overlay head                                                                  | `:`                                                    |
| `ui.rs`                       | `▌`                     | search-match caret, API-key input cursor                                                 | `\|`                                                   |
| `ui.rs`                       | `│`                     | scrollbar track and status-column separator                                              | `\|`                                                   |
| `ui.rs`                       | `┃`                     | `BORDER_BAR` — the left bar of block/modal chrome                                        | `\|`                                                   |
| `ui.rs`                       | `█`                     | scrollbar thumb, and the logo/splash art (`apps/hrdr/art.txt`)                           | `#`                                                    |
| `ui.rs`                       | `•`                     | masked API-key bullets                                                                   | `*`                                                    |
| `ui.rs`                       | `🔑` (wide)             | login modal title and key marks                                                          | `*` (first cell; continuation kept)                    |
| `app.rs`                      | `—` `⚠`                 | startup/auth warnings and message prose                                                  | `-` / `!`                                              |
| `app/commands.rs`             | `✓` `⚠` `→` `·` `…` `—` | slash-command output                                                                     | as above                                               |
| `app/session.rs`              | `—`                     | session notices                                                                          | `-`                                                    |
| `trust_prompt.rs`             | `❯` `·` `↑` `↓` `—`     | trust prompt: selected-row marker, hints                                                 | `>` / `\|` / `^` / `v` / `-`, slice 3 (not mapped yet) |
| `app/title.rs`                | `⏳ ❓ ✅ 💤`           | terminal title (an OSC string, never a frame cell)                                       | out of band — see traps                                |
| `hudr_status.rs`              | `🤖`                    | hudr's own sub-agent icon (only when hudr's `icons` is not `ascii`)                      | hudr override, slice 2                                 |

`↳` maps to `>` and not `->`: the replacement must stay one cell wide or every
column after it shifts and the click rects stop lining up, and `>` is what `→`
already maps to, so both right-pointing runes read the same in ASCII.

Runes written outside `hrdr-tui` are in the pass's set too: a tool's own output
text renders into the transcript as-is, and a detached `task`'s log header is
text the agent writes, so those literals — and their mapping — belong to the
crate that writes them.

| file (workspace root)                 | runes | site                                                   | ASCII |
| ------------------------------------- | ----- | ------------------------------------------------------ | ----- |
| `crates/hrdr-agent/src/delegation.rs` | `↳`   | a detached `task`'s log header (`↳ task#N (model): …`) | `>`   |
| `crates/hrdr-agent/src/pane.rs`       | `↳`   | the delegated call's tool result (`↳ delegated to …`)  | `>`   |
| `crates/hrdr-tools/src/tools/todo.rs` | `↳`   | todo evidence echo (`↳ <evidence>`)                    | `>`   |
| `crates/hrdr-app/src/format.rs`       | `≥`   | the cost floor in `/status` and `/cost` (`≥ $1.24 …`)  | `>`   |
| `crates/hrdr-tools/src/tools/goal.rs` | `⏸`   | the goal list's paused mark                            | `\|`  |
| `crates/hrdr-agent/src/config.rs`     | `−`   | a config validation warning in the startup notice      | `-`   |

Those three map to one cell each (`>`, `|`, `-`): the two-cell spellings (`>=`,
`||`) would shift every column after them, which is exactly what the 1:1 rule
above forbids.

The glyph literals stay in the source exactly as they are; the pass rewrites the
cell symbol at draw time. That keeps one mapping table instead of hundreds of
call sites, and it keeps the tests that assert on the Unicode literals honest.

## Colour

### What the theme produces

`Theme` (`crates/hrdr-tui/src/theme.rs`) resolves `ChatPalette` roles to
`ratatui::style::Color::Rgb(r, g, b)` for the user accent, assistant text, dim
chrome, tool names, block backgrounds, borders, success/error marks and the two
status accents. Named `Color::*` values are only fallbacks for an incomplete
theme. So the pass sees mostly `Color::Rgb` foregrounds and backgrounds, plus
`Color::Reset` on the terminal's own background.

### Bypassers (styles the theme did not choose)

- **syntect highlighting** (`ui.rs::highlight_lines`): computes its own RGB
  styles per token from the syntax theme.
- **Splash / logo** (`splash_grid`, `apps/hrdr/art.txt`): `hjkl_splash` supplies
  its own RGB trail colors and the `█` glyph.
- **`ON_TERMINAL_BG`** (`ui.rs::lighten_block_bg`): a fixed RGB used where the
  enclosing background cannot be lightened (`Color::Reset` or a named colour).
- **A custom `statusline_command`**: ANSI parsed by
  `crates/hrdr-tui/src/ansi.rs` into `Color::Rgb` / `Color::Indexed`, modifiers
  included.
- **The embedded hudr bar** (`hudr_status.rs` → `hudr::render`): its own ANSI,
  with its own `icons` and `color` config.

All of these end up in frame cells, so one final pass covers them. The two that
do not are the **terminal title** (an OSC string) and **headless output**
(`hrdr run`, the login wizard in `hrdr-app/src/login.rs`), which are not the
TUI.

### Depth mapping (slice 2)

For each cell, map foreground and background independently, keeping modifiers:

| resolved depth | mapping                                                                                                                              |
| -------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| `TrueColor`    | unchanged (the no-op default)                                                                                                        |
| `Ansi256`      | `Rgb` → `Color::Indexed(hudr::theme::rgb_to_ansi256(r, g, b))`; an existing index is kept                                            |
| `Ansi16`       | nearest xterm base-16 entry of `0..=15`, for an `Rgb` and an existing index alike (the fixed xterm palette maps an index to its RGB) |
| `None`         | `Color::Reset` (terminal default), modifiers kept, so bold/reverse/underline still read                                              |

`Color::Reset` and ratatui's named colours already mean a base ANSI value, so
they pass through as themselves at every depth other than `None`, where they map
to `Color::Reset` too (a named colour is mapped like any other).
`rgb_to_ansi256` is already a dependency of `hrdr-tui` (via `hudr = 0.4.2`,
`default-features = false`) and skips the theme-owned `16..=21` slots; using it
keeps one quantizer rather than a second transcription.

### hudr's own bar at `Ansi16` (slice 2 decision)

hudr has no 16-colour mode: its `ColorMode` is `auto` / `always` / `256` /
`never`, and its resolver falls back to `Ansi256` where hrdr resolves `Ansi16`
(a bare `TERM=xterm`), so the two disagree on the same machine. **hrdr accepts
hudr's own depth at `Ansi16`; it does not pin hudr to `color = "never"` there.**
The bar's ANSI is parsed into cells before it is drawn (`hudr_status::render` →
`ansi::parse_line`), so the final pass is the single authority on what reaches
the terminal: an `Ansi16` frame maps hudr's `Color::Indexed` entries to the
nearest base-16 colour exactly as it maps the theme's `Rgb`, and no 256-colour
escape survives. Pinning `never` would instead leave the status row monochrome
beside a 16-colour frame. The cost accepted is a second quantization for the bar
alone (hudr's RGB → its 256 palette → base 16); `color = "never"` is still
forced when the frame is `None`, where there is no colour to map to.

The pass's `Ansi16` arm therefore has to handle `Color::Indexed` as well as
`Color::Rgb`, and slice 2 has a test for exactly that: a 256 index hudr emitted
renders as an index in `0..=15`, never a cube or grey entry. crossterm still
writes an index that way — `38;5;N`, not the older `30..=37` / `90..=97` form —
so the guarantee is about the palette, not the escape: every `N` is inside the
terminal's own base-16 palette, which the user has already configured to be
readable.

## Detection

Both resolvers are pure functions over an injected environment, like
`colour_wanted` in `apps/hrdr/src/main.rs` — testable without touching the
process environment, and they need no terminal query. ratatui has none, and
crossterm's `available_color_count()` is not one: it reads `COLORTERM` then
`TERM` and never `NO_COLOR` or `WT_SESSION`.

`GlyphMode::resolve_with(self, env) -> Glyphs` — first match wins:

1. explicit `unicode` / `ascii` → that glyph set, environment ignored.
2. `auto` and `TERM=dumb` → ASCII.
3. `auto` and the first **non-empty** of `LC_ALL`, `LC_CTYPE`, `LANG` names a
   codeset after `.` and before `@`, case-insensitively `utf8` / `utf-8` →
   Unicode; any other codeset, or none (`C`, `POSIX`, `en_US`) → ASCII.
4. `auto` and none of the three is set → `TERM=linux` → ASCII, otherwise
   Unicode.

`ColorMode::resolve_with(self, env) -> ColorDepth` — first match wins:

1. explicit `always` → TrueColor, `256` → Ansi256, `16` → Ansi16, `never` → None
   (the environment is ignored; a user asking for colour overrides `NO_COLOR`).
2. `auto` and `NO_COLOR` set and non-empty → None.
3. `auto` and `TERM=dumb` → None.
4. `auto` and `COLORTERM` is `truecolor` / `24bit`, or `WT_SESSION` is
   non-empty, or `TERM` names truecolour (`truecolor`, `24bit`, `-direct`) or a
   known truecolour terminal (`kitty`, `alacritty`, `wezterm`, `ghostty`) →
   TrueColor.
5. `auto` and `TERM` contains `256color` → Ansi256.
6. `auto` otherwise → Ansi16.

## Design

- `crates/hrdr-app/src/display.rs` owns the enums and pure resolvers:
  `GlyphMode { Auto, Unicode, Ascii }` with `from_config` and `resolve_with`;
  the concrete `Glyphs { Unicode, Ascii }`; and
  `ColorMode { Auto, Always, Ansi256, Ansi16, Never }` with the same shape plus
  `ColorDepth { TrueColor, Ansi256, Ansi16, None }`. It has no rendering
  dependency, so both frontends can share it.
- `hrdr-app/src/config.rs` owns the config spellings: `UiConfig::glyph_mode` and
  `UiConfig::color` (stored as `Option<String>` like every other enum-like UI
  knob), the file keys, the `UI_ENV_SETTERS` rows, the `validate()` warnings,
  and the resolved accessors `UiConfig::glyphs()` / `UiConfig::color_depth()`.
  The accessors resolve against the live environment; the pure resolvers are
  what the tests drive.
- `hrdr-agent`'s `FileConfig` declares the two new keys as ignored `toml::Value`
  entries, beside the other UI keys. That is not optional: `deny_unknown_fields`
  refuses a key neither layer knows, and `the_agent_accepts_every_ui_key` pins
  the two lists together.
- Slice 2 puts the pass in `hrdr-tui` (`glyphs.rs`) and calls it as the **last**
  statement of `ui::draw`, after `draw_selection` and the toast render — so the
  selection has already read the real text into the clipboard, and the toasts'
  own runes are mapped too. The default Unicode-plus-TrueColor path returns
  before touching the buffer.
- The `App` keeps the resolved `Glyphs` and `ColorDepth` (fields set in `new`
  and `apply_runtime_config`, like `icon_mode`), so a `/reload` re-resolves.
- `glyph_mode = "ascii"` also forces `icons = ascii`: the icon set is a subset
  of the same decision, and a user who asked for strict ASCII should not have
  Nerd arrows survive through `icons = "nerd"`. An explicit `icons = "unicode"`
  with `glyph_mode = "ascii"` still collapses to ASCII; `glyph_mode = "auto"` on
  a Unicode terminal leaves `icons` alone. The embedded hudr bar gets
  `icons = "ascii"` through `hudr_overrides` — into the user's `[hudr]` table
  when there is one, and as a table of its own when there is not, since hudr is
  the default renderer and its defaults are Nerd-Font icons — unless the user's
  hudr config (the file or the `[hudr]` table) already resolved the icons to
  `none`, which is left off — and `color = "never"` when the resolved depth is
  `None`, so its own config cannot re-introduce glyphs or colour the pass would
  have to strip. At `Ansi16` hudr keeps its own depth and the pass maps its
  cells — see
  [hudr's own bar at `Ansi16`](#hudrs-own-bar-at-ansi16-slice-2-decision).

## Slices

### Slice 1 — configuration and detection (done)

`display.rs`, the `UiConfig` fields/keys/env rows/validation/accessors, the
`--glyph-mode` and `--color` flags, and the detection matrix tests.

Done when:

- every detection rule above has a test on the pure resolver, including the
  precedence between `LC_ALL`, `LC_CTYPE` and `LANG`, `NO_COLOR` beating
  everything in `auto` and explicit modes beating `NO_COLOR`, and the
  `TERM=linux` fallback;
- the file key and the `HRDR_*` env var set both knobs, and an unknown value
  warns naming the valid options while the app still starts;
- `hrdr --glyph-mode ascii --color 256` reaches `UiConfig` exactly where
  `--icons` does;
- the full gate is green.

### Slice 2 — the glyph and colour pass (done)

`crates/hrdr-tui/src/glyphs.rs` owns the cell-symbol mapping, the `Ansi256` /
`Ansi16` / `None` style mapping and `quantize16`; the pass runs as the last
statement of `ui::draw`, after `draw_selection` and the toast render. The `App`
holds the resolved `Glyphs` and `ColorDepth` (set in `new`, re-resolved in
`apply_runtime_config`), `glyph_mode = "ascii"` forces `icons = "ascii"` after
`icons` resolves, and `lib.rs::apply_color_policy` sets crossterm's colour gate
from the resolved depth before the first draw.

Done when:

- with `glyph_mode = "ascii"`, no rune from the inventory table is left in a
  rendered frame — including the ones a tool's own text puts there, `↳` — while
  ASCII user text is unchanged;
- the frame's geometry is identical to the Unicode frame: every row keeps its
  drawn width, a `↳` keeps its own cell, and the row carrying the wide rune is
  the only one that loses a column (its two cells become one glyph) — so hit
  rects and the mouse selection still line up;
- the default Unicode mode produces a byte-identical frame (a buffer comparison
  in a test);
- a truecolour theme renders as `Color::Indexed` at 256 and at 16 and `Reset` at
  `never`, with modifiers preserved — asserted on a hand-built buffer that holds
  the theme's `Rgb` and hudr's `Indexed` cells; the same assertions on a
  rendered frame are slice 3's;
- `color = "always"` sets crossterm's gate before the first draw, so an explicit
  request beats the memoised `NO_COLOR`;
- a reload that resolves a different glyph set or depth re-applies the gate and
  raises the run loop's repaint flag, which the loop takes once and only when a
  decision actually changed; that the taken flag clears the terminal before its
  next frame is slice 3's;
- the splash/logo and the syntect code block are mapped too (they draw cells);
- `README.md` documents the two keys where it already documents `icons` — the
  **A Nerd Font** row of "Recommended companion tools" (`icons = unicode` /
  `ascii`, config / `--icons` / `$HRDR_ICONS`) and the `Theme` section — and
  `CHANGELOG.md` gets its `[Unreleased]` entry, because this is the slice where
  the knobs start changing what is drawn (slice 1 only stores them);
- the full gate is green.

**Decisions changed in this slice.**

- **An unmapped non-ASCII rune becomes `?`.** The pass maps the inventory 1:1,
  the braille/box/block ranges, and — for a grapheme of several scalars — its
  first scalar when that is ASCII; everything else non-ASCII falls back to a
  single `?`. This supersedes the earlier "only map known runes" trap: without
  the fallback, hudr's Nerd icons and any rune the inventory missed reach a
  terminal that cannot render them. The cost is accepted — a non-ASCII
  transcript or file name renders as `?` while ASCII mode is on, and the
  clipboard still receives the real text because the pass runs after
  `draw_selection`.
- **An auto-detected ASCII decision forces the icon set too.** The plan's
  earlier wording forced `icons = "ascii"` only for an explicit
  `glyph_mode = "ascii"`; the resolved `Glyphs` now decides, so a `TERM=dumb` or
  non-UTF-8 locale does not leave Nerd icons behind for the `?` fallback to eat.
  A `glyph_mode = "auto"` on a Unicode terminal still leaves `icons` alone.
- **The hudr overrides go into the user's `[hudr]` table, or one of their own.**
  `icons = "ascii"` and `color = "never"` are inserted into the table the user
  already configured, with every other key carried through; with no table, one
  is synthesised for exactly those keys, because hudr is the default renderer
  and its defaults are Nerd-Font icons the `?` fallback would otherwise eat.
  Nothing is fabricated when the frame decides neither key, and a `[hudr]` value
  that is not a table is passed through for hudr to reject and report. A user
  whose hudr config — the file or the `[hudr]` table — already resolved the
  icons to `none` keeps them off: the pin is dropped rather than switching
  glyphs back on that the user turned off.
- **The trust prompt is not covered.** It draws through its own `Terminal` in
  `trust_prompt.rs`, not through `ui::draw`, so the one sanitize call does not
  reach it. Its `❯`/`↑`/`↓`/`·`/logo stay Unicode in ASCII mode until that
  screen gets the same pass. Colour is the same gap: the prompt paints the
  theme's `Rgb` directly, and `apply_color_policy` runs inside `hrdr_tui::run`,
  which the prompt has already finished with — so `color = "never"` leaves the
  prompt in truecolour too. Slice 3 gives it both.
- **A change of glyph set or depth repaints the whole screen.** ratatui's diff
  only follows what the widgets changed, and a substitution is not a widget
  change: switching to ASCII mid-session would leave the trailing cell of a wide
  rune on screen. `apply_runtime_config` sets a repaint flag and the run loop
  clears the terminal before its next frame.

### Slice 3 — remaining integrations

Done when:

- `apps/hrdr/tests/trust_pty.rs` pins `HRDR_COLOR=always` in its child
  environment (its assertions look for truecolour parameters) and still passes;
- a display flag's typo reaches the TUI's startup notice, not only the headless
  stderr notice the flags currently join (see [Traps](#traps));
- the trust prompt gets the same glyph/colour pass as `ui::draw`;
- the colour mapping is asserted on a rendered frame, not only a hand-built
  buffer: a truecolour frame at `256` and at `16`, `Reset` at `never`, modifiers
  surviving in every case, and a hudr cell hudr emitted as a 256
  `Color::Indexed` rendering as an index inside `0..=15`;
- a frame rendered after a reload carries no cell from the one before it — the
  taken repaint flag is shown to reach the terminal, not only the `App`;
- the backlog entry for this feature is deleted;
- the full gate is green.

## Tests

- **Detection matrix (slice 1, done).** Table-driven `resolve_with` tests for
  both modes: every explicit value; `TERM=dumb`; `UTF-8` / `utf8` / `utf-8`;
  `ISO-8859-1`, `C`, `POSIX`; `LC_ALL` > `LC_CTYPE` > `LANG`; empty values
  skipped; no locale at all with `TERM=linux`; `NO_COLOR` empty vs non-empty;
  `COLORTERM` `truecolor` / `24BIT` / other; `WT_SESSION`; each truecolour
  `TERM`; `256color`; bare `xterm`; explicit modes against a hostile
  environment.
- **Config parsing (slice 1, done).** File keys and `HRDR_GLYPH_MODE` /
  `HRDR_COLOR` through the real load path, with the existing `ENV_LOCK` /
  `RestoreEnv` pattern; unset stays `None`; unknown values warn naming the valid
  options; explicit accessors ignore `NO_COLOR` / `TERM=dumb`.
- **Rendered frame (slice 2).** Build a frame in a `TestBackend` that exercises
  the whole inventory — the chrome, a delegated-call tool result
  (`↳ delegated to …`), a todo evidence echo (`↳ <evidence>`) and a wide rune —
  map it, and assert that **no rune from the inventory table survives anywhere**
  in the mapped frame's symbols (the scan names every rune, `↳` included), that
  the Unicode frame is unchanged, and that every row keeps its column count —
  the wide rune's row excepted, where its two cells become one glyph and the
  continuation cell stays as it was laid out.
- **Colour mapping (slice 2).** Known-value tests for the quantizer: a pure
  white → base-16 white, a pure red → red, a dark red → base red, the grayscale
  ramp's first entry → black, `Color::Reset` preserved, a named colour passed
  through, and an existing `Color::Indexed` mapped to the nearest base-16 entry
  (the hudr case). The theme-owned `16..=21` slots are hudr's own guarantee,
  tested in `hudr` (`rgb_to_ansi256_never_returns_base16_reserved_indices`), not
  in this tree.
- **Integration (slice 3).** The pty test above; plus a config-file test that a
  full ASCII/never config produces no escape-sequence colour beyond modifiers.

## Traps

- **`NO_COLOR` already runs deep.** crossterm's `Colored` display refuses to
  emit colour when it is set, so an explicit `always` needs
  `crossterm::style::force_color_output(true)` before the first draw. It is
  process-global and memoised, so it is set at startup and re-applied on a
  reload, never per frame.
- **`force_color_output` is called for every mode, with the resolved depth.**
  That is not a non-tty override: crossterm's gate reads only `NO_COLOR` and
  never `isatty`, so hrdr already painted colour down a pipe under `auto`, and
  the call changes nothing there — it makes an explicit `color` win over a set
  `NO_COLOR`, and `ColorDepth::None` passes `false` to close the gate.
- **The pty test asserts truecolour parameters** (`38;2;R;G;B`). Once the depth
  pass exists, that test would fail on a runner whose `TERM` is
  `xterm-256color`; its child environment must pin `HRDR_COLOR=always`.
- **The clipboard reads the buffer.** The pass must come after `draw_selection`;
  running it first would copy `+` where the user selected `✓`.
- **Wide runes.** `🔑` and any emoji in user content occupy two cells (the
  symbol on the first, a continuation cell after). Replace the first cell's
  symbol only; never insert/delete cells, or the layout and click rects shift.
- **`NO_COLOR` and config precedence.** Per no-color.org, a user-level config or
  flag overrides `NO_COLOR`, so `color = "always"` must win over a set
  `NO_COLOR` — the explicit arms of `resolve_with` do.
- **The inventory maps 1:1; the fallback is `?`.** The pass maps the table and
  the braille/box/block ranges, and any other non-ASCII rune becomes `?` —
  except a multi-scalar grapheme whose first scalar is ASCII, which keeps that
  base (see [slice 2's decisions](#slice-2--the-glyph-and-colour-pass-done)).
  That does replace a Japanese reply's glyphs on screen while ASCII mode is on;
  the clipboard keeps the real text, and a history of the trade-off is in the
  decisions above.
- **`TERM=linux` is ASCII only when the locale says nothing.** A UTF-8 console
  with `TERM=linux` renders the Unicode set fine; the fallback is last, not
  first.
- **`icons = "auto"` is not a valid `hjkl-icons` mode** (`from_config` returns
  `None`). The existing code treats `None` as Nerd; the glyph override must
  happen after that resolution.
- **Platform-gated code is not compiled locally.** The Windows console path
  (`crossterm` attribute fallback) is CI-only; keep the new logic platform-free
  and say so.
- **A custom status line or hudr bar that emits ANSI is still covered** because
  the parser turns it into cells — but only if the pass runs on the final
  buffer. The terminal title (OSC) and headless output are not.
- **The TUI's startup notice cannot see a flag's typo.** `apply_ui_flags`
  validates the display flags and joins the warnings to `config_warnings`, which
  only the headless / models paths print to stderr; the TUI instead shows
  `hrdr_app::startup_config_warning()`, which re-loads the file and the
  environment and knows nothing about flags. So `hrdr --glyph-mode ansii` in the
  TUI starts silently while `hrdr --glyph-mode ansii run hi` warns. The fix is
  plumbing, not detection: pass the flag-applied `UiConfig` (or the composed
  warnings) into `startup_config_warning`/`hrdr_tui::run` rather than re-loading
  there. Slice 1 leaves this as it is; the [backlog](../backlog.md) holds it.

## Verification

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo build --locked -p hrdr
cargo nextest run --workspace --all-features --locked --no-fail-fast
```

Plus, for slice 1, the `hrdr` binary accepting `--glyph-mode` and `--color` and
warning on an unknown value; for slice 3, the pty test under a pty-capable
runner. The `apps/hrdr` binary's own `--help` is the place to confirm the flag
text.
