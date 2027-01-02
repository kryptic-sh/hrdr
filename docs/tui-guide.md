# TUI guide

TUI input, keybindings, slash commands, themes, and terminals.

In the TUI, type a message and press `Enter` to send. While a turn runs, a
spinner row says what it is doing: `waiting for <model>…` before the reply
starts, `thinking…` while the model's thoughts stream, `writing…` while its
reply does, and `running "run the session tests"` / `editing src/lib.rs` while a
tool runs (several tools show how many run and, when the transcript holds the
open call, name the newest). The time since the turn began follows, then
`Esc Esc to stop` on the main pane (one row at any width: the hint drops first,
then the description shortens along the phase's own ladder — one mapped tool
call to the kind of work and `running a tool` (an unmapped one straight to
`running a tool`), several to `running 2 tools` and `running tools`, waiting to
`waiting…` — and last the row is cut at its tail). It is a row below the last
message, above the queued prompts and the todo and agent panels; it scrolls away
with them. `@` completes sub-agent names (routing the message to that agent) and
file paths (attaching the file — an image or PDF is sent as the file itself,
decided by its leading bytes rather than its extension, and `Ctrl+]` attaches
one straight off the clipboard), typing `/` opens a slash-command menu, `:`
invokes a custom command, and `!` runs a shell command in the background
(`!git status` — it returns at once and streams into the background panel and
the status-bar count; when it finishes, the command and its output stand in the
transcript and go to the model with your next message, without a turn of their
own; `/new` and `/resume` stop one still running; your `!` commands skip hrdr's
shell guardrails). All share one popup: at most five rows (scroll for more),
anchored above the token being completed. After a command name + space the popup
completes the **argument** too — enum values (`/thinking on`, `/verbose on`),
theme names, session ids for `/resume`, and a command's declared `args:` values.

The input box's top padding row is a status line for the box: the attachments,
stashed drafts (`Ctrl+S` and `Ctrl+C`) and the history position (`Up`/`Down`)
sit on its left joined with `·`, and the session's name is right-aligned on the
same row. A narrow pane shortens the name with `…` to the room the bits leave it
— the name gives way first, and the bits clip at the band's edge only when they
alone overflow — and an unnamed session leaves the right side empty.

A full-page modal — a picker (`/model`, `/resume`, `/theme`, `/effort`,
`/commands`, `/login`), a notice popup (`/help`, `/usage`, `/status`,
`/background`, `/errors`, the full diff), or an `ask` question — hides the input
box and captures every key, paste and click while it is open; `Esc` or its `[X]`
closes it and the input box returns with your draft. The status bar stays below
the page, and under a notice popup its `bg N` count is still clickable.

## Agent list

Once a sub-agent is delegated, the panel below the last message lists the
session's agents. The main agent is pinned first; below it the sub-agents are
grouped by type — the profile each runs as, or `subagent` when its `task` call
named none — with no header rows, since every row prints its type beside its
name (`kind · title`). Each group sits where its oldest listed agent spawned, so
a row stays the same click target as other agents start and finish; a type seen
for the first time joins at the bottom. A group can drop lower only when its
oldest listed agent's row drops out while a later agent of that type is still
listed (a released finished sub-agent) — it then drops to the next-oldest listed
agent of its type, and the groups below it move up. Inside a group, running and
idle agents come before finished (`✓`) ones, in spawn order. Clicking a row
switches the view to that agent.

The panel, the todo list above it and the background-command panel below the
message each draw a page of at most five rows, so a long list never takes more
of the screen than a short one. A list that fits shows every row as it is; a
longer one puts its first row on a header naming the panel and the rows it is
showing (`agents 3–6 of 12`, `todo 1–4 of 7`, `background 4–7 of 7`). The wheel
over a panel scrolls that panel a row a notch and leaves the transcript where it
was. Until you scroll one, it follows its own active row: the agent on screen,
the task in progress, or the newest running command.

## Keybindings

| Key                       | Action                                                                                                                                                                                                                                                                                                                                |
| ------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Enter`                   | Send; **while a reply runs, queues it** (delivered with the next tool result, else sent as its own turn)                                                                                                                                                                                                                              |
| `Ctrl+Enter`              | **Send now**: submit what is typed, then deliver the whole queue at once by interrupting the reply in flight. A long `shell`/MCP call keeps running in the background; a fast tool call is waited out first. No-op with nothing queued, or while compacting. Without modifier reporting from the terminal it arrives as plain `Enter` |
| `Alt+Enter` / `\`+`Enter` | Insert a newline (`Shift+Enter` too, where supported)                                                                                                                                                                                                                                                                                 |
| `Up` / `Down`             | Recall previous inputs (single-line); drive the `/` menu                                                                                                                                                                                                                                                                              |
| `@name` / `@path`         | Mention a sub-agent (routes to it), attach a file (an image or PDF goes as the file, not its bytes), or attach a directory's listing                                                                                                                                                                                                  |
| `Ctrl+G`                  | Edit the input in `$EDITOR` / `$VISUAL`                                                                                                                                                                                                                                                                                               |
| `PageUp/Down`, mouse      | Scroll the transcript — wheel, or click/drag a scrollbar position; `End` follows the newest output. Scrolled up, an excerpt on the transcript's top row names the last user message above the viewport; clicking it jumps back to that message. The wheel over a live panel (todo, agents, background) scrolls that panel instead     |
| `Shift+Up` / `Shift+Down` | Jump between user messages: `Shift+Up` to the newest prompt that starts above the viewport (at the bottom, the last prompt, or the newest one still hidden above it), `Shift+Down` to the next prompt, or back to following the newest output past the last one                                                                       |
| Drag in the transcript    | Select text; releasing copies it to the clipboard (a toast confirms)                                                                                                                                                                                                                                                                  |
| `Ctrl+]`                  | Paste the clipboard: text into the input, image or PDF bytes as an attachment, a copied file (`text/uri-list`) read from disk and attached                                                                                                                                                                                            |
| `Ctrl+L`                  | Clear + repaint the screen                                                                                                                                                                                                                                                                                                            |
| `Ctrl+S`                  | Stash the input (a stack); on an empty input, pop the newest stash back                                                                                                                                                                                                                                                               |
| `Ctrl+C`                  | Stash a non-empty input (the same stack as `Ctrl+S`); on an empty one, interrupt the running turn or `!command`, or let go of a failed turn that waits                                                                                                                                                                                |
| `Esc` twice               | Interrupt the running turn or `!command`, or let go of a failed turn that waits                                                                                                                                                                                                                                                       |
| `Ctrl+C` twice            | Quit when idle with an empty input; `Ctrl+Q` quits at once                                                                                                                                                                                                                                                                            |

Pass `--vim` (or set `vim = true` in the config file) for an
[hjkl](https://github.com/kryptic-sh/hjkl) vim editor in the input pane instead
of the default plain input. It starts in Normal mode, and:

- `Enter` in Normal mode sends; in Insert mode it is a newline. While a command
  is half-typed — a `/` or `?` search, an operator such as `d`, a count —
  `Enter` and `Esc` go to vim, and `Esc` interrupts a running turn only from
  idle Normal mode.
- The completion popup is open in Insert mode only, with the cursor in the word
  or argument that it completes. `Tab` accepts a row, and so does `Enter` until
  the name or value is complete; then it is a newline again, and `Esc`, `Enter`
  sends. An `@` mention takes one `Enter` also when it is complete.
- `/` and `?` search the draft, with the prompt on the box's bottom row and its
  matches lit while it is open.
- Long lines wrap; the box grows to fit.
- `u` undoes a history recall, a stash pop or an accepted completion row,
  bringing back what was typed.
- Every yank and delete goes to the OS clipboard; a failed write raises a toast.
- hrdr keeps some keys in every mode: `Up`/`Down` (history, or the selection
  while the completion popup is open), `Shift+Up`/`Shift+Down` (the user-message
  jumps), `Ctrl+C`, `Ctrl+S`, `Ctrl+Enter` (send now, in Insert too), `Ctrl+G`,
  `Ctrl+L`, `Ctrl+Q` and `Ctrl+]` as in the table above. `Ctrl+U`/`Ctrl+D`
  scroll the transcript from idle Normal mode.
- There is no `:` command line. hrdr's `/name` and `:name` commands are typed as
  text, in Insert mode.

## Slash commands

Type `/` to see the menu (fuzzy-matched, `Tab` to accept). Highlights:

- **Session** — `/new [name]` (aliases `/clear`, `/reset`), `/resume` (aliases
  `/continue`, `/sessions`, `/load`; a fuzzy-searchable picker of saved
  sessions, newest first — or `/resume <id|name>` directly), `/rename`,
  `/compact` (alias `/summarize`), `/status` (alias `/info`),
  `/remote-control [on|off|status]`, `/find <text>` (alias `/search`;
  `/find clear` drops the search), `/next` and `/prev` (alias `/previous`)
- **Model** — `/model` (picker: switches model _and_ provider, includes the
  keyless `local` endpoint), `/mode` (list or switch ACP session mode),
  `/acp <command>` (forward a slash command to the active ACP provider),
  `/login` (modal: pick a provider from a fuzzy list, then enter the API key in
  a masked field — OAuth and keyless providers finish straight from the list;
  "Continue with ChatGPT" signs in to a ChatGPT plan), `/logout` (sign the
  active ChatGPT account out), `/temp` (alias `/temperature`), `/effort`
  (picker: the reasoning levels the current model actually accepts — per the
  models.dev catalog — highest first, "Default" on top to clear the override;
  sent as `reasoning_effort` to OpenAI-style reasoning models, or a `thinking`
  budget on the native Anthropic backend)
- **Files & context** — `/init` (write `AGENTS.md`), `/grill-me [topic]`
  (interview on a plan or design), `/goal` (bare shows the goal; `/goal <text>`
  sets it to the text and tells the agent; `pause`, `resume` or `clear`),
  `/cwd [path]` (alias `/cd`; show or change working directory), `/tools`,
  `/verbose` (on|off; bare toggles — adds the per-turn statistics rows and the
  expanded tool results; with it on, those rows show while the model works and
  the one-row working line during tools), `/thinking` (show or fold model
  reasoning blocks; on|off; bare toggles), `/paste` (paste clipboard; file path
  attaches), `/background` (list background commands — running ones, plus
  finished ones for the retention window (`retention_command_purge_after`, seven
  days by default) — and open one's output)
- **Reply** — `/export [--json] [file]`, `/usage` (alias `/cost`; session &
  provider usage, quotas and balances; the agent reads the same provider cards,
  as the page last collected them, through the read-only `agent_usage` tool)
- **Appearance** — `/theme` (picker with live preview; 10 built-in palettes +
  `~/.config/hrdr/themes/*.toml`), `/statusbar [none|truncate|wrap]`,
  `/todo-ttl [turns]` (alias `/todos`; config `todo_ttl`, `$HRDR_TODO_TTL`; the
  TODO panel's active-row cap is `todo_panel_max_items`,
  `$HRDR_TODO_PANEL_MAX_ITEMS`, `--todo-panel-max-items`, default 5)
- **Other** — `/commands` (picker of custom `:commands` and skills), `/prompt`
  (show the rendered system prompt; alias `/system`), `/guardrails` (list active
  shell guardrails; alias `/rails`), `/reload`, `/errors` (recent warnings and
  errors; alias `/log`), `/help` (alias `/?`), `/doctor` (check endpoint,
  dependencies and config; alias `/health`), `/exit` (quit; also `/quit`,
  `/bye`, or bare `exit`/`quit`)

The process's diagnostics — warnings and errors from hrdr and the libraries it
uses — are never printed over the TUI. `/errors` keeps every `WARN` and `ERROR`
in a bounded in-memory ring and lists it in a page, including the ones the
default `RUST_LOG` filter (`warn,notify=error`) keeps off the screen, so a
diagnostic that scrolled past is still findable. The same records go to
`$XDG_STATE_HOME/hrdr/hrdr.log` (default `~/.local/state/hrdr/hrdr.log`; the
previous run is kept as `hrdr.log.1`) as far as `RUST_LOG` lets them through,
and a headless command (`hrdr run`, `hrdr models`) keeps printing them to
stderr. The file is rotated when the TUI starts, so run one instance per user.

Sessions auto-save per working directory and auto-resume on reopen. Project
instructions are read from `AGENTS.md` (the open [agents.md](https://agents.md)
standard) in the working directory only — never an ancestor's. A file whose
injected part — everything above `<!-- hrdr:ignore-below -->`, when it carries
that marker — is over 128 KiB is skipped. A file that overflows the 1 MiB scan
window and its two-byte lookahead without a line that is the marker is skipped —
the lookahead is enough to tell where its last line ends — so a marker below the
window cannot rescue it. A skip is **said so**: a notice names the path and why,
because instructions dropped in silence are worse than instructions that were
never there.

## Theme

The TUI colors come from an [hjkl](https://github.com/kryptic-sh/hjkl) theme.
Ten palettes ship baked into the binary: five popular ones — `tokyonight` (the
default), `catppuccin-mocha`, `dracula`, `gruvbox-dark`, and `nord` — and five
modelled on the big AI harnesses — `claude` (Claude Code's warm terracotta),
`codex` (Codex CLI's restrained monochrome, blue accent), `opencode` (a dark
neutral shell with a muted teal accent), `agy` (Antigravity/Gemini CLI's blue
and violet) and `grok` (near-black paper, high-contrast text, neutral accent).
Only `codex`'s accent is transcribed from its harness's source (ChatGPT Blue
200, `#63a8f8`); the other four are faithful approximations, and each TOML says
so. `/theme` opens a picker over them plus any TOMLs in
`~/.config/hrdr/themes/`, live-previewing the highlighted theme (Enter applies
and persists, Esc restores). `--theme <name-or-path>` (or `theme = "..."` in
config / `$HRDR_THEME`) sets one directly: a built-in name or the path of an
hjkl theme TOML (palette + `[ui]` styles). hrdr maps the theme's palette onto
its chat roles — user prompt, assistant text, `faint` decoration (borders,
separators, the scrollbar, rules, blank cells and art), `muted` secondary text
(tool output, diff context, todos, hints, labels, timestamps, system lines), the
tool/loader accent, and success/error — so any hjkl theme works. `muted` is
**calculated**, not looked up: the theme's faint colour (or its background, when
it names no faint colour) is mixed toward its text colour until the pair clears
a contrast ratio of 4.5 (WCAG 2 AA text) on every surface muted text is drawn on
— the page background plus the block backgrounds — so a user's own theme, light
or dark, needs no new key to stay readable. Sent and received peer message
blocks wear their own surfaces and left bars (`bg_peer_sent`,
`bg_peer_received`, `border_peer_sent`, `border_peer_received`). A theme that
omits them gets backgrounds blended from the command background toward the
theme's two accents, and bars taken from those accents (with a distinct fallback
for the received direction when both accents resolve to the same colour). An
expanded activity section — its member rows, the gap rows between them and the
bodies opened under a row — wears a surface of its own (`bg_activity`), apart
from the page and from every member's block background; a theme that omits it
gets the command background blended halfway toward the page (or the prompt
background when the theme names no page), then nudged off the page and every
block background until each channel stands a few levels apart from each of them,
and the bundled themes' `bg_activity` keeps that same margin. A theme that names
no colours at all gets the terminal's grey for text and `DarkGray` for
decoration. A theme without `foreground`, or with neither a dim colour nor a
background, gets the terminal's grey.

The calculation follows the colour depth the frame is painted at: at 256 colours
each colour is measured as the palette entry it maps to, while at 16 colours the
terminal's own names cannot be measured, so the names follow the theme's block
backgrounds: with all of them dark (every built-in theme) `muted` is `Gray` and
`faint` `DarkGray`; as soon as one is light (black reads better on it than
white) `muted` is `DarkGray` and `faint` `Gray`. Error text is `LightRed`, or
`Red` when the prompt and command blocks, which carry it, are both light. At 16
colours every RGB colour is lowered to a base-16 name, so the dark block
backgrounds — the peer blocks included — can collapse to the same name; the peer
blocks' direction wording carries the distinction there: the folded summary
line, and the direction header over the body once opened. A theme whose text
colour does not itself reach 4.5 keeps that colour as `muted` — the walk never
goes past the text colour toward black or white. hrdr paints no page of its own:
`muted` is measured against the theme's background, so on the page the promise
holds as far as the terminal's own background is like the theme's.

The loader row — the working line and, under `/verbose`, the statistics rows —
wears a colour pulse: a highlight band crosses its text on the spinner's clock
([tui.md](tui.md#behaviour-by-design)). It uses the theme's own colours and
nothing invented: a theme naming both the loader accent (`yellow`) and the
secondary accent (`accent`, `blue` or `cyan`) has each cell blended from the
first toward the second as the band passes over it, at truecolour and at 256
colours. Where either role falls back to a terminal colour name instead — a
palette with no `yellow`, or with neither `blue` nor `cyan` — the band's peak
wears the secondary accent outright rather than a blend, exactly as every theme
does at 16 colours, whose names the terminal picks its own RGB for. With no
colour at all (`NO_COLOR`, `--color never` or a `TERM=dumb` auto-detect) and in
the ASCII glyph set (`glyph_mode = "ascii"`, `--glyph-mode ascii`) the row stays
static in the loader accent, like every other status row.

Configuration (CLI flags override env):

| Env            | Default                            | Meaning                                                                                                           |
| -------------- | ---------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| `HRDR_MODEL`   | `local://default`                  | The model, as `provider://model` (switches provider + model) or a bare id (that model, on the provider in force). |
| `HRDR_API_KEY` | _(falls back to `OPENAI_API_KEY`)_ | Bearer token, if required.                                                                                        |

(There is no `HRDR_BASE_URL`: the endpoint is a property of the provider — a
built-in preset or a `[providers.<name>]` table — and nothing outside a provider
definition can move it.)

### Following the focused agent's model

`follow_model_theme` (boolean, default `false`; `$HRDR_FOLLOW_MODEL_THEME`,
`--follow-model-theme` / `--no-follow-model-theme`) makes the theme follow the
focused agent. It is decided at startup, again whenever focus changes — the main
pane or a focused sub-agent pane — and again whenever the focused agent's
`provider://model` changes without one: a `/model` switch or an auto-resume
adoption re-themes on the spot. A manual `/theme <spec>` pick, or a picker pick,
turns following off for the session and says so in a notice — a config reload
does not turn it back on: explicit user intent wins over the automatic switch.

The theme comes from the first rule that matches the focused agent's
`provider://model`:

1. An explicit entry in the `[model_themes]` table — keyed by
   `provider://model`, a bare model id, or a provider name (in that precedence;
   provider keys fold their aliases, so `opencode = "…"` matches a `zen` agent,
   and when two keys fold onto one provider the alphabetically first key wins),
   mapped to any theme spec the `theme` key accepts; a value that is not a
   string is ignored.
2. The provider's harness palette: `claude` (with `anthropic`) → `claude`;
   `openai` (with `chatgpt`, `codex`, `openai-oauth`) → `codex`; `zen` and `go`
   (OpenCode's endpoints — `opencode`, `opencode-zen`, `opencode-go`) →
   `opencode`; `gemini`/`agy`/`antigravity` → `agy`; `grok`/`xai` → `grok`.
3. The configured `theme` — or the baked-in default when none is set.

```toml
follow_model_theme = true

[model_themes]
claude = "claude" # a provider name
"claude://claude-opus-4" = "gruvbox-dark" # provider://model
gpt-5 = "nord" # a bare model id
```

## Layout style

Two layout styles set how much vertical space the transcript spends. `comfy`
(the default) wears a blank pad row above and below every block; `compact` drops
every blank pad row and the separator row between two tinted blocks, so more
text fits on screen at once. Horizontal padding, text wrapping, tints and the
left bars are the same in both.

| key      | env           | flag               | values             | default |
| -------- | ------------- | ------------------ | ------------------ | ------- |
| `layout` | `HRDR_LAYOUT` | `--layout <STYLE>` | `comfy`, `compact` | `comfy` |

The flag outranks the environment, which outranks `config.toml`. A `--layout`
value naming no style stops the launch and names both; an unknown value in the
config file or the environment warns at startup and draws `comfy`. The status
line's own padding is `statusline_padded`, not this setting. What each style
draws, and where the decision lives, is in
[tui.md](tui.md#transcript-and-frontend-chrome).

## Terminal capability

Two keys decide what the TUI can draw on a terminal that is not a modern UTF-8
truecolour one — a Linux console on a non-UTF-8 locale, `TERM=dumb`, a serial
console:

| key          | env               | flag           | values                                 | default |
| ------------ | ----------------- | -------------- | -------------------------------------- | ------- |
| `glyph_mode` | `HRDR_GLYPH_MODE` | `--glyph-mode` | `auto`, `unicode`, `ascii`             | `auto`  |
| `color`      | `HRDR_COLOR`      | `--color`      | `auto`, `always`, `256`, `16`, `never` | `auto`  |

`auto` detects: glyphs from `TERM` and the locale's codeset, colour from
`NO_COLOR`, `COLORTERM`, `WT_SESSION` and `TERM`. `ascii` maps every rune the
TUI's frame draws to a one-cell ASCII substitute (the braille spinner to
`| / - \`, `✓` to `+`, `↳` to `>`, `🔑` to `*`, …) without moving a column, and
forces `icons = "ascii"`; an unmapped non-ASCII rune falls back to `?`.
`unicode` and `always` force the rich forms, `256`/`16` force that palette, and
`never` keeps only the modifiers (bold, reverse, underline). An explicit flag or
config value overrides `NO_COLOR`. The trust prompt that runs before the TUI
starts applies the same two decisions, so its question is drawn in the same
glyph set and colour depth as the session it opens.
