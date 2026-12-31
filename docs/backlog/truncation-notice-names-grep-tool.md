# The truncated-output notice still assumes `read` and a search path

2026-12-26; rewritten 2026-12-31.

**Open:** the overflow notice in `crates/hrdr-tools/src/output.rs`
(`OVERFLOW_READ_HINT`, `overflow_hint`) now names only `read` and says "search
it" without naming a tool — the built-in `grep` is jail-only (`JAIL_ONLY_TOOLS`
in `crates/hrdr-tools/src/registry.rs`), so the old wording sent a shell session
at a tool it never held. Two cases the neutral wording cannot know, because no
tool set reaches the truncation helpers:

- an explicit `tools:` allow-list that omits `read`: the notice still tells the
  model to `read` the saved file.
- a non-jail profile with no shell registered (no shell on `PATH`, or `shell`
  pruned from the allow-list): the agent has neither the `grep` tool nor a
  shell, so "search it" names no way to search.

**What it takes:** pick the wording by the tools the agent actually holds. The
registry is not reachable from the truncation helpers, so the held set (or a
search hint) would have to travel through `ToolContext` or the `truncate_saved`
/ `overflow_hint` calls, which every tool that spills output — `shell`, `grep`,
`fetch`, `memory_view`, `command`, `skill` — would pass down.

**Covered:** `the_overflow_notice_names_only_tools_the_agent_holds` in
`crates/hrdr-tools/src/output.rs` checks the rendered notice and `fetch`'s
`max_chars` description against the two mode profiles the agent's registry
starts from; allow-listed profiles are not covered.
