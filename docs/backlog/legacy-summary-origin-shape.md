# A unit `MessageOrigin::Summary` cannot load as the current newtype variant

2027-01-01

`349feec` added `MessageOrigin::Summary` as a unit variant and a later commit
(`e685a7f`, "report a compaction's trigger and cache saving") gave it a payload
(`Summary(CompactionReason)`). A session file written in that window carries a
bare `"origin":"Summary"` and now fails to deserialize with
`invalid type: unit variant, expected newtype variant`.

`#[serde(alias = "…")]` cannot fix a shape change; it needs a custom
deserializer that accepts the bare string and fills a default reason. No such
file exists on this machine today (origins on disk: `Tool` ×230, `Nudge` ×53,
`Peer` ×18, `Steering` ×7 — the `Steering` ones fixed by the alias slice), so
this is a risk for older files on other machines.

Found while doing the removed-variant aliases
(`docs/backlog/legacy-origin-variant-aliases.md`, now closed). The broader sweep
of every persisted enum for removed variants or changed shapes was out of scope
then and is still open.

## What it would take

- A deserializer for `MessageOrigin` (or a `Summary` alias wrapper) accepting
  both the bare `"Summary"` and the `{"Summary": …}` object, defaulting the
  reason; a test loading the bare spelling.
- Sweep the other persisted enums/types in `crates/hrdr-llm`,
  `crates/hrdr-agent` and `crates/hrdr-transcript` for removed variants and
  unit↔payload changes against their git history, and fix or record each.
