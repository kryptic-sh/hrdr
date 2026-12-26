# Four prompt rules that would have caught review findings

Raised 2026-12-24, from the findings of that day's reviews.

**Open:** four rules for the built-in agents' prompts, to add in one batch:

- **Reviewer:** check that each new test fails without its guard under the real
  defaults and config in effect.
- **Coder:** drop a crate from `Cargo.toml` when its last use goes (CI runs
  `cargo machete`).
- **Coder:** never compare a raw path with a canonicalized one in a test: macOS
  resolves `/var` to `/private/var`, and Windows adds `\\?\`.
- **Coder:** when adding a cap to one reader, check the sibling readers that
  follow the same pattern.

**What it takes:** find the template that owns each rule
(`crates/hrdr-agent/src/templates/`), word it for any project rather than for
hrdr's own tools, and pin it in the prompt tests; see [prompt.md](../prompt.md).
The second and third may belong in this repository's AGENTS.md instead, if they
only hold for Rust.

**Evidence:** none of the four was in the templates on 2026-12-26.
