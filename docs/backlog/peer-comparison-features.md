# Which peer-comparison features to build

Raised 2026-10-15.

**Open:** none is a fix; each is a product choice: parsing shell commands
instead of regex guardrails, runtime tool descriptions, per-model behaviour as
data, deferred tool loading, one permission evaluator, per-call escalation, a
"something changed" channel and session env vars for shell commands (default
off). Each is gated on the trigger recorded in
`docs/peer-comparison.md#ideas-gated-on-a-trigger`.

**What it takes:** the owner picks which, if any, to pursue; the rationale,
triggers and trade-offs are in the doc. Session search, prompt introspection and
the truncation-cap experiment have their own open items.

**Options:** pick any of the listed features, or none now.

**Recommendation (not an answer):** none now — each is gated on a trigger
recorded in `docs/peer-comparison.md#ideas-gated-on-a-trigger` and none is a
fix.

**Evidence:** `docs/peer-comparison.md#ideas-gated-on-a-trigger`.
