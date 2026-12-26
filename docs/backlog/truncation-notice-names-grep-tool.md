# The truncated-output notice names a tool most sessions lack

2026-12-26.

**Open:** when a tool's output is cut, the notice in
`crates/hrdr-tools/src/output.rs` tells the model to `read` the saved file "or
`grep` it (pattern + path)". The built-in `grep` tool exists only in `jail` mode
(`JAIL_ONLY_TOOLS` in `crates/hrdr-tools/src/registry.rs`); everywhere else the
model searches through `shell`. A model that follows the notice calls a tool it
does not have.

**What it takes:** word it so that it holds in every mode, or pick the wording
by the tools the agent has. Check the other notices and tool descriptions for
the same, and add a test that a notice names only tools the agent holds.
