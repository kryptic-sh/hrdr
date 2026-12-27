# Config ping lost when the event queue is full

Raised 2026-12-27.

**Open:** the config watch pings the TUI with `try_send`; with `TUI_EVENT_CAP`
messages queued the ping is lost, and the poller in `hrdr_app::watch_config` has
already taken the new stamp, so the edit is applied only with the next event or
`/reload`. Never seen.

**What it takes:** a flag that the loop looks at, or a stamp that only advances
once the ping went out.
