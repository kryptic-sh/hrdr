# hrdr

[![CI](https://github.com/kryptic-sh/hrdr/actions/workflows/ci.yml/badge.svg)](https://github.com/kryptic-sh/hrdr/actions/workflows/ci.yml)

**Herder** — a fast, agentic coding harness for OpenAI-compatible models and
native Anthropic Messages. It runs a terminal UI, headless runs, and `hrdr hub`
(web app). Pre-1.0: interfaces and file formats may change between releases.

[Quickstart](#quickstart) · [Highlights](#highlights) · [Providers](#providers)
· [Configuration](#configuration) · [Platform support](#platform-support) ·
[Building](#building) · [Documentation](#documentation) ·
[Sponsoring](#sponsoring) · [Acknowledgments](#acknowledgments) ·
[License](#license)

![hrdr's terminal UI explaining a failing test](docs/images/tui.png)

A demo session with a scripted model. More screenshots — the terminal UI and the
hub PWA — are in [docs/screenshots.md](docs/screenshots.md).

## Quickstart

```bash
cargo install hrdr                 # from source, Rust 1.99 or newer
brew install kryptic-sh/tap/hrdr   # macOS (Apple Silicon)
yay -S hrdr-bin                    # Arch Linux (AUR)
scoop bucket add kryptic-sh https://github.com/kryptic-sh/scoop-bucket
scoop install hrdr                 # Windows (PowerShell)
```

Prebuilt archives and `.deb`/`.rpm` packages are on the
[releases page](https://github.com/kryptic-sh/hrdr/releases); stable releases
also ship Alpine `.apk` packages and update AUR, Homebrew, and Scoop. More
options are in [`docs/install.md`](docs/install.md).

```bash
hrdr /login                              # pick a provider and save its key
hrdr "explain this repository"           # open the TUI with a message
hrdr run "summarize the failing tests"   # one-shot headless run
hrdr models                              # models from every provider you have set up
```

With no setup, hrdr defaults to `local://default`, an OpenAI-compatible server
at `http://localhost:8080/v1` (for example
[infr](https://github.com/kryptic-sh/infr) or llama.cpp); see
[`docs/provider-setup.md`](docs/provider-setup.md).

## Highlights

- **Provider-agnostic:** OpenAI-compatible chat completions, native Anthropic
  Messages, OpenAI OAuth, ACP agents and custom `[providers.*]` tables. Every
  model is one `provider://model` identity
  ([`docs/provider-setup.md`](docs/provider-setup.md)).
- **Sandboxed by default:** native file, shell and web tools, plus MCP,
  alongside command guardrails and hooks
  ([`docs/sandbox-guide.md`](docs/sandbox-guide.md),
  [`docs/guardrails.md`](docs/guardrails.md), [`docs/hooks.md`](docs/hooks.md)).
- **Sub-agents:** background and parallel delegation with built-in `explorer`,
  `reviewer`, `planner`, `coder`, `prisoner` and `generalist` profiles,
  file-defined agents and `--agent`
  ([`docs/subagent-guide.md`](docs/subagent-guide.md)).
- **TUI and headless:** slash commands, optional vim input, themes and custom
  status lines; `hrdr run` with NDJSON and exit codes
  ([`docs/tui-guide.md`](docs/tui-guide.md),
  [`docs/status-line.md`](docs/status-line.md),
  [`docs/sessions.md`](docs/sessions.md#headless-runs)).
- **Extensible:** MCP servers, Agent Skills and custom `:commands`, optional LSP
  diagnostics (off by default), and durable agent memory
  ([`docs/mcp.md`](docs/mcp.md),
  [`docs/commands-guide.md`](docs/commands-guide.md),
  [`docs/lsp.md`](docs/lsp.md), [`docs/memory.md`](docs/memory.md)).
- **Remote and peers:** browser control with `hrdr hub` and a web app, and
  signed session messaging across sessions, machines and harnesses
  ([`docs/remote-control.md`](docs/remote-control.md),
  [`docs/messaging.md`](docs/messaging.md)).

## Providers

Built-in HTTP presets; common aliases fold onto the canonical name. Custom
providers and six ACP presets are in
[`docs/provider-setup.md`](docs/provider-setup.md).

| Provider                      | Endpoint                                                                     | API key env                    |
| ----------------------------- | ---------------------------------------------------------------------------- | ------------------------------ |
| `zen` (`opencode`)            | `https://opencode.ai/zen/v1`                                                 | `OPENCODE_API_KEY`             |
| `go` (`opencode-go`)          | `https://opencode.ai/zen/go/v1`                                              | `OPENCODE_API_KEY`             |
| `openai` (`chatgpt`, `codex`) | `https://api.openai.com/v1` (OAuth: `https://chatgpt.com/backend-api/codex`) | `OPENAI_API_KEY` / OAuth       |
| `openrouter`                  | `https://openrouter.ai/api/v1`                                               | `OPENROUTER_API_KEY`           |
| `claude` (`anthropic`)        | `https://api.anthropic.com/v1` (native Messages)                             | `ANTHROPIC_API_KEY`            |
| `deepseek`                    | `https://api.deepseek.com`                                                   | `DEEPSEEK_API_KEY`             |
| `command-code`                | `https://api.commandcode.ai/provider/v1`                                     | `COMMAND_CODE_API_KEY`         |
| `local` (`infr`)              | `http://localhost:8080/v1`                                                   | none (`HRDR_API_KEY` optional) |

An API key on `openai` talks to `api.openai.com`; a stored OpenAI OAuth login
with no API key switches `openai` to `https://chatgpt.com/backend-api/codex`.
Credentials saved by `/login` live in `auth.json`, separate from `config.toml`.

## Configuration

Config lives at `$XDG_CONFIG_HOME/hrdr/config.toml` (default
`~/.config/hrdr/config.toml`). Unknown keys are startup errors and durations are
seconds. Credentials are kept separately in `auth.json`.

References: [configuration](docs/configuration.md),
[providers](docs/provider-setup.md), [sub-agents](docs/subagent-guide.md),
[MCP](docs/mcp.md), [sandbox](docs/sandbox-guide.md),
[guardrails](docs/guardrails.md), [hooks](docs/hooks.md), [LSP](docs/lsp.md),
[status line](docs/status-line.md).

## Platform support

Built and tested in CI on Linux, macOS, and Windows (clippy, build, nextest and
doctests on all three; fmt, doc, audit, deny and machete on Linux). Prebuilt
macOS binaries are for Apple Silicon (`aarch64-apple-darwin`); there are no
Intel Mac builds. HTTPS needs an `x86_64` processor with AVX2 and ADX (ADX is
the usual gap: Intel Core has it from Broadwell, 2014-15, and AMD from
Zen, 2017) or an `aarch64` one with the cryptography extensions (not Raspberry
Pi 4 and older): see the [full list](docs/install.md#platform-support).

| OS      | Shells                                                                 | Sandbox for shell commands                                                      |
| ------- | ---------------------------------------------------------------------- | ------------------------------------------------------------------------------- |
| Linux   | `bash` and POSIX `sh` (`bash` default)                                 | Landlock                                                                        |
| macOS   | `bash` and POSIX `sh` (`bash` default)                                 | Seatbelt                                                                        |
| Windows | Git Bash and Windows PowerShell (Git Bash default; never WSL's `bash`) | Low integrity in `read` mode; unconfined in `write` mode, with a session notice |

`--sandbox none` (`--yolo`) turns the sandbox off, and `jail` mode has no shell
at all. A sandbox flag also overrides the mode a profile declares, except the
built-in `prisoner`'s jail: see [precedence](docs/sandbox.md#precedence).

Details: [`docs/install.md`](docs/install.md#platform-support) and
[`docs/sandbox-guide.md`](docs/sandbox-guide.md#sandbox).

## Building

```bash
cargo build --release --locked -p hrdr   # → target/release/hrdr
```

Needs Rust 1.99 or newer (edition 2024).

## Documentation

Full index: [`docs/README.md`](docs/README.md).

User guides: [installation](docs/install.md), [CLI](docs/cli.md),
[TUI](docs/tui-guide.md), [commands and skills](docs/commands-guide.md),
[providers](docs/provider-setup.md), [configuration](docs/configuration.md),
[status line](docs/status-line.md), and
[remote control](docs/remote-control.md).

Design and project records: [architecture](docs/architecture.md),
[messaging](docs/messaging.md), [testing](docs/testing.md),
[release](docs/release.md), [plans](docs/plan/README.md) and
[open work](docs/backlog/README.md).

## Sponsoring

Help fund hrdr's development through
[GitHub Sponsors](https://github.com/sponsors/mxaddict).

## Acknowledgments

- **[infr](https://github.com/kryptic-sh/infr)** and
  **[llama.cpp](https://github.com/ggml-org/llama.cpp)** — local
  OpenAI-compatible servers hrdr runs against.
- **[hjkl](https://github.com/kryptic-sh/hjkl)** — vim editor and themes for the
  TUI.
- **[hudr](https://github.com/kryptic-sh/hudr)** — status-line rendering and
  overrides.
- **[models.dev](https://models.dev)** — model context-window and pricing
  catalog.

## License

[MIT](LICENSE)
