# hrdr docs

The index of everything under `docs/`. Install steps, configuration and usage
are in the root [`README.md`](../README.md); these pages are the deeper
reference and the project's own bookkeeping.

## How these docs are organized

The shared rules are in [AGENTS.md](../AGENTS.md). hrdr's own pointers: this
file is the index, the reference pages are listed below, the plans are in
[plan/README.md](plan/README.md), and open work is in
[backlog/README.md](backlog/README.md).

## Reference

- [agents.md](agents.md): what a parent is told about a running sub-agent, and
  sub-agent behaviour that looks like a bug and is deliberate.
- [architecture.md](architecture.md): crate ownership, the terminal-only
  frontend, threading, the transcript model, no migration before 1.0, and the
  refactors and dedups already declined.
- [audits.md](audits.md): what each dated correctness, security, tidy and
  performance review traced and cleared, and what it covered.
- [commands.md](commands.md): slash commands, `:commands` and Agent Skills.
- [compaction.md](compaction.md): the constraints and decisions behind context
  compaction.
- [hub.md](hub.md): the hub PWA's stack, the API's offline behaviour and the
  hub's known limitations.
- [messaging.md](messaging.md): session messaging, covering discovery, local and
  cross-machine delivery, signing and trust tiers, and the harnesses it bridges.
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
