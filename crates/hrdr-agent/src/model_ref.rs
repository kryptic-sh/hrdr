//! A model's identity: the provider it is served by AND the model id, as ONE
//! value.
//!
//! hrdr used to carry `provider: Option<String>` and `model: String` side by
//! side — in the config, on the agent, in the session state — which makes a
//! mismatched pair (an OpenRouter model id against the Anthropic endpoint)
//! representable and unchecked. [`ModelRef`] couples them: it is always complete,
//! it round-trips through a single `provider://model` string, and a provider's
//! three parallel namespaces (app name, models.dev catalog key, auth.json key)
//! are *derived* from [`ProviderName`] rather than re-encoded at every call site.
//!
//! [`ModelSpec`] is the *user's* input to a `/model` switch: either a complete
//! `provider://model` or a bare model id meaning "same provider, new model".

use std::fmt;
use std::str::FromStr;

use serde::{
    Deserialize,
    Serialize,
};

/// The separator between the provider and the model id on the wire.
///
/// Chosen because no model id contains it, which makes the parse CONTEXT-FREE:
/// split once on `://` and everything after it is the model id verbatim, slashes
/// (`deepseek/deepseek-chat`) and colons (`llama3:8b`) included.
const SEP: &str = "://";

/// Why a `provider://model` string (or a [`ModelRef`]'s parts) is not a valid
/// model reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelRefError {
    /// No `://` in the input — it names a model but not a provider.
    MissingSeparator,
    /// The provider side is empty or whitespace.
    EmptyProvider,
    /// The model side is empty or whitespace.
    EmptyModel,
    /// A single `/` whose left half is a provider name — almost certainly a
    /// `provider://model` written with the wrong separator. Carries the input and
    /// the spelling to use instead, so the error can say what to do.
    LooksLikeProviderSpec { spec: String, write_as: String },
}

impl fmt::Display for ModelRefError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSeparator => f.write_str("expected `provider://model`"),
            Self::EmptyProvider => f.write_str("the provider is empty in `provider://model`"),
            Self::EmptyModel => f.write_str("the model is empty in `provider://model`"),
            Self::LooksLikeProviderSpec { spec, write_as } => {
                write!(
                    f,
                    "'{spec}' looks like a `provider://model` written with one slash — \
                     write it as '{write_as}'"
                )
            }
        }
    }
}

impl std::error::Error for ModelRefError {}

/// A provider's canonical app-facing name — the single owner of the alias
/// folding (`opencode` → `zen`, `anthropic` → `claude`, `codex` → `openai`, …)
/// and of the two *other* namespaces the same provider lives in:
/// [`catalog_key`](Self::catalog_key) (models.dev) and
/// [`auth_key`](Self::auth_key) (`auth.json`).
///
/// NOT a closed enum: a name matching no built-in is still valid — it may be a
/// user's `[providers.<name>]`. Names are canonicalized (trimmed, lowercased) on
/// construction, so `" ZEN "`, `"opencode"` and `"zen"` are one value.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub struct ProviderName(String);

/// The alias table: canonical provider name → the other spellings that fold onto
/// it. ONE source of truth — [`ProviderName::new`] folds through it, and
/// [`aliases_of`]/[`has_provider_aliases`] read it, so the three cannot drift.
///
/// Plain presets with no aliases (`deepseek`, `openrouter`) are absent because
/// they fold to themselves; keeping them out means [`has_provider_aliases`] does
/// not report them, so a `deepseek/deepseek-chat` spec stays a model id.
const PROVIDER_ALIASES: &[(&str, &[&str])] = &[
    ("zen", &["opencode", "opencode-zen"]),
    ("go", &["opencode-go"]),
    ("claude", &["anthropic"]),
    ("openai", &["chatgpt", "codex", "openai-oauth"]),
    ("local", &["infr"]),
    ("xai", &["grok"]),
];

/// The canonical name `name` folds onto, when the alias table knows it.
fn canonical_provider(name: &str) -> Option<&'static str> {
    PROVIDER_ALIASES.iter().find_map(|(canonical, aliases)| {
        (*canonical == name || aliases.contains(&name)).then_some(*canonical)
    })
}

/// The other spellings [`ProviderName::new`] folds onto `canonical` — empty for a
/// provider with no aliases and for a custom name. `canonical` must be the
/// canonical name (`"zen"`, not `"opencode"`).
pub fn aliases_of(canonical: &str) -> &'static [&'static str] {
    PROVIDER_ALIASES
        .iter()
        .find(|(name, _)| *name == canonical)
        .map_or(&[], |(_, aliases)| *aliases)
}

/// Whether `name` is an entry in the alias table — a canonical name with aliases,
/// or one of its aliases. Trimmed and lowercased like [`ProviderName::new`].
///
/// A provider with no aliases (`deepseek`, `openrouter`) answers `false`: the
/// table exists to fold names, and a name that folds to itself needs no entry.
pub fn has_provider_aliases(name: &str) -> bool {
    canonical_provider(&name.trim().to_ascii_lowercase()).is_some()
}

/// Provider names that are ALSO model-id namespaces in the wild: OpenRouter and
/// OpenCode ids are written `anthropic/claude-sonnet-4`, `openai/gpt-5`, so a
/// single-slash spec starting with one of these must stay a model id.
const MODEL_ID_NAMESPACES: &[&str] = &["anthropic", "openai"];

/// Whether a single-slash spec's left half is a provider name to refuse, rather
/// than a model-id namespace to keep. Built on [`has_provider_aliases`] so it cannot
/// disagree with the folding, and excluding [`MODEL_ID_NAMESPACES`] so real
/// `vendor/model` ids are not mistaken for a separator mistake.
fn looks_like_provider_prefix(prefix: &str) -> bool {
    let folded = prefix.trim().to_ascii_lowercase();
    has_provider_aliases(&folded) && !MODEL_ID_NAMESPACES.contains(&folded.as_str())
}

impl ProviderName {
    /// Canonicalize `name`: trim, lowercase, fold the built-in aliases. Any
    /// other name is kept as-is (a custom `[providers.<name>]`).
    pub fn new(name: &str) -> Self {
        let folded = name.trim().to_ascii_lowercase();
        let canonical = canonical_provider(&folded).unwrap_or(&folded);
        Self(canonical.to_string())
    }

    /// The canonical app-facing name (`zen`, `claude`, `mycustom`, …).
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is one of hrdr's built-in presets (see `BUILTIN_PROVIDERS`)
    /// rather than a user-defined `[providers.<name>]`.
    pub fn is_builtin(&self) -> bool {
        matches!(
            self.0.as_str(),
            "zen"
                | "go"
                | "openai"
                | "openrouter"
                | "claude"
                | "deepseek"
                | "command-code"
                | "local"
                | "xai"
        )
    }

    /// The models.dev catalog key for a built-in preset. hrdr's names and
    /// models.dev's are NOT the same namespace: `zen` is models.dev's `opencode`,
    /// `go` is `opencode-go`, `claude` is `anthropic`. `None` for a provider with
    /// no catalog presence — `local` (a server you run) — and for a custom
    /// provider (see [`catalog_provider_key`] for the custom-name fallback).
    ///
    /// `openai` maps to models.dev's `openai`. On the OAuth/Codex endpoint the
    /// per-model window is resolved from the account catalog instead (models.dev
    /// lists the differently-windowed API models of the same ids); that path is
    /// gated on the endpoint in `derived_context_window`, not on this key.
    pub fn catalog_key(&self) -> Option<&'static str> {
        Some(match self.0.as_str() {
            "zen" => "opencode",
            "go" => "opencode-go",
            "openai" => "openai",
            "openrouter" => "openrouter",
            "claude" => "anthropic",
            "deepseek" => "deepseek",
            "command-code" => "commandcode",
            "xai" => "xai",
            _ => return None,
        })
    }

    /// The `auth.json` key. OpenCode's endpoints — `zen` and `go` — authenticate
    /// against the same OpenCode account (the same `OPENCODE_API_KEY`), so they
    /// share one stored credential (`opencode`). Every other provider keys on its
    /// own canonical name.
    pub fn auth_key(&self) -> &str {
        match self.0.as_str() {
            "zen" | "go" => "opencode",
            other => other,
        }
    }
}

/// The models.dev key to query for `provider`, or `None` to let the catalog scan
/// every provider for the model id.
///
/// A built-in maps through [`ProviderName::catalog_key`]; a *custom* provider
/// falls back to its own name, which may well be a real models.dev key (a user
/// pointing `[providers.cortecs]` at cortecs). Mirrors the `/model` picker's rule
/// (`models::configured_providers`), and is what every raw-name catalog call site
/// must route through — passing hrdr's `zen`/`go`/`claude` straight to the
/// catalog never matches, and silently falls through to its cross-provider scan.
pub fn catalog_provider_key(provider: Option<&str>) -> Option<String> {
    let name = ProviderName::new(provider?);
    if name.is_builtin() {
        name.catalog_key().map(str::to_string)
    } else if name.as_str().is_empty() {
        None
    } else {
        Some(name.0)
    }
}

impl From<&str> for ProviderName {
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

impl From<String> for ProviderName {
    fn from(s: String) -> Self {
        Self::new(&s)
    }
}

impl From<ProviderName> for String {
    fn from(p: ProviderName) -> Self {
        p.0
    }
}

impl FromStr for ProviderName {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::new(s))
    }
}

impl fmt::Display for ProviderName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A complete model identity: WHICH model, at WHICH provider. Never half a pair.
///
/// Displays and parses as `provider://model` — `chatgpt://gpt-5.5`,
/// `openrouter://deepseek/deepseek-chat`, `local://llama3:8b` — and serializes as
/// that single string, so it is one field on disk and one token on the wire.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ModelRef {
    provider: ProviderName,
    model: String,
}

impl ModelRef {
    /// Pair `provider` with `model`. The model id is kept verbatim (only trimmed
    /// of surrounding whitespace); an empty/whitespace model is rejected, since a
    /// `ModelRef` is by definition complete.
    pub fn new(provider: impl Into<ProviderName>, model: &str) -> Result<Self, ModelRefError> {
        let provider = provider.into();
        if provider.as_str().is_empty() {
            return Err(ModelRefError::EmptyProvider);
        }
        let model = model.trim();
        if model.is_empty() {
            return Err(ModelRefError::EmptyModel);
        }
        Ok(Self {
            provider,
            model: model.to_string(),
        })
    }

    /// The provider half.
    pub fn provider(&self) -> &ProviderName {
        &self.provider
    }

    /// The model id, exactly as the endpoint wants it.
    pub fn model(&self) -> &str {
        &self.model
    }
}

impl FromStr for ModelRef {
    type Err = ModelRefError;

    /// Split ONCE on `://`: everything after it is the model id, verbatim. No
    /// model id contains `://`, so `openrouter://deepseek/deepseek-chat` and
    /// `local://llama3:8b` keep their slashes and colons.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (provider, model) = s
            .trim()
            .split_once(SEP)
            .ok_or(ModelRefError::MissingSeparator)?;
        if provider.trim().is_empty() {
            return Err(ModelRefError::EmptyProvider);
        }
        Self::new(ProviderName::new(provider), model)
    }
}

impl fmt::Display for ModelRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{SEP}{}", self.provider, self.model)
    }
}

impl TryFrom<String> for ModelRef {
    type Error = ModelRefError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<ModelRef> for String {
    fn from(r: ModelRef) -> Self {
        r.to_string()
    }
}

/// What the user asked to switch to — the THREE shapes a model-naming input can
/// take, and only these:
///
/// * `openrouter://deepseek/deepseek-chat` — a whole identity ([`Full`](Self::Full));
/// * `deepseek/deepseek-chat` — a model on the provider already in effect
///   ([`ModelOnly`](Self::ModelOnly));
/// * `openrouter://` — a PROVIDER, with the model left to be chosen
///   ([`ProviderOnly`](Self::ProviderOnly)).
///
/// The three shapes are decided by `://` alone, so the parse never has to guess
/// whether `moonshotai/kimi-k2` names a provider. One table-driven refusal sits in
/// front of the bare-id form: `<name in the alias table>/<model>` is reported as a
/// `provider://model` written with one slash, because that is what it almost
/// always is. Vendor namespaces (`anthropic/…`, `openai/…`) stay model ids.
///
/// This is the **input** type of every model-naming surface: `--model`,
/// `$HRDR_MODEL`, `--subagent-model`, `model = …` in config.toml, an agent
/// profile's `model:`, and the `task` tool's `model` argument. It serializes as
/// the one string it was written as, so a config file carries exactly what the
/// user typed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum ModelSpec {
    /// A `://` with both halves: switch provider AND model.
    Full(ModelRef),
    /// No `://`: same provider, new model id (kept verbatim).
    ModelOnly(String),
    /// A trailing `://` and nothing after it: the provider is named, the model is
    /// not. **Incomplete by construction** — see [`apply`](Self::apply).
    ProviderOnly(ProviderName),
}

impl ModelSpec {
    /// Resolve against the identity currently in use — when the spec CAN be resolved
    /// by itself.
    ///
    /// A [`Full`](Self::Full) spec replaces the identity outright; a
    /// [`ModelOnly`](Self::ModelOnly) one keeps `base`'s provider. A
    /// [`ProviderOnly`](Self::ProviderOnly) one answers `None`, and that is the
    /// point: "which model on that provider?" has no answer in this type — it needs
    /// a **policy**, and hrdr has two that must never be merged:
    ///
    /// * **interactive** (CLI startup, `/login`, the `/model` picker) —
    ///   [`model_for_provider`](crate::model_for_provider): the model you last used
    ///   on THAT provider, else the one it declares, else an error;
    /// * **programmatic** (`task` arguments, `[[subagent]]` / `agents/*.md`
    ///   profiles) — the provider's DECLARED model, else an error. Never the
    ///   last-used store: a delegation must resolve to the same model on every
    ///   machine and in CI, not to whatever a human last happened to pick.
    ///
    /// Returning `None` rather than picking one is what makes the compiler ask every
    /// call site which it is. A default policy here is exactly how the interactive
    /// store would leak back into delegation.
    pub fn apply(&self, base: &ModelRef) -> Option<ModelRef> {
        match self {
            Self::Full(r) => Some(r.clone()),
            Self::ModelOnly(m) => Some(ModelRef {
                provider: base.provider.clone(),
                model: m.clone(),
            }),
            Self::ProviderOnly(_) => None,
        }
    }

    /// The provider this spec names, when it names one (`Full` and `ProviderOnly`).
    pub fn provider(&self) -> Option<&ProviderName> {
        match self {
            Self::Full(r) => Some(r.provider()),
            Self::ProviderOnly(p) => Some(p),
            Self::ModelOnly(_) => None,
        }
    }
}

impl FromStr for ModelSpec {
    type Err = ModelRefError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        // A trailing `://` names a provider and no model. `://` alone, or `://model`,
        // names no provider — and is refused, not read as a model id with punctuation.
        if let Some(provider) = s.strip_suffix(SEP) {
            let provider = provider.trim();
            if provider.is_empty() {
                return Err(ModelRefError::EmptyProvider);
            }
            return Ok(Self::ProviderOnly(ProviderName::new(provider)));
        }
        if s.contains(SEP) {
            return Ok(Self::Full(s.parse()?));
        }
        if s.is_empty() {
            return Err(ModelRefError::EmptyModel);
        }
        // A single `/` whose left half is a provider name is a `provider://model`
        // written with the wrong separator: `opencode/x` silently became a model id
        // on the CURRENT provider. Refuse it with the spelling to use instead. Only
        // a name in the alias table triggers this — model ids legitimately contain
        // `/` (`deepseek/deepseek-chat` and `anthropic/claude-sonnet-4` are vendor
        // ids), and a bare id must keep working.
        if let Some((prefix, rest)) = s.split_once('/')
            && looks_like_provider_prefix(prefix)
        {
            return Err(ModelRefError::LooksLikeProviderSpec {
                spec: s.to_string(),
                write_as: format!("{}{SEP}{rest}", prefix.trim()),
            });
        }
        Ok(Self::ModelOnly(s.to_string()))
    }
}

impl fmt::Display for ModelSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full(r) => write!(f, "{r}"),
            Self::ModelOnly(m) => f.write_str(m),
            Self::ProviderOnly(p) => write!(f, "{p}{SEP}"),
        }
    }
}

impl TryFrom<String> for ModelSpec {
    type Error = ModelRefError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<ModelSpec> for String {
    fn from(s: ModelSpec) -> Self {
        s.to_string()
    }
}

impl From<ModelRef> for ModelSpec {
    fn from(r: ModelRef) -> Self {
        Self::Full(r)
    }
}

/// Shorthand: parse a `provider://model` string into a [`ModelRef`].
#[cfg(test)]
pub(crate) fn r(s: &str) -> ModelRef {
    s.parse().expect("a valid provider://model")
}

/// Shorthand: parse a model spec string into a [`ModelSpec`].
#[cfg(test)]
pub(crate) fn spec(s: &str) -> ModelSpec {
    s.parse().expect("a valid model spec")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every alias folds onto one canonical name — the whole point of the type.
    #[test]
    fn aliases_fold_onto_the_canonical_name() {
        let n = |s: &str| ProviderName::new(s).as_str().to_string();
        assert_eq!(n("zen"), "zen");
        assert_eq!(n("opencode"), "zen");
        assert_eq!(n("opencode-zen"), "zen");
        assert_eq!(n("go"), "go");
        assert_eq!(n("opencode-go"), "go");
        assert_eq!(n("claude"), "claude");
        assert_eq!(n("anthropic"), "claude");
        // OpenAI is one provider: the OAuth/Codex spellings fold onto `openai`.
        assert_eq!(n("openai"), "openai");
        assert_eq!(n("chatgpt"), "openai");
        assert_eq!(n("codex"), "openai");
        assert_eq!(n("openai-oauth"), "openai");
        assert_eq!(n("local"), "local");
        assert_eq!(n("infr"), "local");
        assert_eq!(n("openrouter"), "openrouter");
        assert_eq!(n("deepseek"), "deepseek");
        assert!(ProviderName::new("deepseek").is_builtin());
        assert_eq!(n("command-code"), "command-code");
        assert_eq!(n("  Command-Code "), "command-code");
        assert!(ProviderName::new("command-code").is_builtin());
        // xAI: `grok` is the alias, `xai` the canonical name.
        assert_eq!(n("xai"), "xai");
        assert_eq!(n("grok"), "xai");
        assert_eq!(n("  Grok \n"), "xai");
        assert!(ProviderName::new("xai").is_builtin());
        assert!(ProviderName::new("grok").is_builtin());
        // Case- and whitespace-insensitive, like `builtin_provider`.
        assert_eq!(n("  OpenCode-GO \n"), "go");
        assert_eq!(ProviderName::new("ZEN"), ProviderName::new("opencode"));
        // An unknown name is VALID — it may be a user's `[providers.<name>]`.
        assert_eq!(n(" MyCustom "), "mycustom");
        assert!(!ProviderName::new("mycustom").is_builtin());
        assert!(ProviderName::new("anthropic").is_builtin());
    }

    /// The three namespaces are derived, not parallel: app name, models.dev key,
    /// auth.json key.
    #[test]
    fn catalog_and_auth_keys_are_derived_from_the_name() {
        let p = ProviderName::new;
        assert_eq!(p("zen").catalog_key(), Some("opencode"));
        assert_eq!(p("opencode-zen").catalog_key(), Some("opencode"));
        assert_eq!(p("go").catalog_key(), Some("opencode-go"));
        assert_eq!(p("claude").catalog_key(), Some("anthropic"));
        assert_eq!(p("Anthropic").catalog_key(), Some("anthropic"));
        assert_eq!(p("openai").catalog_key(), Some("openai"));
        // The OAuth/Codex spellings fold onto `openai`, so they share its key.
        assert_eq!(p("chatgpt").catalog_key(), Some("openai"));
        assert_eq!(p("codex").catalog_key(), Some("openai"));
        assert_eq!(p("openrouter").catalog_key(), Some("openrouter"));
        assert_eq!(p("deepseek").catalog_key(), Some("deepseek"));
        // models.dev catalogs Command Code under its own key, `commandcode`.
        assert_eq!(p("command-code").catalog_key(), Some("commandcode"));
        assert_eq!(p("Command-Code").catalog_key(), Some("commandcode"));
        // xAI is `xai` in both namespaces, and its `grok` alias folds there.
        assert_eq!(p("xai").catalog_key(), Some("xai"));
        assert_eq!(p("grok").catalog_key(), Some("xai"));
        // No catalog presence.
        assert_eq!(p("local").catalog_key(), None);
        assert_eq!(p("mycustom").catalog_key(), None);

        // The OpenCode endpoints share one credential; everyone else keys on self.
        assert_eq!(p("zen").auth_key(), "opencode");
        assert_eq!(p("go").auth_key(), "opencode");
        assert_eq!(p("opencode-go").auth_key(), "opencode");
        assert_eq!(p("claude").auth_key(), "claude");
        assert_eq!(p("anthropic").auth_key(), "claude");
        assert_eq!(p("openai").auth_key(), "openai");
        assert_eq!(p("chatgpt").auth_key(), "openai");
        assert_eq!(p("codex").auth_key(), "openai");
        assert_eq!(p("mycustom").auth_key(), "mycustom");
        assert_eq!(p("deepseek").auth_key(), "deepseek");
        // xAI keys on its canonical name; the `grok` alias folds onto it.
        assert_eq!(p("xai").auth_key(), "xai");
        assert_eq!(p("grok").auth_key(), "xai");
    }

    /// What a catalog call site must pass: the built-in mapping, else the custom
    /// name itself (which may be a real models.dev key), else nothing.
    #[test]
    fn catalog_provider_key_maps_builtins_and_keeps_custom_names() {
        assert_eq!(
            catalog_provider_key(Some("zen")).as_deref(),
            Some("opencode")
        );
        assert_eq!(
            catalog_provider_key(Some("go")).as_deref(),
            Some("opencode-go")
        );
        assert_eq!(
            catalog_provider_key(Some("claude")).as_deref(),
            Some("anthropic")
        );
        assert_eq!(
            catalog_provider_key(Some("openai")).as_deref(),
            Some("openai")
        );
        // A custom provider may be spelled exactly as its models.dev key.
        assert_eq!(
            catalog_provider_key(Some("cortecs")).as_deref(),
            Some("cortecs")
        );
        // The OAuth/Codex spellings fold onto `openai` and share its key.
        assert_eq!(
            catalog_provider_key(Some("chatgpt")).as_deref(),
            Some("openai")
        );
        // No catalog entry exists for these: scan instead of matching nothing.
        assert_eq!(catalog_provider_key(Some("local")), None);
        // Command Code's app name differs from its models.dev provider key.
        assert_eq!(
            catalog_provider_key(Some("command-code")).as_deref(),
            Some("commandcode")
        );
        assert_eq!(
            catalog_provider_key(Some("  Command-Code ")).as_deref(),
            Some("commandcode")
        );
        // xAI's key is its own name, and the `grok` alias resolves to it.
        assert_eq!(catalog_provider_key(Some("xai")).as_deref(), Some("xai"));
        assert_eq!(catalog_provider_key(Some("grok")).as_deref(), Some("xai"));
        assert_eq!(catalog_provider_key(None), None);
        assert_eq!(catalog_provider_key(Some("   ")), None);
    }

    /// `provider://model` round-trips, and the model id survives verbatim —
    /// slashes and colons included.
    #[test]
    fn model_refs_round_trip_through_the_wire_format() {
        let cases = [
            ("openai://gpt-5.5", "openai", "gpt-5.5"),
            (
                "openrouter://deepseek/deepseek-chat",
                "openrouter",
                "deepseek/deepseek-chat",
            ),
            ("local://llama3:8b", "local", "llama3:8b"),
            ("zen://claude-sonnet-4-5", "zen", "claude-sonnet-4-5"),
            (
                "mycustom://some/weird:id-v2",
                "mycustom",
                "some/weird:id-v2",
            ),
        ];
        for (s, provider, model) in cases {
            let r: ModelRef = s.parse().unwrap();
            assert_eq!(r.provider().as_str(), provider, "{s}");
            assert_eq!(r.model(), model, "{s}");
            assert_eq!(r.to_string(), s, "display round-trips: {s}");
            assert_eq!(r.to_string().parse::<ModelRef>().unwrap(), r);
        }
        // The provider half folds on parse, so the render is canonical.
        assert_eq!(
            "  OPENCODE://kimi-k2  "
                .parse::<ModelRef>()
                .unwrap()
                .to_string(),
            "zen://kimi-k2"
        );
        // A typo'd provider still PARSES — resolving it is a later concern.
        let typo: ModelRef = "opencodee://kimi-k2".parse().unwrap();
        assert_eq!(typo.provider().as_str(), "opencodee");
        assert!(!typo.provider().is_builtin());
    }

    /// Both halves are required; whitespace is not a value.
    #[test]
    fn empty_halves_are_rejected() {
        assert_eq!(
            "://gpt-5.5".parse::<ModelRef>(),
            Err(ModelRefError::EmptyProvider)
        );
        assert_eq!(
            "   ://gpt-5.5".parse::<ModelRef>(),
            Err(ModelRefError::EmptyProvider)
        );
        assert_eq!("zen://".parse::<ModelRef>(), Err(ModelRefError::EmptyModel));
        assert_eq!(
            "zen://   ".parse::<ModelRef>(),
            Err(ModelRefError::EmptyModel)
        );
        assert_eq!(
            "gpt-5.5".parse::<ModelRef>(),
            Err(ModelRefError::MissingSeparator)
        );
        assert_eq!(
            ModelRef::new(ProviderName::new(" "), "m"),
            Err(ModelRefError::EmptyProvider)
        );
    }

    /// A `ModelRef` is one string on disk, not a nested struct.
    #[test]
    fn serde_uses_the_single_string_form() {
        let r: ModelRef = "openrouter://deepseek/deepseek-chat".parse().unwrap();
        let json = serde_json::to_string(&r).unwrap();
        assert_eq!(json, "\"openrouter://deepseek/deepseek-chat\"");
        assert_eq!(serde_json::from_str::<ModelRef>(&json).unwrap(), r);
        // Aliases fold through deserialization too.
        assert_eq!(
            serde_json::from_str::<ModelRef>("\"anthropic://claude-opus-4-8\"")
                .unwrap()
                .provider()
                .as_str(),
            "claude"
        );
        // An invalid ref fails to deserialize rather than landing half-formed.
        assert!(serde_json::from_str::<ModelRef>("\"zen://\"").is_err());
        assert!(serde_json::from_str::<ModelRef>("\"gpt-5.5\"").is_err());
        // ProviderName is a plain string too, canonicalized on the way in.
        assert_eq!(
            serde_json::to_string(&ProviderName::new("opencode")).unwrap(),
            "\"zen\""
        );
        assert_eq!(
            serde_json::from_str::<ProviderName>("\"Codex\"").unwrap(),
            ProviderName::new("openai")
        );
    }

    /// `://` decides: with it, a whole identity; without it, a bare model id that
    /// stays intact — slashes and colons and all.
    #[test]
    fn specs_split_on_the_separator_only() {
        assert_eq!(
            "openrouter://deepseek/deepseek-chat"
                .parse::<ModelSpec>()
                .unwrap(),
            ModelSpec::Full("openrouter://deepseek/deepseek-chat".parse().unwrap())
        );
        // A bare id with a slash is a MODEL, not a provider.
        assert_eq!(
            "moonshotai/kimi-k2".parse::<ModelSpec>().unwrap(),
            ModelSpec::ModelOnly("moonshotai/kimi-k2".to_string())
        );
        assert_eq!(
            "llama3:8b".parse::<ModelSpec>().unwrap(),
            ModelSpec::ModelOnly("llama3:8b".to_string())
        );
        assert_eq!("".parse::<ModelSpec>(), Err(ModelRefError::EmptyModel));
        // A TRAILING `://` is the third shape: a provider, with the model left open.
        assert_eq!(
            "zen://".parse::<ModelSpec>().unwrap(),
            ModelSpec::ProviderOnly(ProviderName::new("zen"))
        );
        assert_eq!(
            "  OPENCODE://  ".parse::<ModelSpec>().unwrap(),
            ModelSpec::ProviderOnly(ProviderName::new("zen")),
            "the provider half still folds"
        );
        // …but a `://` with no provider names nothing at all, and is refused — never
        // read as a model id that happens to contain punctuation.
        assert_eq!(
            "://".parse::<ModelSpec>(),
            Err(ModelRefError::EmptyProvider)
        );
        assert_eq!(
            "://gpt-5.5".parse::<ModelSpec>(),
            Err(ModelRefError::EmptyProvider)
        );
        // Display round-trips ALL THREE shapes.
        for s in [
            "openrouter://deepseek/deepseek-chat",
            "moonshotai/kimi-k2",
            "openai://",
        ] {
            assert_eq!(s.parse::<ModelSpec>().unwrap().to_string(), s, "{s}");
            assert_eq!(
                s.parse::<ModelSpec>()
                    .unwrap()
                    .to_string()
                    .parse::<ModelSpec>(),
                s.parse::<ModelSpec>()
            );
        }
    }

    /// `aliases_of` and `has_provider_aliases` read the same table `ProviderName::new`
    /// folds through, so a payload can list exactly what will fold.
    #[test]
    fn aliases_are_listed_from_the_same_table_the_folding_uses() {
        assert_eq!(aliases_of("zen"), &["opencode", "opencode-zen"]);
        assert_eq!(aliases_of("claude"), &["anthropic"]);
        assert_eq!(aliases_of("go"), &["opencode-go"]);
        assert_eq!(aliases_of("openai"), &["chatgpt", "codex", "openai-oauth"]);
        assert_eq!(aliases_of("local"), &["infr"]);
        assert_eq!(aliases_of("xai"), &["grok"]);
        // Every listed alias folds onto the canonical it was listed under.
        for canonical in ["zen", "go", "claude", "openai", "local", "xai"] {
            for alias in aliases_of(canonical) {
                assert_eq!(ProviderName::new(alias).as_str(), canonical, "{alias}");
            }
        }
        // No aliases: a plain preset or a custom name.
        assert!(aliases_of("deepseek").is_empty());
        assert!(aliases_of("mycustom").is_empty());
        assert!(has_provider_aliases("opencode"));
        assert!(has_provider_aliases("  ANTHROPIC "));
        assert!(has_provider_aliases("zen"));
        // Names that are also model-id namespaces stay model ids.
        assert!(!has_provider_aliases("deepseek"));
        assert!(!has_provider_aliases("moonshotai"));
        assert!(!has_provider_aliases("mycustom"));
    }

    /// A single `/` after a provider name is the separator mistake the spec type
    /// exists to catch: it used to parse as a model id on the CURRENT provider.
    #[test]
    fn a_single_slash_spec_named_like_a_provider_is_refused() {
        let err = "opencode/x".parse::<ModelSpec>().unwrap_err().to_string();
        assert!(
            err.contains("'opencode/x' looks like a `provider://model`"),
            "{err}"
        );
        assert!(err.contains("opencode://x"), "it names the fix: {err}");

        // A model id legitimately containing `/` still parses as model-only — its
        // prefix is not a provider name.
        assert_eq!(
            "deepseek/deepseek-chat".parse::<ModelSpec>().unwrap(),
            ModelSpec::ModelOnly("deepseek/deepseek-chat".to_string())
        );
        assert_eq!(
            "moonshotai/kimi-k2".parse::<ModelSpec>().unwrap(),
            ModelSpec::ModelOnly("moonshotai/kimi-k2".to_string())
        );
        // A provider alias that is ALSO a model-id namespace keeps parsing as a
        // model id: OpenCode configs write `anthropic/claude-sonnet-4`, and
        // OpenRouter ids are written `openai/gpt-5`.
        assert_eq!(
            "anthropic/claude-sonnet-4".parse::<ModelSpec>().unwrap(),
            ModelSpec::ModelOnly("anthropic/claude-sonnet-4".to_string())
        );
        assert_eq!(
            "openai/gpt-5".parse::<ModelSpec>().unwrap(),
            ModelSpec::ModelOnly("openai/gpt-5".to_string()),
            "both namespaces in the exception list, not just one"
        );
        // The real separator still parses as before.
        assert_eq!(
            "zen://x".parse::<ModelSpec>().unwrap(),
            ModelSpec::Full("zen://x".parse().unwrap())
        );
        // `grok` is a provider alias now, so `grok/<model>` is the separator
        // mistake too — no vendor id is written `grok/…`.
        let err = "grok/gpt-5.5".parse::<ModelSpec>().unwrap_err().to_string();
        assert!(err.contains("grok://gpt-5.5"), "{err}");
    }

    /// `apply` is deliberately PARTIAL. A `provider://` has no answer without a
    /// policy — "which model on that provider?" — and hrdr has two that must never be
    /// merged (interactive: the last-used store; programmatic: the provider's declared
    /// model, never the store). Answering `None` here is what forces every call site
    /// to say which one it is, instead of one of them quietly inheriting the other's.
    #[test]
    fn a_provider_only_spec_has_no_answer_without_a_policy() {
        let base: ModelRef = "zen://kimi-k2".parse().unwrap();
        let spec: ModelSpec = "openai://".parse().unwrap();
        assert_eq!(spec.apply(&base), None);
        assert_eq!(
            spec.provider(),
            Some(&ProviderName::new("openai")),
            "…but it does name the provider a policy is to be applied to"
        );
        // The model of the provider being LEFT is never the answer, in any shape.
        assert_ne!(spec.apply(&base), Some(base.clone()));
        // The complete shapes still answer for themselves.
        assert_eq!(
            "gpt-5.5".parse::<ModelSpec>().unwrap().provider(),
            None,
            "a bare model id names no provider"
        );
    }

    /// A spec is one string on disk too — exactly what the user typed. It is the
    /// type of every model-naming key now (`model = …` in config.toml, an agent
    /// profile's `model:`, `subagent_model`), so what a config carries is what a
    /// `/model` switch would have accepted.
    #[test]
    fn a_spec_serializes_as_the_one_string_it_was_written_as() {
        for s in [
            "openrouter://deepseek/deepseek-chat",
            "moonshotai/kimi-k2",
            "llama3:8b",
        ] {
            let spec: ModelSpec = s.parse().unwrap();
            let json = serde_json::to_string(&spec).unwrap();
            assert_eq!(json, format!("\"{s}\""));
            assert_eq!(serde_json::from_str::<ModelSpec>(&json).unwrap(), spec);
        }
        // The provider half still folds through deserialization.
        assert_eq!(
            serde_json::from_str::<ModelSpec>("\"anthropic://claude-opus-4-8\"").unwrap(),
            ModelSpec::Full("claude://claude-opus-4-8".parse().unwrap())
        );
        // The provider-only shape is one string on disk too — `model = "openai://"`.
        assert_eq!(
            serde_json::to_string(&ModelSpec::ProviderOnly(ProviderName::new("openai"))).unwrap(),
            "\"openai://\""
        );
        assert_eq!(
            serde_json::from_str::<ModelSpec>("\"zen://\"").unwrap(),
            ModelSpec::ProviderOnly(ProviderName::new("zen"))
        );
        // A string naming NOTHING is still refused.
        assert!(serde_json::from_str::<ModelSpec>("\"://\"").is_err());
        assert!(serde_json::from_str::<ModelSpec>("\"\"").is_err());
    }

    /// `apply` is total: a full spec replaces the identity, a bare model keeps the
    /// provider in use.
    #[test]
    fn apply_keeps_the_base_provider_for_a_bare_model() {
        let base: ModelRef = "zen://kimi-k2".parse().unwrap();
        assert_eq!(
            "grok-code".parse::<ModelSpec>().unwrap().apply(&base),
            Some("zen://grok-code".parse::<ModelRef>().unwrap())
        );
        assert_eq!(
            "local://llama3:8b"
                .parse::<ModelSpec>()
                .unwrap()
                .apply(&base),
            Some("local://llama3:8b".parse::<ModelRef>().unwrap())
        );
        // The base is untouched by a bare-model apply.
        assert_eq!(base.to_string(), "zen://kimi-k2");
    }

    /// The catalog-key bug this type exists to kill: hrdr's `zen` is models.dev's
    /// `opencode`. Handing the RAW name to the catalog never matches, so it falls
    /// through to its "smallest window any provider reports" scan and returns a
    /// plausible-but-wrong number.
    #[test]
    fn zen_resolves_through_the_opencode_catalog_key_not_the_min_scan() {
        let catalog = serde_json::json!({
            "opencode": { "models": {
                "kimi-k2": { "limit": { "context": 256_000 } },
            }},
            // A decoy serving the same model id with a much smaller window: what
            // the min-scan fallback would have returned.
            "decoy": { "models": {
                "kimi-k2": { "limit": { "context": 8_000 } },
            }},
        });
        let window = |p: Option<&str>| hrdr_llm::catalog::lookup(&catalog, p, "kimi-k2");

        // The bug: the raw app name is not a catalog key, so the scan wins.
        assert_eq!(window(Some("zen")), Some(8_000), "the old, wrong answer");
        // The fix: route through the catalog key.
        assert_eq!(
            window(catalog_provider_key(Some("zen")).as_deref()),
            Some(256_000)
        );
        // Same for the other renamed built-ins.
        let go = serde_json::json!({
            "opencode-go": { "models": { "m": { "limit": { "context": 1_000_000 } } } },
            "decoy": { "models": { "m": { "limit": { "context": 4_000 } } } },
        });
        assert_eq!(
            hrdr_llm::catalog::lookup(&go, catalog_provider_key(Some("go")).as_deref(), "m"),
            Some(1_000_000)
        );
        let claude = serde_json::json!({
            "anthropic": { "models": { "m": { "limit": { "context": 200_000 } } } },
            "decoy": { "models": { "m": { "limit": { "context": 4_000 } } } },
        });
        assert_eq!(
            hrdr_llm::catalog::lookup(
                &claude,
                catalog_provider_key(Some("claude")).as_deref(),
                "m"
            ),
            Some(200_000)
        );
    }

    // ── deterministic property / fuzz-style stress tests ──────────────────────

    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }
    }

    #[test]
    fn prop_model_ref_spec_and_provider_name_fuzz_and_round_trip() {
        const PIECES: &[&str] = &[
            "",
            " ",
            "  ",
            "\t",
            "\n",
            ":",
            "://",
            "/",
            "//",
            ":/:",
            "zen",
            "OPENCODE",
            "opencode-zen",
            "go",
            "opencode-go",
            "claude",
            "anthropic",
            "openai",
            "chatgpt",
            "codex",
            "openai-oauth",
            "local",
            "infr",
            "deepseek",
            "openrouter",
            "custom-prov",
            "deepseek-chat",
            "claude-sonnet-4-5",
            "gpt-5.5",
            "llama3:8b",
            "model/with/slashes",
            "€",
            "🦀",
            "\0",
            "\x1b",
        ];

        let base: ModelRef = "zen://kimi-k2".parse().unwrap();
        let mut rng = Rng(0x30DE_19EF_0000_000A);

        // Explicit edge cases first, then 500 generated/mutated strings.
        let mut inputs: Vec<String> = vec![
            "".into(),
            "   ".into(),
            "://".into(),
            "://model".into(),
            "zen://".into(),
            "zen://   ".into(),
            "://://".into(),
            "a://b://c".into(),
            "a://b://".into(),
            "opencode/x".into(),
            "anthropic/claude-sonnet-4".into(),
            "openai/gpt-5".into(),
            "x".repeat(512),
            format!("{}://{}", "p".repeat(256), "m".repeat(256)),
        ];

        for _ in 0..500 {
            let parts = rng.gen_range(8);
            let mut s = String::new();
            for _ in 0..parts {
                s.push_str(PIECES[rng.gen_range(PIECES.len())]);
            }
            inputs.push(s);
        }

        for (case, s) in inputs.iter().enumerate() {
            // ProviderName: total and idempotent.
            let pn = ProviderName::new(s);
            assert_eq!(
                ProviderName::new(pn.as_str()),
                pn,
                "case {case}: ProviderName::new not idempotent on {s:?}"
            );
            let _ = catalog_provider_key(Some(s));
            let _ = has_provider_aliases(s);

            // ModelRef: no panic; every Ok round-trips via Display and serde.
            if let Ok(mr) = s.parse::<ModelRef>() {
                assert!(!mr.provider().as_str().is_empty(), "case {case}: {s:?}");
                assert!(!mr.model().is_empty(), "case {case}: {s:?}");
                let rendered = mr.to_string();
                assert_eq!(
                    rendered.parse::<ModelRef>(),
                    Ok(mr.clone()),
                    "case {case}: ModelRef round-trip failed for {s:?} -> {rendered:?}"
                );
                let json = serde_json::to_string(&mr).unwrap();
                assert_eq!(
                    serde_json::from_str::<ModelRef>(&json).unwrap(),
                    mr,
                    "case {case}: ModelRef serde round-trip failed for {s:?}"
                );
            }

            // ModelSpec: no panic; every Ok round-trips via Display and serde.
            if let Ok(ms) = s.parse::<ModelSpec>() {
                let rendered = ms.to_string();
                assert_eq!(
                    rendered.parse::<ModelSpec>(),
                    Ok(ms.clone()),
                    "case {case}: ModelSpec round-trip failed for {s:?} -> {rendered:?}"
                );
                let json = serde_json::to_string(&ms).unwrap();
                assert_eq!(
                    serde_json::from_str::<ModelSpec>(&json).unwrap(),
                    ms,
                    "case {case}: ModelSpec serde round-trip failed for {s:?}"
                );
                let applied = ms.apply(&base);
                assert_eq!(
                    applied.is_none(),
                    matches!(ms, ModelSpec::ProviderOnly(_)),
                    "case {case}: apply contract mismatch for {ms:?}"
                );
            }
        }
    }
}
