# 13 — ACP providers & models in `hrdr`

Status: **planned** (recorded 2026-12-16). Independent of
[12 — Remote control hub](12-remote-control.md): any ACP agent is selectable as
a regular provider/model inside normal `hrdr`, and automatically inherits the
TUI, headless mode, transcripts, peer messaging, and `/remote-control`.

## Goal

Let users select providers and models backed by **Agent Client Protocol (ACP)**
agents — Antigravity (`agy acp`), OpenCode (`opencode acp`), Gemini CLI
(`gemini --acp`), Claude Code (`@agentclientprotocol/claude-agent-acp`), Codex
(`@agentclientprotocol/codex-acp`), or any custom ACP binary — directly from
normal `hrdr` (`--model`, `/model`, `config.toml`), indistinguishable from a
built-in LLM provider session.

## Why this is separate from `hrdr hub`

- **First-class local experience:** choosing an ACP agent/model is useful in
  everyday local `hrdr` sessions even if you never run `hrdr hub`.
- **Single surface for every harness:** because the ACP agent runs inside a
  normal `hrdr` session, it automatically gets `hrdr`'s TUI, `Mailbox`,
  transcript persistence, peer messaging (with real wake and binary
  attachments), and `/remote-control` for free — no per-harness hub plugins
  needed.
- **ToS-compliant Gemini path:** driving unmodified `agy acp` / `gemini --acp`
  directly satisfies Path B in [backlog.md](../backlog.md) for Gemini.

## Supported ACP agents & provider auth policy

Providers that restrict consumer OAuth tokens in third-party harnesses (Claude
Code, Antigravity/`agy`, Gemini) use **ACP + direct API keys only** — never
direct third-party OAuth. Only providers whose ToS permits direct OAuth (such as
ChatGPT/Codex) use direct OAuth in `hrdr`.

| Agent / Provider    | ACP command (preset)                                    | Direct API / OAuth in `hrdr`                                                                       |
| ------------------- | ------------------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| Antigravity (`agy`) | `agy acp` (`agy`)                                       | ACP only (no third-party OAuth)                                                                    |
| Gemini CLI          | `gemini --acp` (`gemini-acp`)                           | ACP (or direct API key; no third-party OAuth)                                                      |
| Claude Code         | `claude-agent-acp` (`claude-acp`)                       | Direct `ANTHROPIC_API_KEY` + ACP (no third-party OAuth)                                            |
| Codex / ChatGPT     | `codex-acp` (`codex-acp`)                               | Direct OAuth (`chatgpt://`/`codex://`) + `OPENAI_API_KEY` + ACP                                    |
| OpenCode (Zen & Go) | `opencode acp` (`opencode-acp`)                         | Direct `OPENCODE_API_KEY` (`zen://`, `go://`) + ACP                                                |
| Command Code        | `cmd acp` / `cmdc acp` (`command-code-acp`)             | Direct `COMMAND_CODE_API_KEY` (`https://api.commandcode.ai/provider/v1`) + ACP (`cmd login` OAuth) |
| Custom              | Any configured `[providers.<name>]` with `kind = "acp"` | User-configured                                                                                    |

## Architecture

1. **ACP provider config & model discovery (`crates/hrdr-agent`):**
   - Configure ACP providers in `config.toml` (e.g., `[providers.<name>]` with
     `kind = "acp"`, `command`, `args`, optional `env`) plus built-in presets
     for detected installed binaries (`agy`, `opencode`, `gemini`,
     `claude-agent-acp`, `codex-acp`).
   - Query available models / modes during ACP `initialize` / session setup so
     ACP providers and their models show up alongside normal providers in
     `--model <provider://model>` and `/model`.
2. **ACP stdio client (`crates/hrdr-agent`):**
   - Spawns the ACP subprocess over `stdio` JSON-RPC (no shell interpolation,
     clean shutdown and `kill_on_drop(true)`).
   - Maps `hrdr`'s `Mailbox` (`Envelope::user`, `Envelope::peer`), cancel, and
     permission/`ask` replies onto ACP requests.
   - Maps ACP session updates (streaming text deltas, reasoning, tool calls,
     diffs, permission prompts, turn completion, usage if reported) onto
     `hrdr`'s `AgentEvent` stream and transcript log.
3. **Session lifecycle & isolation:**
   - Respects `hrdr`'s working directory, transcript persistence, and peer
     messaging identity (`Harness` set appropriately when backed by an ACP
     agent).
   - Tested with an in-repo fake ACP stdio server (no real external binaries
     required in CI).

## Phased plan

1. **ACP stdio transport & protocol client.** JSON-RPC 2.0 over stdio
   (`initialize`, session create/resume, `prompt`, `cancel`, streaming updates,
   permission callbacks) with bounded framing and fake-server tests.
2. **Provider & model picker integration.** Expose configured/detected ACP
   agents in `--model` and `/model` so users can switch between direct API
   providers and ACP agents seamlessly.
3. **TUI, transcript & messaging integration.** Stream ACP events through the
   normal `AgentEvent` pipeline, persist transcripts cleanly, and ensure peer
   messages and `/remote-control` commands drive ACP-backed sessions identically
   to native ones.
