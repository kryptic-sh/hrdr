# Key the `reasoning_content` replay on the field

Raised 2026-12-21.

**Open:** replay `reasoning_content` for any provider that streams it, not on
DeepSeek's host or model name (`Client::body_json` /
`replays_reasoning_content`). The slice must keep one model's reasoning from
reaching another model's API after a mid-session switch, which needs the
producing endpoint recorded on the message; that design is part of the slice.

**What it takes:** field-presence keying plus producing-endpoint tracking on
`ChatMessage`; see `docs/providers.md#reasoning-replay-diagnosis`.
