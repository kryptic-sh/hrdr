# Delegating prompt tells a main agent to message without the messaging tools

2026-12-31.

**Open:** `delegate.md` is rendered on `can_delegate` alone
(`crates/hrdr-agent/src/prompt.rs`), not on messaging being enabled. A main
agent with `narrowing.no_messaging` (MCP/headless owner) still gets `agent` and
`models`, so `can_delegate` is true, but `session_message` / `session_list` are
not registered (`agent_impl/construction.rs`); the delegation guidance and its
status-reply bullet still tell it to call `session_message`.

**What it takes:** gate the messaging-dependent parts of `delegate.md` on the
messaging tools being held, or make the guidance conditional in the rendered
prompt, and cover the no-messaging delegating main with a prompt test.
