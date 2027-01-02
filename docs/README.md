# hrdr docs

The index of everything under `docs/`. The root [`README.md`](../README.md) is
the landing page (quickstart, highlights, provider summary and links); the user
guides below hold installation, CLI, TUI, configuration and feature guides, and
the reference pages hold design notes and project bookkeeping.

## How these docs are organized

The shared rules are in [AGENTS.md](../AGENTS.md). hrdr's own pointers: this
file is the index, the user guides and reference pages are listed below, and the
plans and open work are linked at the end of this index.

## User guides

- [install.md](install.md): How to install hrdr, companion tools, and supported
  platforms.
- [screenshots.md](screenshots.md): The terminal UI and the hub PWA, with their
  screenshots in `docs/images`.
- [status-line.md](status-line.md): Status bar modes, hudr overrides, and custom
  status-line commands.
- [lsp.md](lsp.md): Post-edit language-server diagnostics, modes, and
  configuration.
- [hooks.md](hooks.md): Post-edit file hooks and agent lifecycle hooks.
- [guardrails.md](guardrails.md): Built-in and user-defined command and file
  guardrails.
- [sandbox-guide.md](sandbox-guide.md): Sandbox modes, filesystem confinement,
  and dependency caches.
- [configuration.md](configuration.md): Context, caching, sampling, cost, goal,
  idle, ask and hub server settings.
- [remote-control.md](remote-control.md): Using and deploying hrdr hub for
  browser remote control.
- [memory.md](memory.md): Durable agent memory scopes, storage, tools, and
  settings.
- [subagent-guide.md](subagent-guide.md): Sub-agent profiles, agent files, and
  running as an agent.
- [mcp.md](mcp.md): Connecting Model Context Protocol servers and their tools.
- [mcp-server.md](mcp-server.md): `hrdr mcp` stdio MCP server, its nine session
  tools, protocol details, safety notes and the coder/reviewer workflow.
- [acp-agent.md](acp-agent.md): `hrdr acp` ACP v1 stdio agent server: methods,
  capabilities, trust rules and logging.
- [provider-setup.md](provider-setup.md): Model endpoints, provider presets,
  credentials, and ACP agents.
- [tui-guide.md](tui-guide.md): TUI input, keybindings, slash commands, themes,
  and terminals.
- [commands-guide.md](commands-guide.md): Custom commands and Agent Skills:
  discovery and usage.
- [cli.md](cli.md): Command-line examples, directory trust, and request logging.

## Reference

- [agents.md](agents.md): what a parent is told about a running sub-agent, and
  sub-agent behaviour that looks like a bug and is deliberate.
- [architecture.md](architecture.md): crate ownership, the terminal-only
  frontend, threading, the transcript model, the no-migration-before-1.0 rule
  (except adopting old per-cwd folders), and the refactors and dedups already
  declined.
- [audits.md](audits.md): what each dated correctness, security, tidy and
  performance review traced and cleared, and what it covered.
- [commands.md](commands.md): slash commands, `:commands` and Agent Skills.
- [compaction.md](compaction.md): the constraints and decisions behind context
  compaction.
- [hub.md](hub.md): the hub PWA's stack, the API's offline behaviour and the
  hub's known limitations.
- [known-issues.md](known-issues.md): faults met here that we cannot fix
  ourselves.
- [messaging.md](messaging.md): session messaging, covering discovery, local and
  cross-machine delivery, signing and trust tiers, and the harnesses it bridges.
- [nurture.md](nurture.md): nurture GitHub watches: the state format, event
  table, rate-limit and backoff rules, the layered `nurture` skill and the
  declined ideas.
- [peer-comparison.md](peer-comparison.md): hrdr against codex, hermes-agent,
  opencode and pi: outliers, gated ideas, leads to keep and declined features.
- [performance.md](performance.md): measurements, optimizations in place and
  optimizations declined.
- [prompt.md](prompt.md): decisions and observations about the system prompt.
- [providers.md](providers.md): provider behaviour: streaming, retries, caching,
  attachments and vendor-doc facts.
- [release.md](release.md): the CI and release pipeline and how it is protected.
- [sandbox.md](sandbox.md): what the sandbox confines, its backends, lessons and
  accepted risks.
- [security.md](security.md): hardening notes, the trust gate, guardrails and
  instruction surfaces.
- [sessions.md](sessions.md): session persistence, locks, accounting and naming.
- [speech.md](speech.md): parked speech design and licensing research for
  text-to-speech and speech-to-text.
- [testing.md](testing.md): test-writing rules and traps, known flakes, CI
  know-how and stated coverage gaps.
- [tools.md](tools.md): tool interface shapes, tool behaviour decisions and
  declined tool designs.
- [transcript-core.md](transcript-core.md): which transcript behaviour lives
  where, the shared core's shape, and the WebAssembly, CSP and artifact
  measurements behind it.
- [tui.md](tui.md): TUI behaviour by design, vim hosting, and terminal-specific
  diagnoses.
- [usage.md](usage.md): where usage, cost and quota figures come from, what each
  provider and ACP agent exposes, and the decisions and declined sources.

## Plans and backlog

- [plan/README.md](plan/README.md): the phase plans, one file per phase, in
  build order, with each one's status.
- [backlog/README.md](backlog/README.md): open work, one file per item.
