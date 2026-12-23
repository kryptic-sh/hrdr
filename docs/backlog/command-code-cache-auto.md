# Command Code cache-auto

Raised 2026-12-18.

**Open:** `resolve_cache_mode` / `is_anthropic_native` detect Anthropic by host
only, so Command Code's Claude models (`detect_backend_for_model` →
`Backend::Anthropic`) do not auto-enable prompt caching; explicit
`prompt_cache = "on"` works. Decide whether auto caching should follow the
backend/model rather than the host.

**What it takes:** decision, then routing/test change in `config/providers.rs`
and request backend selection.

**Evidence:** `resolve_cache_mode`
(`crates/hrdr-agent/src/config/providers.rs`); comment there says detection is
host-only.
