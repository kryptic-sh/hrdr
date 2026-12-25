# Config include support and default `hrdr.local.toml` override

Raised 2026-12-25.

**Open:** `config.toml` mixes portable user preferences (`model`, `statusbar`,
etc.) with machine-specific settings (such as `[hub]` hostnames, keys, and
fingerprints), which prevents adopting `config.toml` into a public dotfiles repo
without leaking machine-local state.

**What it takes:**

- Add explicit `include` support in `config.toml` (e.g. a string or list of
  paths resolved relative to the config directory, with cycle detection and
  deterministic merge precedence where later includes / the parent file follow a
  documented override order).
- Automatically load `hrdr.local.toml` beside `config.toml` (when present) as a
  default machine-local override so shared settings can be tracked in dotfiles
  while machine-specific tables like `[hub]` stay untracked in
  `hrdr.local.toml`.
- Add unit tests for explicit includes, missing optional `hrdr.local.toml`,
  precedence/deep-merging of tables, and include-cycle rejection, and document
  the behavior in `docs/` and `README.md`.
