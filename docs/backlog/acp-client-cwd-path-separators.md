# ACP client session `cwd` carries host path separators

2027-01-02

When hrdr is the ACP **client** (a `kind = "acp"` provider or a built-in `*-acp`
preset), the `cwd` it sends in `session/new`, `session/load` and
`session/resume` is `cwd.to_string_lossy()` — the host's own separators
(`crates/hrdr-agent/src/acp/mod.rs`, the three `session_new_with_options` /
`load` / `resume` param builders). On Windows that sends `C:\repo\project` where
the ACP protocol's examples and most agents use forward slashes, and the agent
may then compare the string against its own normalised cwd and report a path
mismatch.

The server side is already normalised: `tool_call.locations` and tool titles go
through `hrdr_tools::display_path` with the client's `unix_style_paths`
(`crates/hrdr-agent/src/acp/server/translate.rs`, fixed in `b0fe41b` for
v0.41.0).

What it would take: render the client-side `cwd` the way the server side does
(`hrdr_tools::display_path(cwd, true)` or the platform's own form, whichever the
ACP spec's `cwd` wants — check `agentclientprotocol.com/protocol/v1/` first and
match it), and a test that pins the Windows-shaped input on every platform. No
owner decision: it is a protocol-correctness fix like the `locations` one.

Evidence: `crates/hrdr-agent/src/acp/mod.rs` (`SessionNewParams`,
`SessionLoadParams`, `SessionResumeParams` construction);
`crates/hrdr-tools/src/presentation.rs` (`display_path`).
