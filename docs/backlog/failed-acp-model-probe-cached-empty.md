# A failed ACP model probe is cached as “no models”

Raised 2026-12-23.

**Open:** `spawn_acp_model_probe`
(`crates/hrdr-tui/src/app/commands/model_catalog.rs`) turns every error into an
empty list, and a provider in `acp_model_cache` is never probed again until a
config reload or restart, so an ACP agent that was missing or slow once stays
hidden from `/model`. Cache successes only, or retry a failure when the picker
opens.

**What it takes:** change the cache result handling and add a test.
