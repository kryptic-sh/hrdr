# Language Server Protocol (LSP)

Post-edit language-server diagnostics, modes, and configuration.

## LSP diagnostics

Post-edit diagnostics are **off by default**. `[lsp] mode` picks the policy:

- `off` (default) — no language servers at all, no diagnostics.
- `auto` — a language's server starts on its first edit and is stopped after
  `idle_secs` (default 300, `0` = never) without a diagnostics request, then
  starts again on the next edit. A session pays for a server only while it is
  editing that language. That restart is also the retry path: a server that
  degraded and was then stopped by the idle sweep is replaced by a fresh process
  on the next edit, where `on` keeps a failed server's `failed` status for the
  rest of the session.
- `on` — the project's main servers are pre-warmed at session start (detected
  from root manifests — `Cargo.toml`, `package.json`, `go.mod`,
  `pyproject.toml`, …) and stay up for the session, so indexing-heavy servers
  like rust-analyzer overlap their warm-up with your first prompt instead of
  missing the first edit's diagnostics.

The old on/off spelling still works: `[lsp] enabled = true` / `$HRDR_LSP=1` mean
`mode = "on"`, and `false` / `0` mean `mode = "off"`. `mode` and `enabled`
together are accepted only when they agree; `enabled` cannot express `auto`, so
`enabled = true` with `mode = "auto"` is refused at startup. `$HRDR_LSP_MODE`
and `$HRDR_LSP_IDLE_SECS` are the new env spellings.

When the effective sandbox mode is `jail`, no language server is built or
started, whatever `mode` says: `on` does not pre-warm, and `auto` could not
start one anyway because a jailed agent holds only read-only tools. See
[docs/sandbox.md](sandbox.md#jail).

After `edit`/`write`/`replace` mutate a file, its language server checks the
result and any **errors** ride back to the model appended to the tool result — a
wrong edit is caught in the same round it was made, not at the next build.
Warnings and hints are dropped (signal over lint noise).

It's presence-aware, like the rest of the tool set: a server only spawns if its
binary is on PATH (shared with delegated sub-agents). `/doctor` shows each
server's status. Built-ins: `rust-analyzer` (.rs), `typescript-language-server`
(.ts/.tsx/.js/…), `pyright-langserver` (.py), `gopls` (.go), `clangd`
(.c/.cpp/…). Diagnostics run on what's actually on disk — after any formatter
hooks. Each edit waits at most `wait_secs` (default 2 s) for the server; a slow
or dead server degrades to "no diagnostics", never to a failed edit. Files
outside the workspace the servers were initialized against — temp-dir scratch
files, for one — are deliberately skipped rather than left to server-dependent
behavior.

```toml
[lsp]
mode = "off"     # "off" (default) | "auto" | "on"
idle_secs = 300  # auto mode: stop a server after this long unused (0 = never)
wait_secs = 2    # per-edit diagnostics wait (0 skips it)

# Custom servers are consulted before the built-ins:
[[lsp.servers]]
command = "zls"
extensions = ["zig"]
# Optional server settings, sent as LSP `initializationOptions`:
# initialization_options = { enable_build_on_save = true }
```

The built-in rust-analyzer is started with
`initializationOptions = { cargo = { targetDir = true } }` so it builds under
`target/rust-analyzer/` instead of contending with the `cargo` the model runs in
`shell` over one `target/` lock.

The same warm servers used to back three model tools — `definition`,
`references` and `rename` — and those are **gone**. Across 139 stored
transcripts they were called twice in 9,350 tool calls: available and ignored,
which is the only usage figure worth acting on (that a tool the model was handed
gets called measures availability, not need). The models reached for `grep` and
`shell` instead. The diagnostics feature is untouched and is the valuable half:
it runs on every edit, through the same warm servers, and needs no tool of its
own.
