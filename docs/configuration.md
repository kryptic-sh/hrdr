# Configuration

Context, caching, sampling, cost, goal, memory, idle, and ask settings.

## Context management

hrdr keeps context under control in three layers (modeled on opencode), all
tunable in `config.toml`.

> **Config keys are strict.** An unrecognised key in any table is a startup
> error naming the field and the ones that were expected, rather than being
> silently ignored — a typo'd `timout_secs` that quietly does nothing is worse
> than one that fails. Every duration is **seconds**; the old `timeout_ms` /
> `wait_ms` spellings are rejected with the converted value to use.

```toml
# Per-tool output caps: over either limit, shell/grep output is truncated and the
# full text saved to a temp file the model can read or search (through shell, or
# with `grep` in `jail` mode).
# ~24 KB is ~6k tokens — enough for a normal diff/status inline, small enough to
# catch a build wall. Raise for fewer file hand-offs, lower for a leaner context.
[tool_output]
max_lines = 1500
max_bytes = 24576

# Compaction: when context fills, summarize the old head and keep the recent tail.
auto_compact = true            # on/off toggle (legacy 0<x≤1 still enables; 0 disables)
# auto_compact_size = "70%"    # where proactive compaction fires: a share of the window or a token
                               # count. Leaving it unset is not the same as setting "70%": unset fires
                               # at 70% of a window of at least 200000 tokens and at the context-full
                               # trigger (context_window − compaction_reserved) below that, while any
                               # value set is used exactly as written on any window ("100%" clamps to
                               # that trigger). auto_compact = false turns compaction off;
                               # $HRDR_AUTO_COMPACT_SIZE / --auto-compact-size override the default.
compaction_reserved = 16384    # the context-full trigger: context_window − this many tokens, the
                               # fallback when no default share applies or a configured size is
                               # clamped or refused
compaction_tail_turns = 2      # recent turns kept verbatim through a compaction
preserve_recent_tokens = 8000  # …bounded by this token budget

# Sub-agents: how many may run at once, counted over the whole session; an
# `agent` beyond a configured cap is refused until one finishes. Both caps are
# unset (unlimited) by default. A working tree takes one writing sub-agent
# whatever the caps say: a second one is refused: start it after the first
# one's report, or give it a working tree of its own inside the working
# directory (`git worktree add .worktrees/<name>`, in a git repository), passed
# as `cwd`. So parallel writers need a working tree each, the main one counted,
# and files that do not overlap; set `max_write_subagents` to cap them over all
# trees.
# max_readonly_subagents = 2     # HRDR_MAX_READONLY_SUBAGENTS, --max-readonly-subagents; unset = unlimited
# max_write_subagents = 4        # HRDR_MAX_WRITE_SUBAGENTS, --max-write-subagents; unset = unlimited

# Cost budget: stop before the next model call once the session's estimated
# spend (USD, priced from the models.dev catalog, sub-agents included) reaches
# the cap. `hrdr run --max-cost <USD>` overrides per run. Unset = unlimited.
# A catalog price with a negative, non-finite or absurdly large rate counts as
# unpriced; a zero price is valid (free and local models), and a zero price or
# an unpriced model let through by `allow_unpriced` says once that max_cost
# cannot be applied to it.
max_cost = 5.0

# By default a capped run refuses an unpriced model (a local server the catalog
# can't price, or a catalog entry whose rate is negative, non-finite or absurdly
# large), since its ceiling can't be enforced. Set this (or pass
# `hrdr run --allow-unpriced`) to let those calls run UNCOUNTED while priced
# usage is still capped — the reported total is then a floor ("≥ $X").
allow_unpriced = false
```

## Prompt caching

hrdr can mark `cache_control` breakpoints on each request so the stable
system+tools prefix and the growing conversation prefix are cached across turns
— cutting cost and latency on endpoints that consume the marker: **OpenRouter**
(for its Anthropic/Gemini/Qwen models) and the **native Anthropic Messages API**
(breakpoints on system, the last tool, and the last message).

```toml
prompt_cache = "auto"   # auto (default) | on | off
```

`auto` enables it **for OpenRouter and the native Anthropic backend** only,
because sending an unknown `cache_control` field isn't universally safe: OpenAI,
Groq, and xAI **reject it with a 400**, while others (DeepSeek, Gemini, and
OpenAI itself) already cache automatically. Set `prompt_cache = "on"` to force
it on an endpoint you know accepts it (env `$HRDR_PROMPT_CACHE`, flag
`--prompt-cache off|on|auto`); `/status` shows whether it's currently active.

## Sampling & limits

Sampling parameters (`temperature`, `top_p`, `seed`, `max_tokens`, `stop`) are
opt-in and off (not sent) by default so no strict provider rejects an unexpected
field. `stream_usage` defaults to `true` (sends `stream_options` for usage
accounting); set it to `false` only if a server rejects `stream_options`.
Timeouts default as shown in the comments:

```toml
temperature = 0.2
top_p = 0.9
seed = 42                # best-effort determinism (provider support varies)
max_tokens = 8192        # output cap; sent as max_completion_tokens for o-series/gpt-5
stop = ["<END>"]         # stop sequences
stream_usage = true      # set false only if a server rejects stream_options
prompt_cache_ttl = "5m"  # or "1h" for the extended cache TTL
request_timeout = 120    # seconds; TCP/TLS connect timeout (default: 300; 0 disables)
stream_ttfb_timeout_secs = 120   # seconds from send to response headers (default: 120; 0 disables)
stream_idle_timeout_secs = 60    # max seconds between body chunks (default: 60; 0 disables)
max_attachment_bytes = 5000000  # ceiling on ONE image/PDF, in base64 bytes
```

Scalars also honor `$HRDR_MAX_TOKENS` / `$HRDR_TOP_P` / `$HRDR_SEED` /
`$HRDR_STREAM_USAGE` / `$HRDR_PROMPT_CACHE_TTL` / `$HRDR_REQUEST_TIMEOUT` /
`$HRDR_STREAM_TTFB_TIMEOUT_SECS` / `$HRDR_STREAM_IDLE_TIMEOUT_SECS` /
`$HRDR_MAX_ATTACHMENT_BYTES`. A stream timeout is retryable (reported as a
`stream timeout` retry line on connect, or `stream interrupted` mid-stream); set
`0` to disable either stream timer.

`max_attachment_bytes` is measured on the **base64** payload the providers count
(~4/3 the size of the file on disk), and a request carrying more than that in
one attachment is refused before it is sent. Left unset, each kind gets the
tightest cap of the dialects hrdr speaks: 10 MB for an image (Anthropic's
per-image limit) and the 32 MB per-request budget for a PDF, which no dialect
caps separately. Set it for an endpoint with different limits — OpenAI allows 50
MB per file, a self-hosted server whatever it was built for — and it then
applies to images and PDFs alike. The 32 MB per-request total and the
100-image-per-request count stay fixed: those are protocol limits, and raising
one past what the provider accepts would only trade a clear local refusal for
a 413.

A failing model call gets 10 total attempts — the first call plus up to 9
retries — with nominal waits of 5s, 10s, 20s, 40s, then 60s (capped at 60s, plus
jitter), honoring a server's `Retry-After` when it sends one (also capped at
60s). That whole allowance covers one assistant round, connection and stream
together. `$HRDR_RETRY_ATTEMPTS=<n>` changes the total attempt count (`1`
disables retrying); the schedule itself is fixed. After a turn that failed
because of the provider, whether or not these retries applied, the TUI starts it
again later: see [providers.md](providers.md#starting-a-failed-turn-again).

## Goal reminders

`goal_nudge_timeout_secs` (env `$HRDR_GOAL_NUDGE_TIMEOUT_SECS`; default 30
minutes; `0` disables) is how long a turn can keep calling tools before the
model is reminded of the active goal and asked for a two-sentence progress
update. The timer is checked between rounds, before each model request, so a
turn blocked inside one long tool call is not reminded until that round returns.
It applies to every agent's turn, sub-agents included, and each agent's reminder
names only its own active goal: a sub-agent does not see the goal of the session
that delegated to it.

```toml
goal_nudge_timeout_secs = 1800  # seconds between mid-turn goal reminders (0 disables)
```

## Memory reminders

`memory_nudge_timeout_secs` (env `$HRDR_MEMORY_NUDGE_TIMEOUT_SECS`; default 30
minutes; `0` disables the interval reminder only) is how long a turn can keep
running before the model is reminded to save anything durable it learned with
`memory_write` — user preferences, corrections, decisions and gotchas, and
nothing the repo, git history or `AGENTS.md` already records. The timer is
checked between rounds, before each model request, exactly like the goal
reminder, and it resets whenever a memory reminder is sent. It is skipped for
any agent whose tool set has no `memory_write` — memory disabled, a read-only
agent, or jail mode — which is never told to call a tool it lacks.

A second reminder fires on its own, whatever the interval is set to, before an
automatic compaction ([compaction.md](compaction.md)), so durable facts reach
memory before the summary replaces the history. It is a hard deadline that holds
the compaction off until the model answers it — a `memory_write`/`memory_edit`
call, or a reply that calls no tool — repeating the reminder up to
`PRE_COMPACTION_NUDGE_MAX_ROUNDS` times before the compaction runs anyway. It
shares the timer reset above.

```toml
memory_nudge_timeout_secs = 1800  # seconds between mid-turn memory reminders (0 disables)
```

## Idle nudges

`idle_nudge_timeout_secs` (env `$HRDR_IDLE_NUDGE_TIMEOUT_SECS`; default 30
minutes / `1800` seconds; `0` disables; config/env only, no CLI flag) is how
long the main agent may sit idle — no turn running — while background work (a
running background command, tool call, or active sub-agent) is still running and
it has an unfinished TODO or an active (non-paused) goal before a timed nudge
asks it to check that work in case it is stuck. The nudge names the running
`#id`s and tells the agent to leave work that is still making progress running,
or to cancel it with `agent_cancel` or steer a sub-agent with `session_message`.
It repeats after another full interval while the same work runs, and does not
fire when nothing is running in the background. A repeating watch does not
count, since listening for hours is its job, and none is sent while the last
turn failed because of the provider or a refused key. The TUI reads the setting
live on each idle poll, so config reloads apply (unlike mid-turn goal reminders,
which are fixed at agent construction). Headless `hrdr run` applies it only
while waiting on active background work (sub-agents, running background
commands, detached tool calls); delegated sub-agents are not idle-nudged
directly.

```toml
idle_nudge_timeout_secs = 1800  # seconds of idle wait with running background work (0 disables)
```

## Asking the user

The main agent has an **`ask` tool** for putting a question with 2–5 options in
front of you when your decision blocks the work. In the TUI it opens a full-page
modal with clickable rows, `Up`/`Down` + `Enter`, and `1`–`9` shortcuts (when
the composer is empty), plus a fixed **"Chat about this"** row so you can answer
in chat instead of picking an option; `Esc` or `[X]` cancels without hanging.
Headless runs (`hrdr run`) return "no interactive user" immediately, and
sub-agents do not get the tool.

```toml
ask_user = true        # default; set false or $HRDR_ASK_USER=0 to omit the ask tool
max_ask_options = 5    # default ($HRDR_MAX_ASK_OPTIONS); clamped to 2..=9
```

## Model theme following

`follow_model_theme` (boolean, default `false`; `$HRDR_FOLLOW_MODEL_THEME`,
`--follow-model-theme` / `--no-follow-model-theme`) makes the TUI theme follow
the focused agent's model: the theme is decided at startup, on every focus
change, and whenever the focused agent's `provider://model` changes without one
— a `/model` switch or an auto-resume adoption re-themes on the spot. A manual
`/theme <spec>` pick turns following off for the session — a config reload keeps
it off. The `[model_themes]` table overrides the provider default:

```toml
follow_model_theme = true

[model_themes]
claude = "claude"                          # a provider name
"claude://claude-opus-4" = "gruvbox-dark"  # provider://model
gpt-5 = "nord"                             # a bare model id
```

A key may be a provider name, a `provider://model`, or a bare model id, mapped
to any theme spec the `theme` key accepts; an explicit entry wins over the
provider's harness palette (`claude`/`anthropic` → `claude`; `openai` with
`chatgpt`/`codex`/`openai-oauth` → `codex`; `zen`/`go`, OpenCode's endpoints
spelled `opencode`/`opencode-zen`/`opencode-go` → `opencode`;
`gemini`/`agy`/`antigravity` → `agy`; `grok`/`xai` → `grok`), and anything else
keeps the configured `theme`. Provider keys fold their aliases, and two keys
folding onto one provider (`opencode` and `zen`) resolve by key order — the
alphabetically first wins; a `provider://model` key disambiguates. A value that
is not a string is ignored. The full rules are in
[tui-guide.md](tui-guide.md#following-the-focused-agents-model).

## MCP server caps

`hrdr mcp` reads three flat keys alongside the rest of `config.toml`:

```toml
mcp_max_cost_total = 20.0  # total USD across live MCP sessions; unset = unlimited
mcp_max_sessions = 4       # most live MCP sessions; unset = unlimited; 0 is refused
mcp_linger_secs = 60       # detached owner linger after turn end (0..86400; default 60)
```

Each also has an environment variable (`$HRDR_MCP_MAX_COST_TOTAL`,
`$HRDR_MCP_MAX_SESSIONS`, `$HRDR_MCP_LINGER_SECS`) and a flag on `hrdr mcp`
(`--mcp-max-cost-total`, `--mcp-max-sessions`, `--mcp-linger-secs`). Config-file
values are validated at startup: `mcp_max_cost_total` must be finite and
non-negative, `mcp_max_sessions` must be at least 1, and `mcp_linger_secs` may
be 0 (immediate exit) up to 86400. `mcp_max_cost_total` is checked against the
sum of live sessions' reported spend before `session_start`, `session_send` and
a new live `session_resume`; `mcp_max_sessions` is checked before
`session_start` and a new live `session_resume` (reattaching to an already-live
owner is allowed). Because the caps are checked before a new session, turn or
send starts — not before each model call — an already-running turn keeps making
its remaining model calls and any already-queued follow-up can start, so the
total can overshoot by the remainder of an in-flight turn, bounded by that
session's remaining `max_steps` (and `max_cost` when set); queued follow-ups
carry their own step budgets.

`HRDR_MCP_SESSION` is the inherited recursion marker: `hrdr mcp` refuses to
start when it is set to any non-empty, non-`"0"` value after trimming
surrounding whitespace (empty, whitespace-only or `0` allows launch). See
[mcp-server.md](mcp-server.md#safety).

## Layout style

The TUI's transcript layout style is a UI key in the same `config.toml`:

```toml
layout = "comfy"   # comfy (default) | compact; $HRDR_LAYOUT, --layout <STYLE>
```

`comfy` keeps a blank pad row above and below every transcript block; `compact`
drops every blank pad row and the separator row between two tinted blocks, so
more text fits on screen at once, keeping the horizontal padding, the wrapping,
the tints and the left bars. The flag outranks the environment, which outranks
the file, and a `--layout` value naming no style stops the launch instead of
quietly drawing the default. What each style draws is in
[tui.md](tui.md#transcript-and-frontend-chrome).

## Hub server configuration

`hrdr hub` reads its serving-side settings from the `[hub]` table of
`config.toml`, the same table a node uses for `addr`/`public_key` (a machine can
be both). Flags outrank `HRDR_HUB_*` environment variables, which outrank the
file, which outranks the built-in defaults; each key's flag is the key in
kebab-case, with `--listen` and `--http-listen` kept as aliases of the two
listener flags.

```toml
[hub]
node_listen_addr = "127.0.0.1:45850"   # Noise IK node listener; $HRDR_HUB_LISTEN_ADDR, --node-listen-addr
http_listen_addr = "127.0.0.1:45851"   # HTTP/1.1 + SSE API; $HRDR_HUB_HTTP_LISTEN_ADDR, --http-listen-addr
advertise_addr = "hub.tailnet.ts.net:45850"  # $HRDR_HUB_ADVERTISE_ADDR, --advertise-addr
token_file = "/etc/hrdr/hub-token"     # bearer token file; --token-file
state_dir = "/var/lib/hrdr-hub"        # durable hub state; $HRDR_HUB_STATE_DIR, --state-dir (default: the XDG data dir)
allow_insecure_http = false            # --allow-insecure-http / --no-allow-insecure-http
tailscale_auth = false                 # --tailscale-auth / --no-tailscale-auth
tailscale_user = "alice@example.com"   # requires tailscale_auth = true; --tailscale-user
allow_any_tailscale_user = false       # requires tailscale_auth = true; --allow-any-tailscale-user
```

Server keys are validated only when present and do not require the node-client
keys (`addr`, `public_key`, `noise_public_key`), which are still required
together whenever any of the client keys or `auto_connect` is set. A typo'd key
is refused as an unknown field like any other config key, and a file that states
two contradictory settings is refused at startup: `tailscale_user` or
`allow_any_tailscale_user` without `tailscale_auth = true`,
`allow_any_tailscale_user` with `tailscale_user`, `allow_insecure_http` or
`token_file` with `tailscale_auth`, and a value that is not a socket address
(`node_listen_addr`, `http_listen_addr`), `HOST[:PORT]` (`advertise_addr`) or an
absolute path (`state_dir`).

`state_dir` is the root `hrdr hub` keeps its durable copy of each node's session
records and transcripts under (`<state-dir>/nodes/<node-partition>/sessions`,
[hub.md](hub.md#durable-store)). `hrdr hub` always resolves one — `--state-dir`,
else `$HRDR_HUB_STATE_DIR`, else the key, else `$XDG_DATA_HOME/hrdr` — and
refuses a path that is relative, not a real directory (a file or a symlink), not
writable, or group-/world-writable.

There is deliberately no token key: the bearer token is a secret and stays in
`$HRDR_HUB_TOKEN` or the file named by `token_file`. `$HRDR_HUB_TOKEN` outranks
the file's `token_file`; `--token` and the flag `--token-file` outrank both, and
a generated token is the last resort. The `--no-*` flags turn a file's boolean
back off for one run, and a config-file `tailscale_user` or
`allow_any_tailscale_user` is inert under `--no-tailscale-auth`. Cross-layer
contradictions are refused with the way out named (for example `--token` against
`tailscale_auth = true` tells you to pass `--no-tailscale-auth`). See
[remote-control.md](remote-control.md#running-the-hub-in-production) for
deployment guidance.
