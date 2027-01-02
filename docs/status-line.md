# Status bar

Status bar modes, hudr overrides, and custom status-line commands.

## Status line

The status row is drawn by [hudr](https://github.com/kryptic-sh/hudr)'s renderer
in-process by default: one row, in hudr's own layout and theme. hudr 0.8's
default layout splits it — model, effort, dir, git, sub-agents, running
background commands and tasks on the left; token counts in and out, the
provider's quota and the context gauge right-aligned — so a wide row reads
model-first, and a narrow one keeps what hudr's priorities rank highest and
drops the rest. hrdr sets that right side's order itself: the context gauge is
rightmost, the quota bars left of it, the sandbox badge left of the bars and the
token counts leftmost, so in the default `truncate` mode a badge whose label
changes width with the session's mode cannot shift the gauge — a `wrap` layout
loses that alignment, wrapping the sides one after the other. hrdr always
reports its sub-agent count — a `0` included — so hudr draws the robot segment,
`0` with the default `active_only` (`0/0` without it), unless your hudr config
hides it or a narrow row drops it, and a running background command draws hudr's
`background` segment with its count. The row names the sandbox mode whenever it
is not the default `write`: hudr ships its sandbox segment off, and hrdr
switches it on for every other mode, so a `--yolo` session (unconfined) and a
jailed one say so left of the quota bars — `Yolo`, `Read Only` or `Jail` with
hudr's sandbox icon, the same label the native bar's badge prints. `Yolo` is
drawn in the theme's warn colour (hudr's named `yellow`); jail keeps the theme's
sandbox colour, and a `palette.sandbox_fg` you set in `[hudr]` wins over both.
hrdr reorders the right side and adds the segment only where your hudr config
leaves the segments where hudr puts them: a `layout.left`/`layout.right` of your
own, or `preset = "two-line"`, places them itself, while padding, `layout.mode`
or a fallback width alone moves nothing. It is re-rendered when the session's
payload moves — turn start/finish, usage, the sub-agent and task counts, the
running background-command count, a rename, a resize, the frame's glyph and
colour decisions and the sandbox mode — the row's width changes, or hudr's own
config files change; a frame that changed none of these paints the render it
already has. hudr's `config.toml` and `layout.toml` are watched beside hrdr's
own config on the same rule as every file, so an edit of either redraws the row
within about two seconds.

```toml
statusbar_renderer = "hudr"   # the default; $HRDR_STATUSBAR_RENDERER, --statusbar-renderer
statusbar = "truncate"        # none | truncate | wrap; $HRDR_STATUSBAR, --statusbar
statusline_padded = false     # true pads the row; $HRDR_STATUSLINE_PADDED, --statusline-padded
```

The built-in section layout is the opt-out: `statusbar_renderer = "native"`
draws hrdr's own bar, with its `truncate`/`wrap` modes and the clickable `bg N`
running-command count that opens the command list. The hudr row is one row (a
hudr `wrap` layout is not used by hrdr yet — only its first line would be
painted) and publishes no click targets; select-to-copy still reads it, and the
running-command count it shows is not clickable. `statusbar = "none"` hides the
row either way.

### Padding

The row is snug by default: it sits flush against the input box above and the
bottom of the screen, with the same left and right padding as a transcript block
and no blank row either side of it. `statusline_padded = true` restores the
padded style — one blank row above the row and one below it, two rows the
transcript viewport gives up. `--no-statusline-padded` selects the snug style
for one run. The style applies to every renderer: the hudr bar, the built-in
sections (truncate and wrap), and a custom `statusline_command` line; a wrapped
multi-row bar keeps all its rows in both styles.

### hudr overrides

hudr's own config is `~/.config/hudr/config.toml`, and hrdr's `[hudr]` table is
layered over it (precedence: hudr's file < hrdr's `[hudr]` < the hrdr keys
above). Only the keys the table names change: hudr owns the schema and the
merge, so a partial table never resets the rest to hudr's defaults.

```toml
[hudr]
color = "never"
layout.left = ["dir", "tokens_in", "context", "model", "effort"]
layout.right = []   # without it the default right side repeats two figures
```

hudr's quota gauge is one such key: `remaining` (the default) drains each quota
window's gauge as the quota is spent, `used` fills it instead, while the
percentage still shows what is left.

```toml
[hudr.segments.quota]
gauge = "used"
```

The table wins over hudr's file for every key it names, `icons` included —
except that a terminal limited to ASCII or without colour keeps those two
limits. A table hudr rejects — an unknown key, a value of the wrong shape — is
reported once as a notice, and so is a faulty key in hudr's own config file; the
bar goes on rendering the config that loaded. Leave `layout.mode` at its
`truncate` default: hrdr paints one row.

hudr 0.8 renamed three config keys and keeps no alias for the old names:
`[layout] padding` is `padding_cols`, `[layout] fallback_width` is
`fallback_width_cols`, and a segment's `max_width` (say `[segments.dir]`) is
`max_width_cols`. An old name is refused and reported by name — hudr's own
config drops just that key, an old name in `[hudr]` rejects the table — with the
new one among the valid keys, so rename it wherever it appears.

## Custom status line

To hand the row to a program instead —
[hudr](https://github.com/kryptic-sh/hudr) is one — set `statusline_command`,
which outranks both renderers:

```toml
# In ~/.config/hrdr/config.toml, beside the other UI keys (there is no [ui] table):
statusline_command = "hudr"   # any shell command; $HRDR_STATUSLINE_COMMAND, --statusline-command
statusline_interval_secs = 1  # 0 = refresh on events only; $HRDR_STATUSLINE_INTERVAL_SECS, --statusline-interval-secs
```

hrdr writes one JSON document to the command's **stdin** and closes it, then
paints what the command prints on **stdout** as the status row. The output is
ANSI text (16/256/truecolour, bold, dim, italic, underline, reverse); only its
first line is painted, truncated to the row's content width. The command runs
through `/bin/sh -c` on Unix and `cmd /C` on Windows, and its stderr is
discarded.

The line is re-rendered when the document it would draw changes — turn
start/finish, usage, the sub-agent and task counts, a rename, a terminal resize
— and, while a turn is in flight, once per `statusline_interval_secs` (set `0`
to re-render on events only, so a command that animates stands still between
them). At most one run is in flight at a time, none of it blocks the UI, and a
run is killed after 2 seconds, together with everything it started (its own
process group on Unix, a Job Object on Windows); a run that finishes leaves a
child it detached on purpose (its output sent elsewhere) running. A run that
fails — non-zero exit, no output, the timeout, or more than 64 KiB of output —
leaves the last good line in place with a muted `status line failed (…)` beside
it, so the bar is never blanked; a command that has not produced a single line
yet paints that reason in the native bar's place, and the failure is raised as a
notice once rather than on every frame.

The document (one line; keys are only ever added, and an unknown value is
`null`, never absent — except the hudr-compatibility keys below, which are
omitted when unknown. `subagents` is not one of them: its counts are always
known, so it is always present):

```json
{
  "product": "hrdr",
  "dir": "/abs/cwd",
  "branch": "main",
  "session": "hrdr",
  "provider": "anthropic",
  "model": "claude-sonnet-4-6",
  "effort": "high",
  "sandbox": "Write",
  "vim_mode": "normal",
  "tokens_in": 1200,
  "tokens_out": 90,
  "ctx_used": 900,
  "context_window": 200000,
  "auto_compact_enabled": true,
  "compaction_reserved": 33000,
  "auto_compact_at": 167000,
  "cost_usd": 0.42,
  "cost_partial": false,
  "cache_read_tokens": 800,
  "cache_write_tokens": 120,
  "subagents_running": 1,
  "background_running": 0,
  "subagents_total": 2,
  "task_count": 3,
  "ttft": 1.5,
  "terminal_width": 120,
  "agent_state": "working",
  "cost": { "total_usd": 0.42 },
  "vim": { "mode": "normal" },
  "subagents": [{ "status": "running" }, { "status": "idle" }],
  "quota": {
    "requests": {
      "remaining_fraction": 0.82,
      "reset_in_seconds": 340,
      "disabled": false
    },
    "tokens": {
      "remaining_fraction": 0.4,
      "reset_in_seconds": null,
      "disabled": false
    }
  }
}
```

`dir` is the **absolute** working directory (not the `~`-collapsed form the bar
shows), so the command can resolve the Git branch and repository itself.
`cost_partial` marks `cost_usd` as a floor: some call ran on a model the catalog
could not price. `agent_state` is `working`, `compacting` or `idle`.
`terminal_width` is the room the line actually has — the terminal's columns less
the bar's padding — not the terminal's own width.

The flat keys are canonical. `cost`, `vim`, `subagents` and `quota` are the
shapes [hudr](https://github.com/kryptic-sh/hudr) reads instead of the flat ones
(0.4.x through 0.8 alike), so `statusline_command = "hudr"` shows the real
figures today. `cost`, `vim` and `quota` are emitted only when their figure is
known, because a zero would read as free or idle rather than unknown: `cost` is
absent while no call has been priced (`cost_usd > 0` only), and `vim` is absent
when the input pane has no vim modes. `subagents` is always present, because its
counts are always known: it holds one entry per sub-agent —
`{"status": "running"}` first, then `{"status": "idle"}` — and an empty list at
zero, which hudr draws as the robot with a `0` (its default `active_only` label;
`0/0` without it). Its `status` is matched case-insensitively against `running`;
the flat `subagents_*` counts stay the canonical figures.

`quota` is the provider's own rate-limit report, and it is absent unless one
reported it. **Anthropic**'s native Messages API sends
`anthropic-ratelimit-{requests,tokens,input-tokens,output-tokens}-{limit,remaining,reset}`
on every response, hrdr keeps the last successful response's figures, and each
window becomes one `quota` entry — `remaining_fraction` (`remaining / limit`,
clamped to `0.0..=1.0`), `reset_in_seconds` (from the header's RFC 3339
timestamp, or `null` when it does not parse or the window has already reset),
and `disabled` (always `false` for these header windows; nothing in the headers
says a reported window is inactive). A bucket the provider omitted is left out,
never reported as empty. A window whose limit is zero is left out too — there is
no fraction to show, and `0%` would claim an exhaustion nobody reported.
**OpenCode Go's spent limits and ACP agents that report quota** fill it from
their quota pools instead: one entry per meter with a share used,
`remaining_fraction` being `1 −` that share, `reset_in_seconds` counted from the
meter's reset time, and `disabled` set for a meter of a pool its source reports
as unavailable. Each entry is keyed by its meter id (`five_hour`, `primary`), or
by `pool/meter` when an earlier pool already used that id
(`codex_other/primary`), so pools sharing meter ids each get their own entry;
hudr shows the key as the window's label. Sources and mapping are in
[docs/usage.md](usage.md). **Other OpenAI-compatible endpoints** report per-call
`usage` only: no account-quota endpoint is called, so the key is simply absent
rather than guessed at. Quota appears only in the status-line document: the
`--json` event stream (`hrdr run --json`) does not carry it.

Two costs to know about: the row is not clickable while a custom command renders
it (the running-command count can no longer open the list), and
`statusbar = "none"` still hides the row altogether.
