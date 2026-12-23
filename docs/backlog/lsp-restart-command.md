# LSP `auto` recovery and a `/lsp restart` command

Raised 2026-12-12; decided 2026-12-23: add `/lsp restart`; `auto` stays as it
is.

**Open:** LSP `auto` recovers a degraded server only after an idle sweep; a
server that wedges and is reached by an edit before the sweeper removes it is
retired as `Failed` for the session, exactly as under `on`. Decided: `auto`
stays; add a `/lsp restart` command so a stuck server can be retried explicitly.
The mode docs already say so.

**What it takes:** the `/lsp restart` command and tests; wording in `lsp.rs`
docs.
