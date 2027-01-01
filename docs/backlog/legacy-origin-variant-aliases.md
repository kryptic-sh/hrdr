# Removed `MessageOrigin` variants break old session files on read

2027-01-01

`MessageOrigin` lost its `Steering` and `BackgroundResult` variants in `349feec`
(`refactor: settle MessageOrigin on four variants`) without serde aliases. A
session or run-snapshot file written before it carries `"origin":"Steering"`,
and reading it now fails with
`unknown variant 'Steering', expected one of 'User', 'Peer', 'Note', 'Nudge', 'Tool', 'Summary'`
(`crates/hrdr-llm/src/types.rs`).

Found on 2027-01-01 by parsing every session file under the local sessions root:
4 subagent snapshots of a session from another project failed this way. A
resumed session shows those runs' history as gone.

## What it would take

- Alias the old names onto the variants that replaced them: `Steering` is the
  user talking (`User`), `BackgroundResult` is a tool-produced message (`Tool`).
- A test loading a message written with each old spelling and asserting the
  migrated origin.
- Sweep the other persisted enums for the same loss — a removed or renamed
  variant without `#[serde(alias = "…")]` — and check the rule in
  `docs/sessions.md` ("Persistence format") covers variants as well as field
  types.
