# A peer handoff asks for a receipt only, and the messaging prompt does not say so

2027-01-02, raised from the memory `peer-handoff-only-receipt-needed`.

**Open:** when one session hands an issue or a finding to another session
(`session_message`), the memory-worthy habit is to ask only whether it got the
message — the receiving session needs send no follow-up about what it does with
it. `crates/hrdr-agent/src/templates/messaging.md` covers addressing, trust
tiers and the "do not edit another session's tree" rule, but not this.

**What it would take:** a line in `messaging.md`: a handoff message says what
the other session needs and asks for a receipt (that it arrived), not for
progress; the rest is between the user and that session.

**Evidence:** memory `peer-handoff-only-receipt-needed` (global);
`crates/hrdr-agent/src/templates/messaging.md`.
