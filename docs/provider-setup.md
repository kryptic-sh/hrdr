# Provider setup

Model endpoints, provider presets, credentials, and ACP agents.

## Model endpoint

hrdr does **not** manage a model server — it talks to any running
OpenAI-compatible `/v1` endpoint. Name the model you want as `provider://model`
(below). The default provider, `local`, is `http://localhost:8080/v1`, so a
server running there needs no flags at all.

To serve a model locally, run your own — for native tool calling either works:

```bash
infr serve <model> --addr 127.0.0.1:8080          # infr (native tools/tool_calls, SSE)
llama-server -hf <hf-ref> --jinja --port 8080     # llama.cpp (--jinja enables tool calls)

hrdr                                              # then just launch hrdr
```

**The endpoint belongs to the provider.** There is no `--base-url` flag and no
`$HRDR_BASE_URL`: an endpoint comes from a built-in preset, or from the
`[providers.<name>]` table that defines the provider, and from nowhere else. So
a server at another address is a provider you **define** — in
`~/.config/hrdr/config.toml`:

```toml
[providers.myserver]
base_url = "http://localhost:1234/v1"
```

```bash
hrdr --model 'myserver://qwen'                    # …and name it like any other
```

Why: an endpoint that could be moved from outside the provider could carry that
provider's API key to an address that isn't its own (`--base-url` +
`claude://sonnet` sent your Anthropic key wherever the flag pointed). Tie the
two together and the mismatch is not representable.

## Providers — the model names one

A model belongs to a provider, so hrdr names them **together, as one value**:

```
provider://model         # chatgpt://gpt-5.5, openrouter://deepseek/deepseek-chat, local://llama3:8b
```

That one string is the whole identity, and it is what every model-naming surface
takes — `--model`, `$HRDR_MODEL`, `model = "..."` in config, `/model`, a
`[[subagent]]` profile, the `agent` tool. Naming the provider **switches to
it**: its endpoint, API key, headers and context window all follow.

A **bare model id** (`gpt-5.5`, `deepseek/deepseek-chat`, `llama3:8b`) means
"that model, on the provider I am already on" — the separator is `://` and
nothing else, so a slashed or colon'd model id is never mistaken for a provider.

A **provider alone** (`openai://`, note the trailing `://`) says "switch me to
this provider and pick the model for me". Interactively (`--model 'openai://'`,
`/model openai://`, `/login`) that means the model you last used on _that_
provider, else the one it declares. Programmatically (a `[[subagent]]` profile,
the `agent` tool) it means only the model the provider itself declares — a
delegation must resolve to the same model on every machine and in CI, so it
never reads what a human last picked. Either way it is never the model you were
using on the provider you are _leaving_.

There is no `--provider` flag and no `provider =` config key: a provider and a
model that can be set independently are a pair that can disagree, and hrdr would
have had to guess which half you meant. For the same reason there is no
`--base-url`, no `$HRDR_BASE_URL` and no top-level `base_url =` in config — the
endpoint is a property of the provider (see above). A config still carrying
either dead key is refused at startup, with the line that replaces it.

Built-in presets:

| Provider                      | Endpoint                                                                          | API key env            |
| ----------------------------- | --------------------------------------------------------------------------------- | ---------------------- |
| `zen` (`opencode`)            | `https://opencode.ai/zen/v1`                                                      | `OPENCODE_API_KEY`     |
| `go` (`opencode-go`)          | `https://opencode.ai/zen/go/v1`                                                   | `OPENCODE_API_KEY`     |
| `openai` (`chatgpt`, `codex`) | `https://api.openai.com/v1` (with OAuth: `https://chatgpt.com/backend-api/codex`) | `OPENAI_API_KEY`       |
| `openrouter`                  | `https://openrouter.ai/api/v1`                                                    | `OPENROUTER_API_KEY`   |
| `claude` (`anthropic`)        | `https://api.anthropic.com/v1`                                                    | `ANTHROPIC_API_KEY`    |
| `deepseek`                    | `https://api.deepseek.com`                                                        | `DEEPSEEK_API_KEY`     |
| `command-code`                | `https://api.commandcode.ai/provider/v1`                                          | `COMMAND_CODE_API_KEY` |
| `xai` (`grok`)                | `https://api.x.ai/v1` (Responses API: `/v1/responses`)                            | `XAI_API_KEY`          |
| `local` (`infr`)              | `http://localhost:8080/v1`                                                        | `HRDR_API_KEY`         |

Aliases fold onto the canonical name: `opencode`/`opencode-zen` → `zen`,
`opencode-go` → `go`, `anthropic` → `claude`, `infr` → `local`, `grok` → `xai`,
and `chatgpt`, `codex`, `openai-oauth` → `openai` (`PROVIDER_ALIASES` in
`model_ref.rs`). On `openai` an API key talks to `https://api.openai.com/v1`;
when no API key resolves and an OpenAI OAuth credential is saved (`/login`),
`oauth_derived` switches the endpoint to
`https://chatgpt.com/backend-api/codex`. A signed-in ChatGPT plan account comes
before that saved login and stays on `https://api.openai.com/v1`; sign one in
with `/login` → **Continue with ChatGPT**
([providers.md](providers.md#sign-in-with-chatgpt)).

(`xai` / `grok` talks to xAI's API over the **OpenAI Responses API** — the same
wire the ChatGPT/Codex endpoint uses, selected by the endpoint host. Requests
POST to `/v1/responses` and carry the conversation's `prompt_cache_key`; there
is no default model and no provider-wide effort default, so name one
(`--model xai://grok-4`, or pick from `/model`, which lists xAI's own
`/v1/models` and the models.dev `xai` catalog).)

(`claude` / `anthropic` talks to Anthropic's **native Messages API**
(`/v1/messages`, `x-api-key` auth) rather than its OpenAI-compat endpoint — that
unlocks native **prompt caching** and **extended thinking** on Claude. Backend
selection is automatic from the endpoint host, so a `[providers.*]` pointed at
`api.anthropic.com` gets it too. On this backend, `/effort` turns on a
`thinking` budget (scaled from `max_tokens`; streamed to the reasoning pane),
and `max_tokens` (config / `$HRDR_MAX_TOKENS`, default 8192) caps output — raise
it for longer replies and deeper thinking. `local` needs no key.)

(`deepseek` talks to DeepSeek's own API, OpenAI-compatible. Context caching is
automatic — cache hits are billed at the reduced rate with nothing to configure
— and thinking mode is on by default, with effort selectable via `/effort`
(`reasoning_effort`). `/login deepseek` takes a plain API key
(`DEEPSEEK_API_KEY`); there is no browser login. Prefer `deepseek://model` for
DeepSeek's own API; `openrouter://deepseek/...` still works via OpenRouter.)

```bash
export OPENCODE_API_KEY=sk-...
hrdr --model zen://grok-build-0.1     # chat against a Zen model
hrdr models                           # list reachable models from every provider this machine is set up for
hrdr --model grok-code                # a bare id: same provider, another model
```

With nothing named at all, `hrdr` is `local://default`: the OpenAI-compatible
server you run at `http://localhost:8080/v1`, keyless, serving whatever it was
started with.

### `/login` — guided setup

Rather than exporting an env var, run **`/login`** in the TUI: pick a provider,
paste its API key, and hrdr saves it as your default. The key is resolved at
startup in the order **inline config → `key_env` → saved credential**, so a
running server or an exported env var still wins.

To use a ChatGPT plan instead of an API key, pick **Continue with ChatGPT**.
hrdr opens your browser, and once signed in uses the plan for `openai://`
models; the row above the input says "Using ChatGPT plan". Pick it again to
switch between accounts, add one or sign one out (`/logout` signs out the active
one), and review usage at <https://chatgpt.com/settings/usage>. The sign-in
needs the TUI and a browser on the same machine; `hrdr run` uses what is saved.
An `openai` API key comes before the plan: hrdr offers to remove one that
`/login` saved, and never removes it without being told to.

Credentials are stored **separately from `config.toml`**, in
`$XDG_CONFIG_HOME/hrdr/auth.json` (by default `~/.config/hrdr/auth.json`) — one
JSON map from provider name to either an API key or OAuth tokens. When you paste
a key, the wizard first shows the exact path and a plaintext-storage warning.
Keeping keys out of `config.toml` means you can share or version that file
without leaking secrets.

**File confidentiality.** `auth.json` lives in `$XDG_CONFIG_HOME/hrdr`, by
default `~/.config/hrdr`, on every platform (a relative `XDG_CONFIG_HOME` is
ignored) — hrdr does not use `%APPDATA%`; on Windows `~` resolves to your user
profile (`%USERPROFILE%`, e.g. `C:\Users\you`). On Unix every save replaces it
with a file created 0600 (owner-only). On Windows hrdr sets no explicit ACL: a
file it saves inherits the ACLs of its directory, which by default is inside
your user profile and so user-scoped. That is the platform default rather than
an hrdr-enforced guarantee, and it no longer holds if you have loosened the ACLs
on your profile directory or pointed `XDG_CONFIG_HOME` at a shared location. An
`auth.json` you put there yourself keeps its own permissions until hrdr next
saves it. The request log is a separate file with its own rules; see
[`HRDR_LOG_REQUESTS`](cli.md).

### Custom providers

Define your own in `~/.config/hrdr/config.toml` under `[providers.<name>]` — a
custom entry shadows a built-in of the same name. Each can carry its own model
and context window, so switching to it is a single `--model mylocal://<model>`:

```toml
model = "mylocal://Qwen3-30B-A3B"   # the identity: one key, provider AND model

[providers.mylocal]
base_url = "http://localhost:8080/v1"
model = "Qwen3-30B-A3B"
remote = false                  # self-hosted: no API key required
context_window = 16384

[providers.zen]
base_url = "https://opencode.ai/zen/v1"
key_env = "OPENCODE_API_KEY"    # or inline `api_key = "..."`
model = "grok-build-0.1"
context_window = 256000

[providers.chatgpt]
base_url = "https://api.openai.com/v1"
key_env = "OPENAI_API_KEY"
model = "gpt-5.5"

[providers.openrouter]
base_url = "https://openrouter.ai/api/v1"
key_env = "OPENROUTER_API_KEY"
[providers.openrouter.headers]     # extra headers sent with every request
HTTP-Referer = "https://your.app"  # OpenRouter attribution / ranking
X-Title = "your-app"
```

A `[providers.<name>]` table's own `model` is a **bare model id** — the provider
is the table name, so a URI there would just repeat it. It is the model hrdr
falls back to when something names that provider without a model (a `/login`
switch, or a `provider://` spec).

Each provider can carry `[providers.<name>.headers]` — arbitrary HTTP headers
sent on every request (OpenRouter's `HTTP-Referer`/`X-Title`, or a custom
auth/routing header). They apply at startup and follow a provider switch (the
`/model` picker or `/login`).

A `base_url`'s path is shown in messages and saved sessions, so put a key in
`api_key`, `key_env` or `headers`, not in the path.

**Rate-limit admission.** hrdr shares one admission gate per provider (name,
endpoint and key) across the main agent, its sub-agents and compaction, so a
burst queues instead of every request collecting its own 429; see
[providers.md](providers.md#rate-limit-admission) for what it does. A hosted
provider gets a concurrency cap of 8 by default; a local one (a loopback
endpoint, `remote = false`, or the built-in `local`) gets no limit at all and is
never throttled. Three optional keys override that per provider:

```toml
[providers.myserver]
base_url = "https://api.example.com/v1"
max_concurrent_requests = 4          # in flight at once; 0 = unlimited
rate_limit_min_spacing_ms = 500      # minimum gap between request starts
rate_limit_requests_per_minute = 60  # ceiling on requests per minute
```

Set them for a provider whose headers say nothing or lie; a provider with none
set and no rate-limit headers is unlimited (a local service stays unlimited).

**Azure OpenAI:** set `api_version` — hrdr then appends `?api-version=<v>` to
requests and authenticates with an `api-key` header (instead of `Bearer`). Point
`base_url` at the deployment:

```toml
[providers.azure]
base_url = "https://<resource>.openai.azure.com/openai/deployments/<deployment>"
key_env = "AZURE_OPENAI_API_KEY"
api_version = "2024-10-21"
model = "<deployment>"
```

`context_window` is optional: if you omit it, hrdr detects one — at startup
**and** again after a `/model` switch, so the compaction threshold always tracks
the current model's real max. Detection is network-free at launch: the cached
models.dev catalog answers when it knows the model, and the endpoint is only
consulted when the catalog has nothing for it — in the background for the TUI
(first paint never waits on the network) and, for `hrdr run`, only for an
uncatalogued model on a local server, which answers in milliseconds. Detection
tries, in order:

1. **The [models.dev](https://models.dev) catalog**, keyed `provider/model`.
   Most OpenAI-compatible APIs — OpenAI itself, opencode zen — publish nothing
   on the wire, so without this the status bar has no "of Y" and auto-compaction
   has no threshold. hrdr downloads `https://models.dev/api.json` (a public,
   unauthenticated static file — the request carries no key, model name or
   prompt), caches it at `$XDG_CACHE_HOME/hrdr/models.json`, and refetches only
   when that copy is over a day old. A failed fetch reuses the stale cache.

   When no provider is configured, the **smallest** window any provider lists
   for that model id is used: compacting early is recoverable, overflowing the
   model's real context isn't.

   Three env vars control it: `HRDR_DISABLE_MODELS_FETCH` (never fetch; use the
   cache if present), `HRDR_MODELS_PATH` (read this file instead, never fetch),
   `HRDR_MODELS_URL` (fetch from your own mirror).

2. **What the endpoint advertises** — vLLM's `max_model_len`, LM Studio's
   `max_context_length`, llama.cpp's `/props` `n_ctx`, and similar — consulted
   only when the catalog has no entry for the model (after a `/model` switch it
   is probed in the background regardless).

Set `context_window` explicitly to override detection entirely. It drives the
status bar's "X of Y" and the auto-compaction threshold.

## ACP providers

Any **Agent Client Protocol (ACP)** agent can be selected as a regular provider
via `--model <provider>://<model>` or `/model`, inheriting `hrdr`'s TUI,
headless mode, transcript persistence, peer messaging, and `ask` permission
prompts (or automatic approval under `--yolo`).

Built-in presets are auto-detected when their binary is on `PATH`:

| Preset             | Command                               | Default `billing` |
| ------------------ | ------------------------------------- | ----------------- |
| `agy`              | `agy acp`                             | `subscription`    |
| `opencode-acp`     | `opencode acp`                        | `metered`         |
| `gemini-acp`       | `gemini --acp`                        | `metered`\*       |
| `claude-acp`       | `claude-agent-acp --hide-claude-auth` | `metered`         |
| `codex-acp`        | `codex-acp`                           | `metered`\*       |
| `command-code-acp` | `cmd acp` (`cmdc` on Win)             | `metered`         |
| `grok-acp`         | `grok agent stdio`                    | `subscription`    |

To configure a custom ACP binary (or replace a built-in preset), add a
`[providers.<name>]` table with `kind = "acp"` and a `command`:

```toml
[providers.my-acp]
kind = "acp"
command = "my-agent-acp"
args = ["--stdio"]
billing = "metered"            # or "subscription"; unset = "metered"*
```

`billing` says how an ACP provider bills, which decides where the cost its agent
reports (`usage_update.cost`) goes. `metered` is real spend: it counts toward
the session cost, `max_cost` and the usage ledger. The cap is checked before
each metered ACP turn, not before each of the agent's own model calls, which
hrdr does not see: a turn that starts under `max_cost` runs to its end, and the
next one is refused. A metered agent that reports no cost (Gemini CLI does not)
marks the session cost as a floor (`≥ $X`). `subscription` is a plan login: the
cost is shown on its `/usage` card as "API-equivalent" and counts toward none of
them. Only a USD cost is ever counted; another currency is shown, never summed
with USD. To change only a built-in preset's billing, write an entry with
`billing` and no `command` — it changes the preset instead of replacing it, and
may set only `billing` and `auth_methods`:

```toml
[providers.grok-acp]
billing = "metered"            # this Grok runs on XAI_API_KEY
```

An entry under a preset's name with no `command` and no `kind = "openai"` is
such an override, so an HTTP provider under a preset's name needs
`kind = "openai"`.

hrdr opens an ACP session with `session/new` and re-opens one with
`session/load` or `session/resume`, naming the working directory in `cwd`. That
`cwd` is sent in unix-style form: ACP spells paths with `/` and an agent
compares the string against its own normalised directory, so on Windows a path's
`\` separators and a `\\?\` verbatim prefix come through `hrdr_tools::wire_path`
as `C:/repo/project` — the same unix-style rendering the server's
`tool_call.locations` use by default. A verbatim path with no plain spelling (a
volume-GUID or device path) keeps its native separators, since `//?/…` is not a
path an agent can open. `session/list`'s optional `cwd` filter is rendered the
same way, and on other platforms the path is sent as it is.

### Claude over ACP

`claude-acp` runs Claude Code through Anthropic's Agent SDK. Install its adapter
with `npm install -g @agentclientprotocol/claude-agent-acp`; the npm package
named just `claude-agent-acp` is an unrelated third-party fork. Then set
`ANTHROPIC_API_KEY`, or sign in to Claude Code with an Anthropic Console
account.

Anthropic asks products built on its Agent SDK to use API keys, so the preset
passes `--hide-claude-auth`, with which the adapter refuses individual (Free,
Pro, Max and Ultra) and Team plan logins. Enterprise logins and cloud providers
work too. See [the policy](providers.md#claude-acp-policy).

### ACP authentication

Some ACP agents must be told which auth method to use right after `initialize`.
`auth_methods` is that allowlist, in preference order:

```toml
[providers.my-acp]
kind = "acp"
command = "my-agent-acp"
auth_methods = ["xai.api_key", "cached_token"]
```

After the `initialize` handshake hrdr authenticates with the methods in
`auth_methods` that the agent advertised in `authMethods`, in allowlist order,
stopping at the first that succeeds: an advertised method may still refuse (an
API-key method with no key in the child's environment), and the next one is then
tried. When the agent advertised none of the allowlisted methods the turn fails
clearly, and when every one it advertised refuses, the last refusal is reported;
hrdr never invokes a method outside the allowlist, such as a browser login it
cannot drive. With no `auth_methods` (the default, and every built-in preset but
`grok-acp`) hrdr sends no `authenticate`. The request carries a headless `_meta`
(`{"headless": true}`), and an agent that does not know the key ignores it. The
`grok-acp` preset ships the allowlist `["xai.api_key", "cached_token"]`, so a
Grok session authenticates with `XAI_API_KEY` or a token from `grok login` and
never opens a login flow; the user signs in with `grok login` themselves when
neither exists. hrdr never forwards its own saved `xai` key into an ACP child's
environment. **Not verified live:** the `authMethods` a signed-in Grok Build
advertises and the headless `_meta` key were not confirmed against the `grok`
binary here — see [providers.md](providers.md#grok-xai-support).

Under a built-in preset's name an override may set `auth_methods` too, which
replaces the preset's list:

```toml
[providers.grok-acp]
auth_methods = ["cached_token"]
```

An ACP provider runs its own agent binary and its own tools outside hrdr's
sandbox, so it cannot run in `jail`: a jailed session (effective mode `jail`)
refuses an ACP model with an error saying the provider runs outside hrdr's jail
and to pick another model.

\* Provisional default: `gemini-acp` and `codex-acp` run on an API key or a
subscription login, and a custom ACP provider says nothing about how it bills;
all three default to `metered` (the safe choice, since it keeps `max_cost`
protecting real spend). With `billing` unset, hrdr reads the agent's ACP auth
kind when it reports one — `account` as a subscription, `api_key`, `external`
and `gateway` as metered (`docs/usage.md#acp-cost-and-billing`) — so the
reported account decides before the default does. Set `billing` explicitly for a
plan login the agent does not report.
