use super::env::env_model_spec_result;
use super::*;

/// What config.toml and the environment NAMED for the model identity — ONE key
/// each, as [`ModelSpec`]s, **lowest precedence first** (config.toml, then
/// `$HRDR_MODEL`), for the ONE caller that needs them: the CLI startup edge, which
/// applies them in order onto the identity in effect and layers its own `--model`
/// on top (see the identity edge in `main.rs`).
///
/// They are a list, not one value, because they *compose*: a config naming
/// `openrouter://deepseek-chat` and a `$HRDR_MODEL=kimi-k2` mean "kimi-k2, on
/// openrouter" — a bare id rides on whatever provider is in effect, and only a
/// `provider://model` moves the provider.
///
/// [`AgentConfig::load`] has already applied both onto [`AgentConfig::model`]
/// (against the `local` default); this says what was actually *named*, which is what
/// the startup precedence turns on.
pub fn named_model_specs() -> Vec<ModelSpec> {
    read_config_file::<FileConfig>()
        .and_then(|fc| fc.model)
        .into_iter()
        .chain(env_model_spec())
        .collect()
}

/// [`provider_alias_collision_error`] against the user's real config file.
/// `Ok(())` when there is no config file, or it says one thing once: no provider
/// named twice under two spellings.
///
/// There is deliberately no check for *dead* config shapes here. hrdr is pre-1.0
/// and carries no back-compat: a key that no longer exists is refused by
/// `FileConfig`'s `deny_unknown_fields` like any other unknown key, and needs no
/// bespoke message explaining what it used to mean.
pub fn check_config_compat() -> Result<()> {
    let Some(path) = config_file_path() else {
        return Ok(());
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(());
    };
    match provider_alias_collision_error(&text, &path) {
        Some(msg) => bail!(msg),
        None => Ok(()),
    }
}

/// `hrdr`'s config directory — `$XDG_CONFIG_HOME/hrdr`, default
/// `~/.config/hrdr` (cross-platform via home-dir detection). Shared by
/// `config.toml` loading and the global `AGENTS.md` lookup so the two can't
/// diverge.
pub fn config_dir() -> Option<std::path::PathBuf> {
    hjkl_xdg::config_dir("hrdr").ok()
}

/// Path to the user config file (`~/.config/hrdr/config.toml`), if `HOME` is set.
pub fn config_file_path() -> Option<std::path::PathBuf> {
    Some(config_dir()?.join("config.toml"))
}

/// Read the config TOML file and deserialize it into `T`. Returns `None` when
/// the file is missing or unreadable.
/// Every hard problem in the config file at `path` — a parse failure (which
/// includes a key no layer of hrdr knows, since the schema denies unknown
/// fields) and every out-of-range value. Empty when the file is absent, or
/// wholly valid.
///
/// [`AgentConfig::load_diagnosed`] is the same check against the file at the
/// default location; this one takes a path, for a caller validating a file it
/// names rather than the user's own. Env layering, and the cross-field checks
/// that need the merged result, are deliberately not run here — this answers
/// "would hrdr refuse THIS file?", nothing more.
pub fn config_file_errors(path: &std::path::Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let style = text
        .parse::<toml::Table>()
        .as_ref()
        .map(diagnostic_path_style)
        .unwrap_or(true);
    match toml::from_str::<FileConfig>(&text) {
        Ok(fc) => fc.validate(style),
        Err(e) => vec![format!(
            "{}: could not parse config file: {e}",
            hrdr_tools::display_path(path, style)
        )],
    }
}

pub fn read_config_file<T: serde::de::DeserializeOwned>() -> Option<T> {
    let path = config_file_path()?;
    let text = std::fs::read_to_string(&path).ok()?;
    toml::from_str(&text).ok()
}

// ── Config loading (file + env) ─────────────────────────────────────────────

impl AgentConfig {
    /// Load config with precedence: env > `~/.config/hrdr/config.toml` > built-in
    /// defaults. Lenient: any invalid value (a malformed file, an out-of-range
    /// number) is dropped and its default kept — see [`load_diagnosed`] to also
    /// receive the diagnostics. Does NOT auto-write a config file when missing.
    ///
    /// [`load_diagnosed`]: Self::load_diagnosed
    pub fn load() -> Self {
        Self::load_diagnosed().0
    }

    /// Like [`load`](Self::load) but returns an error listing every hard problem
    /// (a config-file value out of range, a malformed file, an incompatible
    /// pair) — accumulated into one message — so a caller that should refuse to
    /// run can. `Ok` when the file is absent or wholly valid. Env-var warnings
    /// are *not* errors; reach for [`load_diagnosed`](Self::load_diagnosed) to
    /// see those.
    pub fn load_checked() -> Result<Self> {
        let (cfg, diags) = Self::load_diagnosed();
        match diags.error_message() {
            Some(msg) => bail!(msg),
            None => Ok(cfg),
        }
    }

    /// Reload using the active config's path style for diagnostics, even when
    /// the incoming file requests a different style. Successful loads keep the
    /// incoming setting.
    pub fn reload_checked(unix_style_paths: bool) -> Result<Self> {
        let (cfg, diags) = Self::load_diagnosed_with_style(Some(unix_style_paths));
        match diags.error_message() {
            Some(msg) => bail!(msg),
            None => Ok(cfg),
        }
    }

    /// The one loader [`load`](Self::load) and [`load_checked`](Self::load_checked)
    /// delegate to: merge defaults ← file ← env and return the config alongside
    /// every problem found. Infallible — the config is always the best-effort
    /// merge (a rejected value keeps its default) — leaving the caller to decide
    /// what a hard [error](ConfigDiagnostics::errors) (refuse to start) versus a
    /// [warning](ConfigDiagnostics::warnings) (report and continue) should do.
    pub fn load_diagnosed() -> (Self, ConfigDiagnostics) {
        Self::load_diagnosed_with_style(None)
    }

    fn load_diagnosed_with_style(diagnostic_style: Option<bool>) -> (Self, ConfigDiagnostics) {
        let mut cfg = Self::default();
        let mut diags = ConfigDiagnostics::default();
        // Read + parse the file directly (not via `read_config_file`, which folds a
        // parse error into "no file"): a malformed config is a diagnostic, not
        // silence. A missing/unreadable file is genuinely absent — no error.
        let file_spec = match config_file_path()
            .and_then(|p| std::fs::read_to_string(&p).ok().map(|text| (p, text)))
        {
            Some((path, text)) => {
                let style = diagnostic_style.unwrap_or_else(|| {
                    text.parse::<toml::Table>()
                        .as_ref()
                        .map(diagnostic_path_style)
                        .unwrap_or(true)
                });
                match toml::from_str::<FileConfig>(&text) {
                    Ok(fc) => {
                        // Reject invalid fields but apply the rest for a complete report.
                        diags.errors.extend(fc.validate(style));
                        let spec = fc.model.clone();
                        cfg.apply_file(fc);
                        spec
                    }
                    Err(e) => {
                        diags.errors.push(format!(
                            "{}: could not parse config file: {e}",
                            hrdr_tools::display_path(&path, style)
                        ));
                        None
                    }
                }
            }
            None => None,
        };
        // Env overrides are warnings: an invalid one is reported and the current
        // value kept.
        diags.warnings.extend(cfg.apply_env());
        cfg.config_sandbox = effective_sandbox(cfg.sandbox, cfg.read_only);
        // ONE key, layered by precedence: `$HRDR_MODEL` over config.toml's `model`.
        // A `provider://model` names the whole identity; a bare id is that model on
        // the provider in effect — which, here, is whatever the layer below settled
        // (the `local` default, until the CLI edge folds in the last-used identity).
        let env_spec = match env_model_spec_result() {
            Ok(spec) => spec,
            Err(warning) => {
                diags.warnings.push(warning);
                None
            }
        };
        for spec in [file_spec, env_spec].into_iter().flatten() {
            // A `provider://` here is the INTERACTIVE chain's business (the model you
            // last used on that provider, else its declared one). The CLI edge settles
            // it against the last-used store; a config that cannot be answered at all
            // simply leaves the identity as it was, and the CLI reports it.
            if let Some(reference) = spec
                .apply(&cfg.model)
                .or_else(|| model_for_provider(spec.provider()?, &cfg).ok())
            {
                cfg.model = reference;
            }
        }
        // Cross-field checks run on the merged result (both halves may come from
        // the file), so they join the hard errors.
        diags.errors.extend(cfg.validate_semantics());
        (cfg, diags)
    }

    /// Layer file values over the current config. The identity's one key
    /// (`model = "provider://model"`) is picked up by
    /// [`load_checked`](Self::load_checked) and applied there, since it layers
    /// against the environment.
    pub(crate) fn apply_file(&mut self, fc: FileConfig) {
        if let Some(v) = fc.unix_style_paths {
            self.unix_style_paths = v;
        }
        if let Some(v) = fc.api_key {
            self.api_key = Some(v);
        }
        if let Some(v) = fc.temperature {
            self.temperature = Some(v);
        }
        if let Some(v) = fc.context_window {
            self.context_window = Some(v);
        }
        if let Some(v) = fc.max_tokens {
            self.max_tokens = Some(v);
        }
        if let Some(v) = fc.top_p {
            self.top_p = Some(v);
        }
        if let Some(v) = fc.seed {
            self.seed = Some(v);
        }
        if !fc.stop.is_empty() {
            self.stop = fc.stop;
        }
        if let Some(v) = fc.stream_usage {
            self.stream_usage = v;
        }
        if let Some(v) = fc.request_timeout {
            self.request_timeout = Some(v);
        }
        if let Some(v) = fc.stream_ttfb_timeout_secs {
            self.stream_ttfb_timeout_secs = Some(v);
        }
        if let Some(v) = fc.stream_idle_timeout_secs {
            self.stream_idle_timeout_secs = Some(v);
        }
        if let Some(v) = fc.goal_nudge_timeout_secs {
            self.goal_nudge_timeout_secs = Some(v);
        }
        if let Some(v) = fc.memory_nudge_timeout_secs {
            self.memory_nudge_timeout_secs = Some(v);
        }
        if let Some(v) = fc.idle_nudge_timeout_secs {
            self.idle_nudge_timeout_secs = Some(v);
        }
        if let Some(v) = fc.retention_session_compress_after {
            self.retention_session_compress_after = Some(v);
        }
        if let Some(v) = fc.retention_session_purge_after {
            self.retention_session_purge_after = Some(v);
        }
        if let Some(v) = fc.retention_subagent_compress_after {
            self.retention_subagent_compress_after = Some(v);
        }
        if let Some(v) = fc.retention_subagent_purge_after {
            self.retention_subagent_purge_after = Some(v);
        }
        if let Some(v) = fc.retention_command_purge_after {
            self.retention_command_purge_after = Some(v);
        }
        if let Some(v) = fc.retention_sweep_start_after {
            self.retention_sweep_start_after = Some(v);
        }
        if let Some(v) = fc.retention_sweep_idle_after {
            self.retention_sweep_idle_after = Some(v);
        }
        if let Some(v) = fc.retention_sweep_interval {
            self.retention_sweep_interval = Some(v);
        }
        if let Some(v) = fc.retention_purge_named_sessions {
            self.retention_purge_named_sessions = v;
        }
        if let Some(v) = fc.retention_keep_recent {
            self.retention_keep_recent = v;
        }
        if let Some(v) = fc.prompt_cache_ttl {
            self.prompt_cache_ttl = Some(v);
        }
        if let Some(v) = fc.max_cost {
            self.max_cost = Some(v);
        }
        if let Some(v) = fc.allow_unpriced {
            self.allow_unpriced = v;
        }
        if let Some(v) = fc.subagents {
            self.subagents = v;
        }
        if let Some(v) = fc.memory {
            self.memory = v;
        }
        if let Some(v) = fc.session_messaging {
            self.session_messaging = v;
        }
        if let Some(v) = fc.peer_listen_addr {
            self.peer_listen_addr = Some(v);
        }
        if let Some(v) = fc.ask_user {
            self.ask_user = v;
        }
        if let Some(v) = fc.max_ask_options {
            self.max_ask_options = v;
        }
        if let Some(v) = fc.session_naming {
            // Unknown values are refused by `FileConfig::validate`; if one ever
            // reaches here (an env overlay, a programmatic caller), keep the
            // default rather than propagating nonsense.
            self.session_naming = SessionNaming::from_config(&v).unwrap_or_default();
        }
        if let Some(v) = fc.memory_dir {
            self.memory_dir = Some(PathBuf::from(v));
        }
        if let Some(v) = fc.subagent_model {
            self.subagent_model = Some(v);
        }
        if !fc.subagent.is_empty() {
            self.subagent_profiles = fc.subagent;
        }
        if let Some(v) = fc.effort {
            self.effort = Some(v);
        }
        if let Some(v) = fc.auto_compact {
            self.auto_compact = v;
        }
        if let Some(v) = fc.compaction_reserved {
            self.compaction_reserved = v;
        }
        if let Some(v) = fc.auto_compact_size {
            self.auto_compact_size = Some(v);
        }
        if let Some(v) = fc.max_readonly_subagents {
            self.max_readonly_subagents = Some(v);
        }
        if let Some(v) = fc.max_write_subagents {
            self.max_write_subagents = Some(v);
        }
        if let Some(v) = fc.max_attachment_bytes {
            self.max_attachment_bytes = Some(v);
        }
        if let Some(v) = fc.sandbox {
            self.sandbox = v;
        }
        if let Some(wrap) = fc.wrap_tool_results {
            self.wrap_tool_results = wrap;
        }
        if !fc.sandbox_writable_roots.is_empty() {
            self.sandbox_writable_roots = fc
                .sandbox_writable_roots
                .into_iter()
                .map(PathBuf::from)
                .collect();
        }
        if !fc.providers.is_empty() {
            // Rekey by the canonical name: `[providers.anthropic]` IS `claude`'s
            // table, and every lookup arrives already folded.
            self.providers = canonical_providers(fc.providers);
        }
        if !fc.guardrails.is_empty() {
            self.guardrails = fc.guardrails;
        }
        if !fc.hooks.is_empty() {
            self.hooks = fc.hooks;
        }
        if let Some(to) = fc.tool_output {
            if let Some(v) = to.max_lines {
                self.tool_max_lines = v;
            }
            if let Some(v) = to.max_bytes {
                self.tool_max_bytes = v;
            }
        }
        if let Some(v) = fc.compaction_tail_turns {
            self.compaction_tail_turns = v;
        }
        if let Some(v) = fc.preserve_recent_tokens {
            self.preserve_recent_tokens = v;
        }
        if !fc.mcp.is_empty() {
            self.mcp = fc.mcp;
        }
        if let Some(v) = fc.mcp_max_cost_total {
            self.mcp_max_cost_total = Some(v);
        }
        if let Some(v) = fc.mcp_max_sessions {
            self.mcp_max_sessions = Some(v);
        }
        if let Some(v) = fc.mcp_linger_secs {
            self.mcp_linger_secs = v;
        }
        if !fc.peers.is_empty() {
            self.peers = fc.peers;
        }
        if let Some(hub) = fc.hub {
            self.hub = hub;
        }
        if let Some(v) = fc.prompt_cache {
            self.prompt_cache = Some(v);
        }
        if let Some(l) = fc.lsp {
            // `mode` wins over the legacy `enabled`; `FileConfig::validate`
            // already refused a pair that disagrees, and an unknown spelling
            // never reaches here from a config file. (An unvalidated caller —
            // a test building `FileConfig` by hand — just keeps the current
            // mode.)
            if let Some(mode) = l.mode.as_deref().and_then(LspMode::from_config) {
                self.lsp = mode;
            } else if let Some(enabled) = l.enabled {
                self.lsp = legacy_lsp_mode(enabled);
            }
            if l.wait_secs.is_some() {
                self.lsp_wait_secs = l.wait_secs;
            }
            if let Some(secs) = l.idle_secs {
                self.lsp_idle_secs = secs;
            }
            if !l.servers.is_empty() {
                self.lsp_servers = l.servers;
            }
        }
        if let Some(nurture) = fc.nurture {
            self.nurture = nurture;
        }
    }
}

// ── Config file persistence ─────────────────────────────────────────────────

/// Set `key = value` in the user config file (creating it if needed), preserving
/// existing keys, ordering, and comments. Returns the file path.
///
/// Errors (and changes nothing on disk) when the existing file is not valid
/// TOML — see `persist_setting_at`.
pub fn persist_setting(
    key: &str,
    value: ConfigValue,
    unix_style_paths: bool,
) -> Result<std::path::PathBuf> {
    let path =
        config_file_path().ok_or_else(|| anyhow::anyhow!("no HOME to locate the config file"))?;
    persist_setting_at(&path, key, value, unix_style_paths)?;
    Ok(path)
}

/// Remove `key` from the user config file (if present). Returns the file path.
///
/// Errors (and changes nothing on disk) when the existing file is not valid
/// TOML — see `remove_setting_at`.
pub fn remove_setting(key: &str, unix_style_paths: bool) -> Result<std::path::PathBuf> {
    let path =
        config_file_path().ok_or_else(|| anyhow::anyhow!("no HOME to locate the config file"))?;
    remove_setting_at(&path, key, unix_style_paths)?;
    Ok(path)
}

/// [`persist_setting`] against an explicit path — the whole read-modify-write,
/// run under the cross-process config lock.
///
/// The lock is taken *before* the read and held past the rename, so a second
/// process re-reads the file the first one wrote instead of overwriting a stale
/// snapshot (the lost-update this used to have). Contention is bounded: see
/// [`StoreLock::acquire`](crate::store_lock::StoreLock::acquire), which retries
/// briefly and then errors rather than blocking forever.
pub(crate) fn persist_setting_at(
    path: &std::path::Path,
    key: &str,
    value: ConfigValue,
    unix_style_paths: bool,
) -> Result<()> {
    let _lock = lock_config(path, unix_style_paths)?;
    let mut doc = read_config_doc(path, unix_style_paths)?;
    match value {
        ConfigValue::Str(s) => doc[key] = toml_edit::value(s),
        ConfigValue::Bool(b) => doc[key] = toml_edit::value(b),
        ConfigValue::Float(f) => doc[key] = toml_edit::value(f),
        ConfigValue::Int(i) => doc[key] = toml_edit::value(i),
    }
    write_config_doc(path, &doc, unix_style_paths)
}

/// [`remove_setting`] against an explicit path, under the same lock and with the
/// same malformed-file refusal as [`persist_setting_at`].
pub(crate) fn remove_setting_at(
    path: &std::path::Path,
    key: &str,
    unix_style_paths: bool,
) -> Result<()> {
    let _lock = lock_config(path, unix_style_paths)?;
    let mut doc = read_config_doc(path, unix_style_paths)?;
    doc.remove(key);
    write_config_doc(path, &doc, unix_style_paths)
}

/// Take the cross-process write lock for the config file, creating its parent
/// directory first (the lock is a sibling file, so the directory must exist).
fn lock_config(
    path: &std::path::Path,
    unix_style_paths: bool,
) -> Result<crate::store_lock::StoreLock> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "creating {}",
                hrdr_tools::display_path(parent, unix_style_paths)
            )
        })?;
    }
    crate::store_lock::StoreLock::acquire(
        path,
        crate::store_lock::StoreKind::SmallFileRewrite,
        unix_style_paths,
    )
}

/// Parse the config file into an editable document, preserving comments and
/// ordering.
///
/// A missing file yields an empty document — that is how the first
/// `/theme`-style command creates one. Anything else is an **error**, never a
/// silently-empty document: a file we could not read or could not parse may
/// still hold every setting the user wrote, and returning a default here is what
/// let the next write erase it. The malformed file is copied to a `.bak` sibling
/// as a safety net, but the original is left exactly as it was and the caller is
/// told to fix it.
pub(crate) fn read_config_doc(
    path: &std::path::Path,
    unix_style_paths: bool,
) -> Result<toml_edit::DocumentMut> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(toml_edit::DocumentMut::default());
        }
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "reading config file {}",
                    hrdr_tools::display_path(path, unix_style_paths)
                )
            });
        }
    };
    match content.parse::<toml_edit::DocumentMut>() {
        Ok(doc) => Ok(doc),
        Err(e) => {
            // Keep a copy so a hand-mangled file is still recoverable, then
            // refuse: overwriting it with a default document would drop every
            // setting it holds.
            let backup = hrdr_llm::sibling_with_suffix(path, ".bak");
            let saved = std::fs::copy(path, &backup).is_ok();
            let note = if saved {
                format!(
                    " (a copy was saved to {})",
                    hrdr_tools::display_path(&backup, unix_style_paths)
                )
            } else {
                String::new()
            };
            Err(anyhow::anyhow!(
                "config file {} is not valid TOML: {e}{note} — refusing to overwrite it; \
                 fix or remove the file and retry",
                hrdr_tools::display_path(path, unix_style_paths)
            ))
        }
    }
}

/// The `.bak` sibling a malformed config is copied to before we refuse to write.
/// Write `doc` over `path` atomically: build it in a unique sibling temp file,
/// then rename that onto the target.
///
/// The temp is created owner-only from the start ([`hrdr_llm::owner_only_options`],
/// `0600` on unix), like every other hrdr-owned store: `config.toml` can hold an
/// inline `api_key` (a `[providers.*]` entry or the legacy top-level key), so a
/// plain umask-default write renamed over the target would silently widen a
/// user's `chmod 600` back to `0644`.
///
/// The temp name comes from [`hrdr_llm::unique_sibling_path`] (PID + a
/// process-wide counter), so two writers racing on the same config never build
/// their new contents in the same scratch file — a fixed `.tmp` name let one
/// writer's half-written bytes get renamed into place by the other.
pub(crate) fn write_config_doc(
    path: &std::path::Path,
    doc: &toml_edit::DocumentMut,
    unix_style_paths: bool,
) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "creating {}",
                hrdr_tools::display_path(parent, unix_style_paths)
            )
        })?;
    }
    hrdr_llm::write_atomic(path, doc.to_string().as_bytes()).with_context(|| {
        format!(
            "writing {}",
            hrdr_tools::display_path(path, unix_style_paths)
        )
    })
}

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_config_toml(doc: &str) {
    let _ = provider_alias_collision_error(doc, std::path::Path::new("config.toml"));
    if let Ok(fc) = toml::from_str::<FileConfig>(doc) {
        let _ = fc.validate(true);
        let _ = fc.validate(false);
        let mut cfg = AgentConfig::default();
        cfg.apply_file(fc);
        let _ = cfg.validate_semantics();
    }
}

#[cfg(test)]
mod tests;
