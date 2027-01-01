//! Following the focused agent's model with a theme: the `[model_themes]`
//! override table and the harness palette each provider maps to. The rules
//! live here so every frontend resolves them the same way; a frontend decides
//! when to apply the answer.

use std::collections::BTreeMap;

use hrdr_agent::ModelRef;
use hrdr_agent::ProviderName;

/// The bundled theme a provider's agent wears when no `[model_themes]` entry
/// names one, keyed by canonical provider name ([`ProviderName::new`] folds the
/// aliases onto these: `anthropic` → `claude`; `chatgpt`, `codex` and
/// `openai-oauth` → `openai`; `opencode` and `opencode-zen` → `zen`;
/// `opencode-go` → `go`).
///
/// `zen` and `go` are OpenCode's two endpoints, so both wear the `opencode`
/// theme. `gemini`/`agy`/`antigravity` and `grok`/`xai` are not built-in hrdr
/// providers; a user's `[providers.<name>]` entry spelled that way wears its
/// harness theme.
const PROVIDER_THEMES: &[(&str, &str)] = &[
    ("claude", "claude"),
    ("openai", "codex"),
    ("zen", "opencode"),
    ("go", "opencode"),
    ("gemini", "agy"),
    ("agy", "agy"),
    ("antigravity", "agy"),
    ("grok", "grok"),
    ("xai", "grok"),
];

/// The theme a provider's agent wears by default, if it has a harness palette.
pub fn provider_theme(provider: &str) -> Option<&'static str> {
    let canonical = ProviderName::new(provider);
    PROVIDER_THEMES
        .iter()
        .find(|(name, _)| *name == canonical.as_str())
        .map(|(_, theme)| *theme)
}

/// The `[model_themes]` value for `reference`, if one matches: the whole
/// `provider://model` identity first, then the bare model id, then the provider
/// name (folded like [`ProviderName`], so `[model_themes] opencode = "…"` also
/// matches a `zen` agent).
///
/// The provider-name match walks the table in key order, so when two keys fold
/// onto one provider (`opencode` and `zen`) the alphabetically first key wins
/// silently — write the canonical spelling (or a `provider://model` key) when
/// both are present.
pub fn model_theme_override<'a>(
    reference: &ModelRef,
    model_themes: &'a BTreeMap<String, String>,
) -> Option<&'a str> {
    let provider = reference.provider().as_str();
    model_themes
        .get(&reference.to_string())
        .or_else(|| model_themes.get(reference.model()))
        .or_else(|| {
            model_themes
                .iter()
                .find(|(key, _)| ProviderName::new(key).as_str() == provider)
                .map(|(_, theme)| theme)
        })
        .map(String::as_str)
}

/// The theme spec `[model_themes]` or the provider's harness default selects
/// for `reference`, or `None` when neither names one — the caller then keeps
/// its configured theme.
pub fn followed_theme(
    reference: &ModelRef,
    model_themes: &BTreeMap<String, String>,
) -> Option<String> {
    model_theme_override(reference, model_themes)
        .or_else(|| provider_theme(reference.provider().as_str()))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(spec: &str) -> ModelRef {
        spec.parse().expect("a valid provider://model")
    }

    /// Provider matching uses hrdr's real provider names: the canonical names
    /// and the aliases that fold onto them, not model ids or invented ids.
    #[test]
    fn every_provider_default_maps_its_harness_palette() {
        for (provider, theme) in [
            ("claude", "claude"),
            ("anthropic", "claude"), // folds onto claude
            ("openai", "codex"),
            ("codex", "codex"),        // folds onto openai
            ("chatgpt", "codex"),      // ditto
            ("openai-oauth", "codex"), // ditto
            ("opencode", "opencode"),  // folds onto zen
            ("opencode-zen", "opencode"),
            ("opencode-go", "opencode"), // folds onto go
            ("zen", "opencode"),
            ("go", "opencode"),
            ("gemini", "agy"),
            ("agy", "agy"),
            ("antigravity", "agy"),
            ("grok", "grok"),
            ("xai", "grok"),
        ] {
            assert_eq!(provider_theme(provider), Some(theme), "provider {provider}");
        }
        // A provider with no harness palette names none: the caller keeps its
        // configured theme.
        for provider in [
            "openrouter",
            "deepseek",
            "local",
            "command-code",
            "mycustom",
        ] {
            assert_eq!(provider_theme(provider), None, "provider {provider}");
        }
    }

    /// An explicit `[model_themes]` rule wins over the provider default, and a
    /// rule beats nothing at all: `provider://model` first, then the bare model
    /// id, then the provider name.
    #[test]
    fn explicit_overrides_win_over_the_provider_default() {
        let none = BTreeMap::new();
        // No rule: the provider default answers.
        assert_eq!(
            followed_theme(&r("claude://claude-sonnet-4"), &none).as_deref(),
            Some("claude")
        );

        let mut table = BTreeMap::new();
        table.insert("claude".to_string(), "nord".to_string());
        table.insert("claude-sonnet-4".to_string(), "dracula".to_string());
        table.insert(
            "claude://claude-opus-4".to_string(),
            "gruvbox-dark".to_string(),
        );

        // provider://model beats the bare model id, which beats the provider.
        assert_eq!(
            followed_theme(&r("claude://claude-opus-4"), &table).as_deref(),
            Some("gruvbox-dark")
        );
        assert_eq!(
            followed_theme(&r("claude://claude-sonnet-4"), &table).as_deref(),
            Some("dracula")
        );
        assert_eq!(
            followed_theme(&r("claude://claude-haiku-4"), &table).as_deref(),
            Some("nord")
        );
        // The provider key folds its aliases: written `opencode`, it matches a
        // `zen` agent.
        let mut aliased = BTreeMap::new();
        aliased.insert("opencode".to_string(), "grok".to_string());
        assert_eq!(
            followed_theme(&r("zen://kimi-k2"), &aliased).as_deref(),
            Some("grok")
        );
    }

    /// With no rule and no provider default, nothing is selected — the caller
    /// falls back to the configured `theme`.
    #[test]
    fn nothing_matches_names_nothing() {
        let mut table = BTreeMap::new();
        table.insert("claude".to_string(), "nord".to_string());
        assert_eq!(
            followed_theme(&r("openrouter://deepseek/deepseek-chat"), &table),
            None
        );
        assert_eq!(
            followed_theme(&r("deepseek://deepseek-chat"), &BTreeMap::new()),
            None
        );
    }
}
