# Whether an undecodable stream event is retried depends on what it quotes

Raised 2026-12-29, by reading, not reproduced.

**Open:** when an event of a model's stream cannot be decoded, since it is not
valid JSON or has another shape, the client fails with "decoding stream event:
…" and quotes the start of the event. That error has no type, so `is_transient`
searches its whole text for words such as "connection" or "reset". If the model
was just writing one of them, the request is sent again, and a failed turn goes
on the timer of
[starting a failed turn again](../providers.md#starting-a-failed-turn-again).
Otherwise neither happens.

**What it takes:** a `ChatError` with a fixed kind for that failure, and the
decision which: `Transient` fits an event that was cut or garbled on the way,
`Other` one that the server always sends so. A test with such a word in the
quoted event.

**Evidence:** `decoding stream event` in `client/stream.rs`, `anthropic.rs` and
`codex.rs` of `crates/hrdr-llm/src`; `is_transient` in
`crates/hrdr-llm/src/retry.rs`.
