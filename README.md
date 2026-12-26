# hrdr

[![CI](https://github.com/kryptic-sh/hrdr/actions/workflows/ci.yml/badge.svg)](https://github.com/kryptic-sh/hrdr/actions/workflows/ci.yml)

**Herder** — a fast, agentic coding harness for OpenAI-compatible models.

hrdr drives a model through native tool calls to complete software-engineering
tasks in a terminal. It is provider-agnostic: point it at any
`/v1/chat/completions` endpoint — [`infr`](https://github.com/kryptic-sh/infr),
OpenAI, llama.cpp, OpenRouter — and it streams tokens and runs tools until the
job is done.

hrdr runs a native shell tool for the platform it is on, offering every
supported shell the machine has and letting the model pick one per command.
`bash` is the default everywhere. On Windows that is **Git Bash**, found on
`PATH` or next to the installed Git (never the WSL `bash.exe` launcher), with
**Windows PowerShell** (`powershell.exe -NoProfile -NonInteractive -Command`)
offered beside it and used as the default when Git Bash is absent. POSIX `sh` is
offered beside `bash` on Linux and macOS, and is the default where there is no
`bash`; on Windows, Git's `sh` is the same bash, so it is only that fallback.

> Active development. The agent loop, adaptive tool set, sub-agents, sessions,
> config hot-reload, and a rich TUI are in place. hrdr connects to any running
> OpenAI-compatible endpoint — a hosted provider or a server you run yourself
> ([`infr`](https://github.com/kryptic-sh/infr), llama.cpp, vLLM, …). See the
> roadmap for what's next.

`hrdr run` exit codes (`run_exit` in `apps/hrdr/src/run_exit.rs`), also shown by
`hrdr run --help`:

| Code | Meaning                                                                                                                                                  | `--json`                   |
| ---- | -------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------- |
| 0    | success                                                                                                                                                  | `done.reason: "completed"` |
| 1    | a `user_prompt` hook blocked the prompt                                                                                                                  | `error.kind: "other"`      |
| 2    | argument parsing error, printed by clap; no JSON event                                                                                                   | —                          |
| 3    | tool-round limit reached (`--max-steps`)                                                                                                                 | `done.reason: "max_steps"` |
| 4    | cost cap reached (`max_cost`)                                                                                                                            | `error.kind: "max_cost"`   |
| 5    | provider/model error (model, request, auth) and any other failure during the run                                                                         | `error.kind: "provider"`   |
| 6    | config or usage error, including `hrdr run` refusing an untrusted working directory and a cost cap that cannot be enforced because the model is unpriced | `error.kind: "config"`     |

On `--json`, the opening input is `{"type":"prompt","text":…}` (later queued
input is `{"type":"steer",…}`), every failure from the run emits an `error`
event with its `kind` (including pre-run config errors and a `user_prompt` hook
block; argument parsing errors are clap's own and print no event), and the
cost-cap message is reported once with the status line's cost formatting. While
`hrdr run` waits on active background sub-agents, it emits a `notice` event
every 30 s naming the elapsed wait and active sub-agents (`[waiting …]` on
stderr in default mode; suppressed by `--quiet` without `--json`).

### Session messaging

`hrdr` sessions can discover and exchange cryptographically signed messages with
each other — on the same machine over kernel-authenticated `local_ipc` (enabled
by default), between delegated sub-agents via explicit `agent_peer_access`
grants (with observational `PeerRelayed` notices on the main transcript), across
machines over TCP + mutual Noise IK (`peer_listen_addr` / `[[peers]]`, with
automatic single-port leader election, two-source discovery, durable 30-day
offline outbox, and SHA-256-verified chunked binary attachments up to 10 MiB per
file / 20 MiB total), and across harnesses (`hrdr`, Claude Code, Codex, and
antigravity `agy`) via `hrdr __peer mcp` / `list` / `send` / `drain`.

Agents list peers with `session_list` and send messages (and optional
`attachments`) with `session_message`: a main agent can reach its own sub-agents
(plain orchestrator instruction) and other main sessions, while a sub-agent can
message its own main agent and (with `agent_peer_access`) its siblings. Headless
`hrdr run` sessions register for local IPC while their turn runs so peers can
message them mid-task (remote `[[peers]]` transport is TUI-side). Verified peer
messages are framed with their verified-agent-message marker and
trust-but-verify wording — never treated as human input or allowed to approve
guardrails; external tool/web content stays on the fully untrusted wrapper.

Turn local messaging off with `session_messaging = false` in config or
`$HRDR_SESSION_MESSAGING=0`, or scope local discovery with `$HRDR_IPC_DIR`. See
[docs/messaging.md](docs/messaging.md) for the full configuration reference,
cross-machine pairing, attachment bounds, cross-harness adapters, and security
model.

## Status / roadmap

- [x] OpenAI client (streaming + tool calls) + agent loop
- [x] Adaptive tool set (files, `fetch`/`search`, presence-aware shell + grep)
      with live output streaming
- [x] TUI: markdown + syntax-highlighted code, diffs, `@file`, slash commands,
      search/goto, timestamps, configurable status bar, themes
- [x] Sessions (auto-save + auto-resume per cwd), `AGENTS.md` project
      instructions
- [x] Network retry + auto-compact on overflow
- [x] Config file with persistence + OS-level hot-reload
- [x] Cross-platform CI (Linux/macOS/Windows)
- [x] Provider-agnostic: presets (zen/openai/openrouter/claude/local) + custom
      `[providers.*]` at any endpoint; bring your own OpenAI-compatible server
- [x] hjkl deps via crates.io registry pins (standalone CI)
- [x] Shared UI-agnostic core (`hrdr-app`): one implementation of every slash
      command, sessions, status bar, and transcript model
- [x] Release pipeline: 7-target binaries, GitHub Releases, crates.io, AUR,
      Homebrew, Scoop, Alpine
- [x] MCP client (stdio + Streamable-HTTP + legacy HTTP+SSE) — `[[mcp]]`
      servers' tools, resources, and prompts join the set
- [x] OS sandbox, on by default: a path guard on the file tools plus
      kernel-confined shell children (Landlock on Linux, Seatbelt on macOS; on
      Windows only in `read` mode), so on Linux and macOS a write agent — main,
      delegated or revived — can only write under its own working directory;
      `--no-sandbox` opts out
- [x] LSP diagnostics feedback: post-edit errors from the file's language server
      (presence-aware, lazy-spawned, session-warm) ride back with the tool
      result — see [LSP diagnostics](docs/lsp.md#lsp-diagnostics)

## License

MIT
