# Prompt introspection is missing

Raised 2026-07-27.

**Open:** hrdr has the estimators and a context gauge but no category
attribution and no way to dump the assembled prompt (grep found no
`prompt-size`/`context_breakdown`). Add category attribution or a way to dump
the assembled prompt; report bytes and labelled estimates, not a
percentage-of-window pie chart (`char/4` invites false precision).

**What it takes:** an introspection surface plus tests; rationale in
`docs/peer-comparison.md#session-search-and-prompt-introspection`.
