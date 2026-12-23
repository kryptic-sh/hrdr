# Session search is missing

Raised 2026-07-27.

**Open:** sessions live at `sessions/<cwd-slug>/<name-slug>.json`,
zstd-compressed once idle, with `list_sessions()` but no index — cross-project
recall means walking every slug directory and decompressing every archive. "What
did we decide about the delegation retry backoff three weeks ago?" is
unanswerable.

**What it takes:** the honest smaller version is grepping the current project's
slug directory with lazy decompression; no FTS engine. Detail in
`docs/peer-comparison.md#session-search-and-prompt-introspection`.
