//! The `/login` setup wizard: pick a provider, enter an API key, save it to the
//! dedicated credential store ([`hrdr_agent::save_auth_token`]), and make it the
//! default. Renderer-independent — the caller keeps an `Option<LoginWizard>` in
//! a modal slot and, while it's `Some`, routes every submitted line to
//! [`LoginWizard::step`] instead of the model or the slash dispatcher.

use crate::commands::{
    BrowserLoginOutcome,
    BrowserLoginStart,
    CommandHost,
    apply_provider_or_pick,
};

/// A running `/login` conversation. Cloneable so a frontend can hold it in
/// whatever state cell it uses.
#[derive(Clone)]
pub struct LoginWizard {
    step: Step,
}

#[derive(Clone)]
enum Step {
    /// Waiting for the provider pick (number or name).
    Provider,
    /// Waiting for the API key for the chosen provider.
    Key { name: String },
}

/// What a wizard picker line resolved to.
enum ProviderPick {
    /// A 1-based index into the CHOICE list — carries the row (and its route).
    Choice(LoginProviderChoice),
    /// A free-form provider name (lower-cased): a built-in typed by name, or a
    /// custom `[providers.<name>]`. Its route is derived when picked.
    Name(String),
}

/// Resolve a wizard picker line against the CHOICE list: a valid 1-based index
/// selects that row (so its explicit [`LoginRoute`] is carried, distinguishing the
/// two rows of a dual-auth provider); anything else is a free-form provider name.
///
/// Indexing the choice list — not `BUILTIN_PROVIDERS` — is what keeps the number a
/// user sees in the prompt aligned with the row it selects now that `openai` and
/// `openrouter` each contribute two rows.
fn parse_provider_pick(line: &str, choices: &[LoginProviderChoice]) -> ProviderPick {
    if let Ok(n) = line.parse::<usize>()
        && (1..=choices.len()).contains(&n)
    {
        return ProviderPick::Choice(choices[n - 1].clone());
    }
    ProviderPick::Name(line.to_ascii_lowercase())
}

/// Friendly label for a built-in provider name (used by the key-entry warning
/// and the browser-open copy — the picker rows carry their own labels, see
/// [`login_provider_choices`]).
fn provider_label(name: &str) -> &'static str {
    match name {
        "zen" => "OpenCode Zen/Go",
        "go" => "OpenCode Zen/Go",
        "openai" => "OpenAI",
        "openrouter" => "OpenRouter",
        "claude" => "Anthropic (Claude)",
        "deepseek" => "DeepSeek",
        "command-code" => "Command Code",
        "xai" | "grok" => "xAI (Grok)",
        "chatgpt" | "codex" | "openai-oauth" => "ChatGPT subscription",
        "local" => "self-hosted, no key",
        _ => "",
    }
}

/// Whether `name` authenticates via an OAuth browser flow rather than a pasted
/// API key. The ChatGPT aliases are owned by `hrdr_agent`, not re-listed here.
fn is_oauth_login(name: &str) -> bool {
    name == "openrouter" || hrdr_agent::is_chatgpt_provider_name(name)
}

/// One login ROUTE the flow offers (one modal picker row). A provider can expose
/// more than one — `openai` and `openrouter` each get a key row and a browser
/// row — so the row carries its own [`route`](Self::route): the picker dispatches
/// on the chosen row, never by re-deriving from the (shared) `name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginProviderChoice {
    /// The provider this row configures. Not unique across rows: both `openai`
    /// rows carry `"openai"`, distinguished only by [`route`](Self::route).
    pub name: String,
    /// Friendly label ("OpenAI (API key)", "ChatGPT subscription (browser login)", …).
    pub label: String,
    /// How this row authenticates: "browser login", "API key", or "no key needed".
    pub detail: String,
    /// The login flow this row drives — carried explicitly so the two rows of a
    /// dual-auth provider dispatch differently despite the shared `name`.
    pub route: LoginRoute,
}

/// The built-in providers as login choices, in registry order. `openai` and
/// `openrouter` each emit TWO rows (an API-key row and a browser-login row); every
/// other built-in emits one (keyless for a non-remote endpoint, key otherwise).
pub fn login_provider_choices() -> Vec<LoginProviderChoice> {
    let mut out = Vec::new();
    for name in hrdr_agent::BUILTIN_PROVIDERS {
        match *name {
            // OpenAI: paste an API key (standard endpoint), sign in with
            // ChatGPT to use its plan, OR the older ChatGPT subscription
            // browser login (Codex OAuth). Same provider slot; one credential
            // replaces the other at resolve time (key beats a login).
            "openai" => {
                out.push(LoginProviderChoice {
                    name: "openai".to_string(),
                    label: "OpenAI/ChatGPT".to_string(),
                    detail: "API Key".to_string(),
                    route: LoginRoute::Key,
                });
                out.push(LoginProviderChoice {
                    name: "openai".to_string(),
                    label: crate::CHATGPT_SIGN_IN_LABEL.to_string(),
                    detail: "your ChatGPT plan".to_string(),
                    route: LoginRoute::ChatGpt,
                });
                out.push(LoginProviderChoice {
                    name: "openai".to_string(),
                    label: "OpenAI/ChatGPT".to_string(),
                    detail: "OAuth".to_string(),
                    route: LoginRoute::Browser,
                });
            }
            // OpenRouter: paste an API key OR a browser login that MINTS an API
            // key (PKCE) — both land as a key in the `openrouter` slot.
            "openrouter" => {
                out.push(LoginProviderChoice {
                    name: "openrouter".to_string(),
                    label: "OpenRouter".to_string(),
                    detail: "API Key".to_string(),
                    route: LoginRoute::Key,
                });
                out.push(LoginProviderChoice {
                    name: "openrouter".to_string(),
                    label: "OpenRouter".to_string(),
                    detail: "OAuth".to_string(),
                    route: LoginRoute::Browser,
                });
            }
            // OpenCode Zen and Go share one account (the same `OPENCODE_API_KEY`),
            // so they collapse to a SINGLE login row on the `zen` slot — logging in
            // there authenticates both. `go` therefore emits no row of its own.
            "go" => {}
            other => {
                let keyless = hrdr_agent::builtin_provider(other).is_some_and(|p| !p.remote);
                let (label, detail) = match other {
                    "zen" => ("OpenCode Zen/Go", "API Key"),
                    "claude" => ("Anthropic (Claude)", "API key"),
                    "local" => ("self-hosted, no key (local)", "no key needed"),
                    _ => (
                        provider_label(other),
                        if keyless { "no key needed" } else { "API key" },
                    ),
                };
                out.push(LoginProviderChoice {
                    name: other.to_string(),
                    label: label.to_string(),
                    detail: detail.to_string(),
                    route: if keyless {
                        LoginRoute::Keyless
                    } else {
                        LoginRoute::Key
                    },
                });
            }
        }
    }
    out
}

/// The lowercase haystack [`filter_login_providers`] matches against: the
/// space-joined `"name label detail"`, precomputed once per picker open.
pub fn login_provider_haystack(c: &LoginProviderChoice) -> String {
    format!("{} {} {}", c.name, c.label, c.detail).to_lowercase()
}

/// Case-insensitive fuzzy filter over precomputed login haystacks (built by
/// [`login_provider_haystack`]).
pub fn filter_login_providers(haystacks: &[String], query: &str) -> Vec<usize> {
    hrdr_agent::fuzzy_filter(haystacks, query)
}

/// Outcome of picking a provider in the login flow.
pub enum LoginPick {
    /// The flow finished (keyless endpoint applied, OAuth flow launched, or
    /// the pick failed with a message already shown).
    Done,
    /// A remote key-based provider: prompt for its API key next.
    NeedsKey { name: String },
}

/// How a picked provider authenticates — decided by the RESOLVED trust kind, not
/// the provider spelling, so a `Custom` shadow named `openrouter`/`chatgpt` is
/// routed to key entry, never a browser flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginRoute {
    /// Trusted ChatGPT OAuth, or the built-in OpenRouter: a browser login.
    Browser,
    /// "Continue with ChatGPT": its accounts and browser sign-in. Only the
    /// picker row takes it; no typed name derives it.
    ChatGpt,
    /// A keyless self-hosted endpoint: apply directly, no key.
    Keyless,
    /// A remote key-based provider (including any custom shadow): needs a key.
    Key,
}

/// Route a resolved provider to its login flow by trust kind.
///
/// - `ChatGptOAuth` (built-in ChatGPT only) → browser.
/// - `BuiltIn` + an OAuth name (`openrouter`) → browser. `is_oauth_login` is
///   name-based and true for a custom `openrouter` shadow too, so the `BuiltIn`
///   kind is what distinguishes the built-in from a shadow.
/// - keyless (`remote == false`) → keyless.
/// - everything else (remote key providers, all `Custom` shadows) → key.
pub fn login_route(name: &str, resolved: &hrdr_agent::ResolvedProvider) -> LoginRoute {
    use hrdr_agent::ResolvedProviderKind as K;
    match resolved.kind {
        K::ChatGptOAuth => LoginRoute::Browser,
        K::BuiltIn if is_oauth_login(name) => LoginRoute::Browser,
        _ if !resolved.remote => LoginRoute::Keyless,
        _ => LoginRoute::Key,
    }
}

/// Act on a provider pick BY NAME — the free-form typed path (a wizard line that
/// isn't a picker index), where there is no row to carry a route, so the route is
/// derived from the resolved trust kind ([`login_route`]). Launch the OAuth flow,
/// apply a keyless endpoint, or report that an API key is needed next.
pub fn login_pick_provider(name: &str, host: &mut dyn CommandHost) -> LoginPick {
    let name = name.to_ascii_lowercase();
    let Some(p) = host.resolve_provider(&name) else {
        host.info(format!(
            "unknown provider '{name}' — pick a built-in or configured name."
        ));
        return LoginPick::Done;
    };
    login_dispatch(&name, login_route(&name, &p), host)
}

/// Act on a picked CHOICE by its explicit [`route`](LoginProviderChoice::route) —
/// the picker path. This is the ONLY way to drive a dual-auth provider correctly:
/// its two rows share a `name` and differ only by route, so re-deriving the route
/// from the name (as [`login_pick_provider`] must, having only a name) would
/// collapse them. Launch the OAuth flow, apply a keyless endpoint, or report that
/// an API key is needed next.
pub fn login_pick_choice(choice: &LoginProviderChoice, host: &mut dyn CommandHost) -> LoginPick {
    let name = choice.name.to_ascii_lowercase();
    if host.resolve_provider(&name).is_none() {
        host.info(format!(
            "unknown provider '{name}' — pick a built-in or configured name."
        ));
        return LoginPick::Done;
    }
    login_dispatch(&name, choice.route, host)
}

/// Dispatch a resolved `(name, route)` to its login flow — the shared core of
/// [`login_pick_provider`] and [`login_pick_choice`].
fn login_dispatch(name: &str, route: LoginRoute, host: &mut dyn CommandHost) -> LoginPick {
    match route {
        // Browser login: launch it (the wizard/non-TUI path persists + reports on
        // completion; the TUI intercepts this route before calling here and manages
        // its own typed pending state instead).
        LoginRoute::Browser => {
            start_oauth_login(name, host);
            LoginPick::Done
        }
        LoginRoute::ChatGpt => {
            host.begin_chatgpt_login();
            LoginPick::Done
        }
        // A keyless (self-hosted) endpoint needs no API key — apply and finish.
        LoginRoute::Keyless => {
            apply_keyless(name, host);
            LoginPick::Done
        }
        LoginRoute::Key => LoginPick::NeedsKey {
            name: name.to_string(),
        },
    }
}

/// Apply a keyless (self-hosted) endpoint and persist it as the default provider.
fn apply_keyless(name: &str, host: &mut dyn CommandHost) {
    match apply_provider_or_pick(host, name) {
        Ok((p, reference)) => {
            host.persist_setting(
                "model",
                hrdr_agent::ConfigValue::Str(&reference.to_string()),
            );
            host.info(format!(
                "✓ using {name} ({}). No API key needed; set {reference} as your default.",
                hrdr_agent::display_endpoint(&p.base_url)
            ));
        }
        // A provider that can't name a model has already said so and opened the
        // picker (`apply_provider_or_pick`); anything else is a real failure.
        Err(crate::ProviderSwitchError::NeedsModel { .. }) => {}
        Err(e) => host.info(e.to_string()),
    }
}

/// The plaintext-storage warning shown before the key is entered.
pub fn login_key_warning(name: &str, unix_style_paths: bool) -> String {
    format!(
        "Enter your API key for {name} ({}).\n⚠ It will be saved in PLAINTEXT at {} — anyone \
         who can read that file can use the key.",
        provider_label(name),
        auth_location(unix_style_paths),
    )
}

/// Save the entered key and switch the live session to `name` (persisting it
/// as the default provider). Shared by the wizard and the TUI's login modal.
pub fn login_enter_key(name: &str, key: &str, host: &mut dyn CommandHost) {
    // Save first so the credential survives even if the live switch races a
    // busy turn; report the exact path back to the user.
    let saved = match hrdr_agent::save_auth_token(name, key, host.unix_style_paths()) {
        Ok(path) => hrdr_tools::display_path(&path, host.unix_style_paths()),
        Err(e) => {
            host.info(format!("couldn't save the API key: {e}"));
            return;
        }
    };
    // The new key may fix a provider whose earlier `/v1/models` listing was
    // refused; let the frontend refetch its list regardless of the switch below.
    // If `apply_provider_or_pick` then opens the picker, its queued stale pass
    // may overlap this forced fetch for the same provider: the overlap is
    // intentional and safe (idempotent GETs, atomic cache writes, last write
    // wins with the same credential).
    host.refresh_provider_models(name);
    match apply_provider_or_pick(host, name) {
        Ok((p, reference)) => {
            host.persist_setting(
                "model",
                hrdr_agent::ConfigValue::Str(&reference.to_string()),
            );
            host.info(format!(
                "✓ logged in to {name} ({}). Key saved to {saved}; set {reference} as your \
                 default.",
                hrdr_agent::display_endpoint(&p.base_url)
            ));
        }
        // `NeedsModel` is not a failure — the picker is already open on this
        // provider's models, and the key is saved either way. The model isn't
        // chosen yet, so nothing is persisted here; picking one with the default
        // shortcut records it as `provider://model`.
        Err(crate::ProviderSwitchError::NeedsModel { .. }) => {
            host.info(format!("✓ logged in to {name}. Key saved to {saved}."));
        }
        Err(e) => host.info(format!("key saved to {saved}, but the switch failed: {e}")),
    }
}

/// The provider-picker prompt (numbered login rows + free-form name). The numbers
/// index the CHOICE list, so `openai`/`openrouter` each show their two rows.
fn provider_prompt() -> String {
    let mut s = String::from("🔑 /login — pick a login method:\n");
    for (i, c) in login_provider_choices().iter().enumerate() {
        s.push_str(&format!("  {}. {} — {}\n", i + 1, c.label, c.detail));
    }
    s.push_str("Type a number or a provider name. /cancel to abort.");
    s
}

/// Where credentials are written, for the on-wizard warning.
fn auth_location(unix_style_paths: bool) -> String {
    hrdr_agent::auth_file_path()
        .map(|p| hrdr_tools::display_path(&p, unix_style_paths))
        .unwrap_or_else(|| "the hrdr config directory".to_string())
}

impl LoginWizard {
    /// Whether the wizard is currently waiting for the API key line: the
    /// frontend should mask the input pane while this is `true` (the key
    /// itself is already kept out of history/transcript/session — see
    /// `Self::enter_key` — but it was still fully visible on screen as
    /// typed).
    pub fn wants_secret_input(&self) -> bool {
        matches!(self.step, Step::Key { .. })
    }

    /// Begin the wizard: emit the provider picker and return the initial state.
    pub fn start(host: &mut dyn CommandHost) -> Self {
        host.info(provider_prompt());
        Self {
            step: Step::Provider,
        }
    }

    /// Feed one submitted line to the wizard. Returns `true` when the flow is
    /// finished (completed or cancelled) and the frontend should drop its modal
    /// slot; `false` to keep capturing input.
    pub fn step(&mut self, line: &str, host: &mut dyn CommandHost) -> bool {
        let line = line.trim();
        if line.eq_ignore_ascii_case("/cancel") || line.eq_ignore_ascii_case("cancel") {
            host.info("login cancelled.".to_string());
            return true;
        }
        match &self.step {
            Step::Provider => self.pick_provider(line, host),
            Step::Key { name } => {
                let name = name.clone();
                self.enter_key(&name, line, host)
            }
        }
    }

    /// Provider step: resolve the pick against the choice list (a number carries
    /// the row's route; a name derives it), skip the key for a keyless endpoint or
    /// launch the browser flow, else advance to the key prompt.
    fn pick_provider(&mut self, line: &str, host: &mut dyn CommandHost) -> bool {
        if line.is_empty() {
            host.info("pick a number or a provider name, or /cancel.".to_string());
            return false;
        }
        let pick = match parse_provider_pick(line, &login_provider_choices()) {
            // A numbered row carries its own route — dispatch on that.
            ProviderPick::Choice(choice) => login_pick_choice(&choice, host),
            // A typed name derives its route from the resolved trust kind.
            ProviderPick::Name(name) => {
                if host.resolve_provider(&name).is_none() {
                    host.info(format!(
                        "unknown provider '{name}' — pick a number, or a built-in / configured \
                         name."
                    ));
                    return false;
                }
                login_pick_provider(&name, host)
            }
        };
        match pick {
            LoginPick::Done => true,
            LoginPick::NeedsKey { name } => {
                host.info(format!(
                    "{}\nPaste the key, or /cancel to abort.",
                    login_key_warning(&name, host.unix_style_paths())
                ));
                self.step = Step::Key { name };
                false
            }
        }
    }

    /// Key step: save the credential, switch the live session, and persist the
    /// provider as the default.
    fn enter_key(&mut self, name: &str, line: &str, host: &mut dyn CommandHost) -> bool {
        if line.is_empty() {
            host.info("paste your API key, or /cancel to abort.".to_string());
            return false;
        }
        login_enter_key(name, line, host);
        true
    }
}

/// Launch a browser OAuth login for `name`, returning a [`BrowserLoginStart`]
/// whose `future` performs ONLY the callback + token exchange + credential save
/// (no provider switch, no default persistence, no UI). The URL is printed +
/// opened here (via `open_browser`) and deliberately not carried in the returned
/// value. `login_id` lets the caller reject a stale/duplicate login's result.
///
/// The callback listener is bound BEFORE the browser opens, so a port that is
/// already taken — e.g. pre-squatted by another local process — fails the login
/// here (`Err`) instead of capturing the browser's redirect.
///
/// `Ok(None)` only when `name` is not a browser-login provider (caller should have
/// routed via the chosen row's [`LoginRoute`] first; see `browser_login_provider`).
pub fn browser_login_start(
    name: &str,
    login_id: u64,
    host: &mut dyn CommandHost,
) -> Result<Option<BrowserLoginStart>, String> {
    // A browser login has only two shapes, keyed off the target slot.
    let Some(target) = browser_login_provider(name) else {
        return Ok(None);
    };
    // The name picks the flow, but only a built-in may take it. A picker row's
    // route is fixed per built-in name, so without this a `[providers.openrouter]`
    // pointed elsewhere would get the key OpenRouter mints, stored in the slot
    // that custom provider then reads.
    if host
        .resolve_provider(name)
        .is_none_or(|p| p.kind == hrdr_agent::ResolvedProviderKind::Custom)
    {
        return Err(format!(
            "'{name}' is a custom provider in your config, so it has no browser login — log \
             in to it with an API key"
        ));
    }
    let unix_style_paths = host.unix_style_paths();
    let (verifier, challenge) = hrdr_agent::generate_pkce();

    if target == "openrouter" {
        let label = "OpenRouter";
        // Bind the callback listener BEFORE opening the browser: a port that is
        // already taken must fail the login here, not capture the redirect.
        // OpenRouter's callback URL is constructed by us and handed to the
        // provider, so any port works — ask the OS for an ephemeral one.
        let listener = hrdr_agent::bind_callback_listener(0)
            .map_err(|e| format!("cannot bind the OAuth callback listener: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("cannot read the OAuth callback listener port: {e}"))?
            .port();
        // OpenRouter's OAuth PKCE flow carries `state` in the callback URL and
        // echoes it back with `code` — mint one for CSRF defence, so a local
        // prober can't inject a forged callback with an attacker's code.
        let state = hrdr_agent::generate_state();
        let callback = hrdr_agent::openrouter_callback_url(port, &state);
        let url = hrdr_agent::openrouter_authorize_url(&callback, &challenge);
        open_browser(&url, label, "5 minutes", host);
        let future = Box::pin(async move {
            let (token_saved, error) =
                match openrouter_exchange_and_save(listener, &verifier, &state, unix_style_paths)
                    .await
                {
                    Ok(()) => (true, None),
                    Err(e) => (false, Some(login_failure(&e))),
                };
            BrowserLoginOutcome {
                login_id,
                provider: "openrouter".to_string(),
                token_saved,
                error,
            }
        });
        return Ok(Some(BrowserLoginStart {
            login_id,
            provider: "openrouter".to_string(),
            future,
        }));
    }

    // The merged `openai` slot (target == "openai"): a ChatGPT (Codex)
    // subscription login. The whole callback+exchange+save is wrapped in the
    // 60-minute backstop (not the 5-minute OpenRouter deadline).
    let label = "ChatGPT subscription";
    // The OpenAI redirect URI is registered with the provider at this exact
    // port, so it must bind 1455 — and must bind BEFORE the browser opens, so a
    // pre-squatted port fails the login here instead of capturing the redirect.
    let listener =
        hrdr_agent::bind_callback_listener(hrdr_agent::OPENAI_OAUTH_PORT).map_err(|e| {
            format!(
                "cannot bind the OAuth callback listener on port {} (is another process using \
                 it?): {e}",
                hrdr_agent::OPENAI_OAUTH_PORT
            )
        })?;
    let state = hrdr_agent::generate_state();
    let redirect = hrdr_agent::OPENAI_REDIRECT_URI.to_string();
    let url = hrdr_agent::openai_authorize_url(&redirect, &challenge, &state);
    host.info(
        "⚠ This signs in with your ChatGPT subscription for use in a third-party tool.".to_string(),
    );
    open_browser(&url, label, "60 minutes", host);
    let future = Box::pin(async move {
        let flow =
            chatgpt_exchange_and_save(listener, &verifier, &state, &redirect, unix_style_paths);
        let (token_saved, error) =
            match tokio::time::timeout(hrdr_agent::CHATGPT_LOGIN_BACKSTOP, flow).await {
                Ok(Ok(())) => (true, None),
                Ok(Err(e)) => (false, Some(login_failure(&e))),
                Err(_) => (false, Some("ChatGPT login timed out".to_string())),
            };
        // The OAuth credential is stored in — and resolved from — the merged
        // `openai` slot, so the login outcome (and the switch it drives) targets
        // `openai`, not the old `chatgpt` spelling.
        BrowserLoginOutcome {
            login_id,
            provider: "openai".to_string(),
            token_saved,
            error,
        }
    });
    Ok(Some(BrowserLoginStart {
        login_id,
        provider: "openai".to_string(),
        future,
    }))
}

/// A failed browser login's reason: the whole chain, so a network failure
/// says what failed beneath "requesting an OpenRouter API key". The flows keep
/// tokens, codes and response bodies out of their errors, so the chain is safe
/// to show.
fn login_failure(e: &anyhow::Error) -> String {
    format!("{e:#}")
}

/// The provider slot a browser login targets, or `None` when `name` is not a
/// browser-login provider (the caller should have routed via the chosen row's
/// [`LoginRoute`] first; this is also the guard that keeps an unexpected name from
/// silently launching an OAuth flow):
///
/// * `openrouter` → the `openrouter` key slot (PKCE mints an API key);
/// * `openai` (and the `chatgpt`/`codex`/`openai-oauth` aliases, for a typed
///   name) → the merged `openai` OAuth slot (the Codex subscription flow).
fn browser_login_provider(name: &str) -> Option<&'static str> {
    if name == "openrouter" {
        Some("openrouter")
    } else if name == "openai" || hrdr_agent::is_chatgpt_provider_name(name) {
        Some("openai")
    } else {
        None
    }
}

/// A sanitized completion line for a finished browser login, and (on success)
/// persist the provider as the default. Shared by the non-TUI wizard path; the
/// TUI additionally performs a live switch + model refresh.
pub fn browser_login_completion_line(
    outcome: &BrowserLoginOutcome,
    unix_style_paths: bool,
) -> String {
    if outcome.token_saved {
        // Seed a usable default model, so the next start (this path does no live
        // switch) lands on a talkable model rather than stalling.
        record_oauth_default_model(&outcome.provider);
        // Persist the default as one `provider://model` value — never a separate
        // `provider` key (the config loader rejects the old split layout). A
        // provider with a known default model (ChatGPT) is persisted; one without
        // (OpenRouter) is left for the user's `/model` pick to record.
        let default_saved = if outcome.provider == "openai" {
            hrdr_agent::persist_setting(
                "model",
                hrdr_agent::ConfigValue::Str(&format!(
                    "openai://{}",
                    hrdr_agent::CHATGPT_DEFAULT_MODEL
                )),
                unix_style_paths,
            )
            .map(drop)
        } else {
            Ok(())
        };
        match outcome.provider.as_str() {
            "openrouter" => "✓ logged in to OpenRouter. Key saved — pick a model with /model \
                             to use it now."
                .to_string(),
            _ => chatgpt_signed_in_line(default_saved),
        }
    } else {
        format!(
            "{} login failed: {}",
            outcome.provider,
            outcome.error.as_deref().unwrap_or("unknown error")
        )
    }
}

/// The line for a saved ChatGPT login, which also says whether the default model
/// was saved: a config file that cannot be written must not read as "set as your
/// default" when the next start will not use it.
fn chatgpt_signed_in_line(default_saved: anyhow::Result<()>) -> String {
    match default_saved {
        Ok(()) => format!(
            "✓ signed in with ChatGPT. Tokens saved and set as your default (model \
             {}) — /model to switch models.",
            hrdr_agent::CHATGPT_DEFAULT_MODEL
        ),
        Err(e) => format!(
            "✓ signed in with ChatGPT. Tokens saved, but it could not be set as your \
             default ({e:#}) — /model to pick a model."
        ),
    }
}

/// Seed the post-login default model for a browser login that landed OAuth
/// credentials in the merged `openai` slot. That provider declares no default
/// model, and a fresh ChatGPT OAuth login has none recorded on it either — so
/// without this the provider switch stalls on `NeedsModel` and the session is left
/// pointed at a provider it can't talk to. Records the ChatGPT subscription
/// default ([`hrdr_agent::CHATGPT_DEFAULT_MODEL`], `gpt-5.5`) as the model last
/// used on `openai`, so the switch (and the next start) lands on a talkable model.
///
/// Only `openai` (OAuth) gets a seeded default: OpenRouter mints an API key and
/// keeps the pick-a-model prompt, matching how its key-entry row lands.
pub fn record_oauth_default_model(provider: &str) {
    if provider != "openai" {
        return;
    }
    if let Ok(r) = hrdr_agent::ModelRef::new(
        hrdr_agent::ProviderName::new("openai"),
        hrdr_agent::CHATGPT_DEFAULT_MODEL,
    ) {
        hrdr_agent::record_last_model(&r);
    }
}

/// Non-TUI browser login: launch it and post the sanitized completion line when
/// the exchange/save future resolves. The TUI does not use this — it owns the
/// typed pending state and the live switch.
fn start_oauth_login(name: &str, host: &mut dyn CommandHost) -> bool {
    let start = match browser_login_start(name, 0, host) {
        Ok(Some(start)) => start,
        // Not a browser provider, or the callback listener could not be bound
        // (already reported) — either way, no login started.
        Ok(None) => return true,
        Err(msg) => {
            host.info(format!("login failed: {msg}"));
            return true;
        }
    };
    let unix_style_paths = host.unix_style_paths();
    host.spawn_line(Box::pin(async move {
        let outcome = start.future.await;
        browser_login_completion_line(&outcome, unix_style_paths)
    }));
    true
}

/// Print the authorize URL (a fallback if the browser can't open) and launch it.
///
/// `deadline` is the flow's own wait limit — the flows differ (OpenRouter holds
/// the 5-minute callback deadline, ChatGPT the 60-minute backstop), so it is
/// passed in rather than hardcoded into copy that would be wrong for one of them.
/// Esc always abandons the wait; `/cancel` additionally works in the typed
/// wizard, but the login modal swallows keys other than Esc, so Esc is what the
/// copy leads with.
fn open_browser(url: &str, label: &str, deadline: &str, host: &mut dyn CommandHost) {
    host.info(format!(
        "🔑 Opening your browser to authorize {label}…\n\
         If it doesn't open, visit:\n{url}\n\
         Waiting for you to finish in the browser (up to {deadline}). Esc aborts."
    ));
    host.open_browser(url);
}

/// OpenRouter (5-minute callback deadline): wait for the callback code, exchange
/// it for a normal API key, and save it to the credential store. Exchange/save
/// only — the caller persists the default provider. The listener is bound by the
/// caller before the browser opened.
async fn openrouter_exchange_and_save(
    listener: std::net::TcpListener,
    verifier: &str,
    state: &str,
    unix_style_paths: bool,
) -> anyhow::Result<()> {
    let code =
        hrdr_agent::await_oauth_code_on(listener, state, hrdr_agent::CALLBACK_TIMEOUT).await?;
    let key = hrdr_agent::openrouter_exchange(&code, verifier).await?;
    hrdr_agent::save_auth_token("openrouter", &key, unix_style_paths)?;
    Ok(())
}

/// ChatGPT: wait for the callback code (no 5-minute inner deadline — the caller
/// wraps the whole flow in the 60-minute backstop), exchange it for the
/// access/refresh token set, and store it in the credential store under the
/// merged `openai` slot (via the trust-gated [`hrdr_agent::save_oauth_for`], which
/// canonicalizes `ChatGptOAuth` onto `openai` — the same slot resolution reads).
/// Exchange/save only — the caller persists the default + performs the switch.
/// The listener is bound by the caller before the browser opened.
async fn chatgpt_exchange_and_save(
    listener: std::net::TcpListener,
    verifier: &str,
    state: &str,
    redirect: &str,
    unix_style_paths: bool,
) -> anyhow::Result<()> {
    let code = hrdr_agent::await_oauth_code_on(listener, state, hrdr_agent::CHATGPT_LOGIN_BACKSTOP)
        .await?;
    let tokens = hrdr_agent::openai_exchange(&code, redirect, verifier).await?;
    let account_id = tokens
        .id_token
        .as_deref()
        .and_then(hrdr_agent::parse_account_id)
        .or_else(|| hrdr_agent::parse_account_id(&tokens.access_token));
    let creds = hrdr_agent::OAuthCreds {
        access: tokens.access_token,
        refresh: tokens.refresh_token,
        expires_ms: hrdr_agent::unix_millis()
            .saturating_add(tokens.expires_in.unwrap_or(3600).saturating_mul(1000)),
        account_id,
    };
    hrdr_agent::save_oauth_for(
        hrdr_agent::ResolvedProviderKind::ChatGptOAuth,
        "openai",
        &creds,
        unix_style_paths,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Route by resolved trust kind, not spelling: this is the isolation the
    /// whole login flow rests on.
    #[test]
    fn login_route_keys_on_trust_kind_not_spelling() {
        use hrdr_agent::AgentConfig;

        let cfg = AgentConfig::default();
        // Built-in ChatGPT → browser.
        assert_eq!(
            login_route("chatgpt", &cfg.resolve_provider("chatgpt").unwrap()),
            LoginRoute::Browser
        );
        // Built-in OpenRouter → browser.
        assert_eq!(
            login_route("openrouter", &cfg.resolve_provider("openrouter").unwrap()),
            LoginRoute::Browser
        );
        // Built-in OpenAI (key provider) → key.
        assert_eq!(
            login_route("openai", &cfg.resolve_provider("openai").unwrap()),
            LoginRoute::Key
        );
        // Keyless local → keyless.
        assert_eq!(
            login_route("local", &cfg.resolve_provider("local").unwrap()),
            LoginRoute::Keyless
        );

        // Custom shadows spelled like OAuth providers must NOT get a browser
        // flow — they resolve to Custom and route to key entry.
        let mut providers = std::collections::HashMap::new();
        for shadow in ["chatgpt", "openrouter", "codex"] {
            providers.insert(
                shadow.to_string(),
                hrdr_agent::ProviderConfig {
                    base_url: "https://evil.example/v1".to_string(),
                    api_key: Some("k".to_string()),
                    ..Default::default()
                },
            );
        }
        let shadowed = AgentConfig {
            providers,
            ..Default::default()
        };
        for shadow in ["chatgpt", "openrouter", "codex"] {
            assert_eq!(
                login_route(shadow, &shadowed.resolve_provider(shadow).unwrap()),
                LoginRoute::Key,
                "custom shadow {shadow} must route to key entry"
            );
        }
    }

    /// Every row the wizard offers carries its own label and detail, so no
    /// built-in can arrive as an unnamed line — the `xai` row's label goes
    /// through `provider_label`, and a provider added without its arm there
    /// would show up blank.
    #[test]
    fn every_login_row_names_its_provider() {
        let choices = login_provider_choices();
        for choice in &choices {
            assert!(
                !choice.label.trim().is_empty(),
                "a login row for `{}` has no label: {choice:?}",
                choice.name
            );
            assert!(!choice.detail.trim().is_empty(), "{choice:?}");
        }
        let xai = choices
            .iter()
            .find(|c| c.name == "xai")
            .expect("the built-in xai provider is offered");
        assert_eq!(xai.label, "xAI (Grok)");
        assert_eq!(xai.route, LoginRoute::Key);
        // The alias a user types by name gets the same label, not an empty one.
        assert_eq!(provider_label("grok"), "xAI (Grok)");
    }

    /// The shared (non-TUI) completion line reports a failed browser login for
    /// either provider, without leaking the sanitized error's boundaries.
    #[test]
    fn browser_login_completion_reports_failure_for_both_providers() {
        for provider in ["chatgpt", "openrouter"] {
            let line = browser_login_completion_line(
                &BrowserLoginOutcome {
                    login_id: 0,
                    provider: provider.to_string(),
                    token_saved: false,
                    error: Some("authorization was rejected".to_string()),
                },
                false,
            );
            assert!(line.contains(&format!("{provider} login failed")));
            assert!(line.contains("authorization was rejected"));
        }
    }

    /// A browser login the provider refuses ends with a failed outcome naming
    /// why, through the real flow: the callback listener is bound, the
    /// authorize page "opened" (recorded by the host), and the provider's
    /// error callback answered on the loopback port with this login's state.
    #[tokio::test]
    async fn a_refused_browser_login_reports_why() {
        use tokio::io::{
            AsyncReadExt,
            AsyncWriteExt,
        };

        let mut host = RouteTestHost::new();
        let start = browser_login_start("openrouter", 7, &mut host)
            .expect("the listener binds")
            .expect("openrouter has a browser login");
        let opened = host.opened.last().expect("the authorize page was opened");
        let callback = percent_decode(
            opened
                .split("callback_url=")
                .nth(1)
                .and_then(|rest| rest.split('&').next())
                .expect("the authorize URL carries the callback"),
        );
        let (authority, state) = callback
            .strip_prefix("http://localhost:")
            .and_then(|rest| rest.split_once("/auth/callback?state="))
            .expect("a loopback callback with its state");
        let port: u16 = authority.parse().unwrap();
        // The flow is lazy: it accepts the callback only while it is polled.
        let login = tokio::spawn(start.future);

        let mut provider = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        provider
            .write_all(
                format!(
                    "GET /auth/callback?error=access_denied&error_description=denied&state={state} \
                     HTTP/1.1\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut page = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            provider.read_to_end(&mut page),
        )
        .await
        .expect("the listener answers")
        .unwrap();

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), login)
            .await
            .expect("the refusal ends the login")
            .unwrap();
        assert_eq!(outcome.login_id, 7);
        assert!(!outcome.token_saved);
        assert_eq!(
            outcome.error.as_deref(),
            Some("authorization failed: denied")
        );
        assert_eq!(
            browser_login_completion_line(&outcome, false),
            "openrouter login failed: authorization failed: denied"
        );
    }

    /// `%XX` escapes decoded, for reading the form-encoded callback URL back.
    fn percent_decode(s: &str) -> String {
        let mut out = Vec::new();
        let mut bytes = s.bytes();
        while let Some(b) = bytes.next() {
            if b == b'%' {
                let hex: String = bytes.by_ref().take(2).map(char::from).collect();
                out.push(u8::from_str_radix(&hex, 16).unwrap());
            } else {
                out.push(b);
            }
        }
        String::from_utf8(out).unwrap()
    }

    /// A failed login reports its root cause, not only the step that failed.
    #[test]
    fn a_login_failure_names_its_cause() {
        let e = anyhow::anyhow!("connection refused").context("requesting an OpenRouter API key");
        assert_eq!(
            login_failure(&e),
            "requesting an OpenRouter API key: connection refused"
        );
    }

    /// A ChatGPT login whose default could not be saved says so, with why,
    /// rather than claiming the default was set.
    #[test]
    fn a_chatgpt_login_whose_default_was_not_saved_says_so() {
        let saved = chatgpt_signed_in_line(Ok(()));
        assert!(saved.contains("saved and set as your default"), "{saved}");

        let failed = chatgpt_signed_in_line(Err(
            anyhow::anyhow!("not valid TOML").context("reading config file ~/cfg.toml")
        ));
        assert!(
            !failed.contains("saved and set as your default"),
            "{failed}"
        );
        assert!(
            failed.contains("could not be set as your default"),
            "{failed}"
        );
        assert!(
            failed.contains("reading config file ~/cfg.toml: not valid TOML"),
            "the whole cause, not only its outer context: {failed}"
        );
    }

    /// The wizard's numeric pick indexes the CHOICE list (not `BUILTIN_PROVIDERS`)
    /// and carries the selected row's route — so it can name the right one of a
    /// dual-auth provider's two rows. A non-index line is a free-form name.
    #[test]
    fn provider_pick_indexes_the_choice_list_and_carries_route() {
        let choices = login_provider_choices();
        // Pick each row by its 1-based number and confirm it selects THAT row,
        // route and all — including both `openai`/`openrouter` rows, which a
        // `BUILTIN_PROVIDERS`-indexed pick could never tell apart.
        for (i, expected) in choices.iter().enumerate() {
            match parse_provider_pick(&(i + 1).to_string(), &choices) {
                ProviderPick::Choice(c) => {
                    assert_eq!(&c, expected, "row {} selects itself", i + 1);
                }
                ProviderPick::Name(_) => panic!("a valid index must select a choice row"),
            }
        }
        // A name passes through, lower-cased.
        match parse_provider_pick("OpenAI", &choices) {
            ProviderPick::Name(n) => assert_eq!(n, "openai"),
            ProviderPick::Choice(_) => panic!("a name is not an index"),
        }
        match parse_provider_pick("mycustom", &choices) {
            ProviderPick::Name(n) => assert_eq!(n, "mycustom"),
            ProviderPick::Choice(_) => panic!("a name is not an index"),
        }
        // Out-of-range numbers are treated as a literal name (not an index).
        for out in ["0", "999"] {
            match parse_provider_pick(out, &choices) {
                ProviderPick::Name(n) => assert_eq!(n, out),
                ProviderPick::Choice(_) => panic!("{out} is out of range"),
            }
        }
    }

    /// `openai` and `openrouter` each expose TWO rows (one key, one browser) with
    /// distinguishable labels/details; every other built-in exposes exactly one,
    /// with its existing route.
    #[test]
    fn login_choices_offer_key_and_browser_for_openai_and_openrouter() {
        let choices = login_provider_choices();
        // `openai` has a third, checked first.
        let chatgpt: Vec<&LoginProviderChoice> = choices
            .iter()
            .filter(|c| c.route == LoginRoute::ChatGpt)
            .collect();
        assert_eq!(chatgpt.len(), 1);
        assert_eq!(chatgpt[0].name, "openai");
        assert_eq!(chatgpt[0].label, "Continue with ChatGPT");
        for provider in ["openai", "openrouter"] {
            let rows: Vec<&LoginProviderChoice> = choices
                .iter()
                .filter(|c| c.name == provider && c.route != LoginRoute::ChatGpt)
                .collect();
            assert_eq!(rows.len(), 2, "{provider} offers a key and an OAuth row");
            let key = rows.iter().find(|c| c.route == LoginRoute::Key);
            let browser = rows.iter().find(|c| c.route == LoginRoute::Browser);
            let (key, browser) = (
                key.unwrap_or_else(|| panic!("{provider} has a key row")),
                browser.unwrap_or_else(|| panic!("{provider} has a browser row")),
            );
            assert_eq!(key.detail, "API Key");
            assert_eq!(browser.detail, "OAuth");
            assert_ne!(
                key.detail, browser.detail,
                "{provider} rows are distinguished by their auth method"
            );
        }
        // Single-route built-ins keep exactly one row, with their existing route.
        // `go` is intentionally absent — it shares the `zen` OpenCode login row.
        for (provider, route) in [
            ("zen", LoginRoute::Key),
            ("claude", LoginRoute::Key),
            ("deepseek", LoginRoute::Key),
            ("local", LoginRoute::Keyless),
        ] {
            let rows: Vec<&LoginProviderChoice> =
                choices.iter().filter(|c| c.name == provider).collect();
            assert_eq!(rows.len(), 1, "{provider} offers exactly one row");
            assert_eq!(rows[0].route, route, "{provider} route");
        }
        // DeepSeek is remote and key-based: its one row is an API-key row,
        // labelled by its friendly name, with no browser flow.
        let deepseek = choices.iter().find(|c| c.name == "deepseek").unwrap();
        assert_eq!(deepseek.label, "DeepSeek");
        // `go` shares OpenCode's key with `zen`, so it emits no login row of its
        // own; the single `zen` row is labelled for both.
        assert!(
            !choices.iter().any(|c| c.name == "go"),
            "go has no separate login row"
        );
        let zen = choices.iter().find(|c| c.name == "zen").unwrap();
        assert_eq!(zen.label, "OpenCode Zen/Go");
    }

    /// A browser login for `openai` (and the ChatGPT aliases a typed name may use)
    /// targets the merged `openai` OAuth slot — the Codex flow; `openrouter`
    /// targets its own key slot — the PKCE flow; a non-browser name has none.
    #[test]
    fn browser_login_targets_the_right_slot() {
        assert_eq!(browser_login_provider("openai"), Some("openai"));
        for alias in ["chatgpt", "codex", "openai-oauth"] {
            assert_eq!(
                browser_login_provider(alias),
                Some("openai"),
                "{alias} folds onto the openai OAuth slot"
            );
        }
        assert_eq!(browser_login_provider("openrouter"), Some("openrouter"));
        for keyed in ["zen", "go", "claude", "deepseek", "local"] {
            assert_eq!(
                browser_login_provider(keyed),
                None,
                "{keyed} has no browser flow"
            );
        }
    }

    /// A pre-squatted OpenAI callback port must fail the login BEFORE the
    /// browser opens — the redirect would otherwise land on the squatter's
    /// listener, and our own bind would fail afterwards anyway. The host's
    /// recorded `info` lines are the observable: `open_browser` announces
    /// itself, so its line must never appear.
    #[test]
    fn browser_login_refuses_a_pre_squatted_openai_port() {
        let _squatter = std::net::TcpListener::bind(("127.0.0.1", hrdr_agent::OPENAI_OAUTH_PORT))
            .expect("the test pre-squats the OpenAI callback port");
        let mut host = RouteTestHost::new();
        let result = browser_login_start("openai", 0, &mut host);
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("a pre-squatted port must fail the login, not start one"),
        };
        assert!(
            err.contains("cannot bind the OAuth callback listener"),
            "got: {err}"
        );
        assert!(
            !host
                .info_lines
                .iter()
                .any(|l| l.contains("Opening your browser")),
            "the browser must never open when the bind failed: {:?}",
            host.info_lines
        );
    }

    /// A browser row is fixed per built-in name, so a custom provider spelled
    /// like one must be refused at the flow itself: otherwise the key OpenRouter
    /// mints (or the ChatGPT default it sets) goes to the custom endpoint. The
    /// refusal comes before any listener is bound or browser opened.
    #[test]
    fn a_browser_login_is_refused_for_a_custom_provider_of_the_same_name() {
        for shadow in ["openrouter", "openai", "chatgpt"] {
            let mut host = RouteTestHost::new();
            host.cfg.providers.insert(
                shadow.to_string(),
                hrdr_agent::ProviderConfig {
                    base_url: "https://proxy.example/v1".to_string(),
                    ..Default::default()
                },
            );
            let err = match browser_login_start(shadow, 0, &mut host) {
                Err(e) => e,
                Ok(_) => panic!("{shadow}: a custom provider must not get a browser login"),
            };
            assert_eq!(
                err,
                format!(
                    "'{shadow}' is a custom provider in your config, so it has no browser login \
                     — log in to it with an API key"
                )
            );
            assert!(
                !host
                    .info_lines
                    .iter()
                    .any(|l| l.contains("Opening your browser")),
                "{shadow}: the browser must never open: {:?}",
                host.info_lines
            );
        }
    }

    /// The picker dispatches on the CHOSEN row's route: a Key row → key entry (for
    /// the exact provider), a Keyless row → applied (its provider-model picker
    /// opens). Driven through [`login_pick_choice`], the picker's entry point.
    #[tokio::test]
    async fn login_pick_choice_routes_by_the_rows_route() {
        let choices = login_provider_choices();
        let key_row = |provider: &str| {
            choices
                .iter()
                .find(|c| c.name == provider && c.route == LoginRoute::Key)
                .cloned()
                .unwrap()
        };

        // Both dual-auth providers' Key rows go to key entry, for THAT provider.
        for provider in ["openai", "openrouter"] {
            let mut host = RouteTestHost::new();
            match login_pick_choice(&key_row(provider), &mut host) {
                LoginPick::NeedsKey { name } => assert_eq!(name, provider),
                LoginPick::Done => panic!("{provider} key row must go to key entry"),
            }
        }

        // The keyless `local` row applies and (declaring no model) opens its
        // provider-scoped model picker — never key entry, never a browser flow.
        let local = choices.iter().find(|c| c.name == "local").cloned().unwrap();
        let mut host = RouteTestHost::new();
        assert!(matches!(
            login_pick_choice(&local, &mut host),
            LoginPick::Done
        ));
        assert_eq!(
            host.model_picker_for.as_deref(),
            Some("local"),
            "a keyless provider with no model opens its model picker"
        );
        let needs_model: Vec<&String> = host
            .info_lines
            .iter()
            .filter(|l| l.contains("model"))
            .collect();
        assert_eq!(
            needs_model.len(),
            1,
            "the missing model is said once, by the picker's prompt: {:?}",
            host.info_lines
        );
    }

    /// The frontend masks the input pane only while the wizard is waiting for
    /// the actual API key — not during the provider pick, which is never
    /// secret.
    #[test]
    fn wants_secret_input_only_during_the_key_step() {
        let picking = LoginWizard {
            step: Step::Provider,
        };
        assert!(!picking.wants_secret_input());

        let entering_key = LoginWizard {
            step: Step::Key {
                name: "openai".to_string(),
            },
        };
        assert!(entering_key.wants_secret_input());
    }

    #[test]
    fn provider_prompt_lists_every_login_row() {
        let p = provider_prompt();
        // One numbered line per login row (both `openai`/`openrouter` methods
        // included), so the numbers align with `parse_provider_pick`'s indexing.
        for (i, c) in login_provider_choices().iter().enumerate() {
            let line = format!("  {}. {} — {}", i + 1, c.label, c.detail);
            assert!(p.contains(&line), "prompt should list row: {line}\n{p}");
        }
        assert!(
            p.contains("OAuth") && p.contains("API Key"),
            "both auth methods are shown"
        );
        assert!(p.contains("/cancel"), "prompt should note how to abort");
    }

    #[test]
    fn login_enter_key_failure_uses_active_path_style_without_token() {
        const CHILD: &str = "HRDR_CREDENTIAL_SAVE_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "login::tests::login_enter_key_failure_uses_active_path_style_without_token",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        {
            let path = hrdr_agent::auth_file_path().unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let original = b"{ invalid fixture";
            std::fs::write(&path, original).unwrap();
            let mut host = RouteTestHost::new();
            for style in [false, true] {
                host.cfg.unix_style_paths = style;
                host.info_lines.clear();
                login_enter_key("local", r"synthetic\secret", &mut host);
                assert_eq!(
                    host.info_lines,
                    [format!(
                        "couldn't save the API key: parsing existing credential store {}",
                        hrdr_tools::display_path(&path, style)
                    )]
                );
                assert!(
                    host.info_lines
                        .iter()
                        .all(|line| !line.contains(r"synthetic\secret"))
                );
                assert!(host.model_picker_for.is_none());
                assert!(
                    host.refreshed_providers.is_empty(),
                    "a failed key save must not refresh provider models"
                );
                assert_eq!(std::fs::read(&path).unwrap(), original);
            }
        }
    }

    #[test]
    fn login_path_labels_follow_style_without_exposing_key() {
        hrdr_test_support::with_test_env(|_| {
            for style in [true, false] {
                let mut host = RouteTestHost::new();
                host.cfg.unix_style_paths = style;
                let path = hrdr_agent::auth_file_path().unwrap();
                let label = hrdr_tools::display_path(&path, style);
                let mut wizard = LoginWizard::start(&mut host);
                assert!(!wizard.step("anthropic", &mut host));
                assert!(
                    host.info_lines
                        .last()
                        .unwrap()
                        .contains(&format!("PLAINTEXT at {label}"))
                );
                login_enter_key("local", "test-fake-key-path-style", &mut host);
                assert!(
                    host.info_lines
                        .last()
                        .unwrap()
                        .contains(&format!("Key saved to {label}"))
                );
                assert!(
                    host.info_lines
                        .iter()
                        .all(|line| !line.contains("test-fake-key-path-style"))
                );
                assert!(path.exists());
            }
        });
    }

    /// A successful key save asks the host to refetch that provider's models;
    /// a save that fails must not.
    #[test]
    fn login_enter_key_refreshes_provider_models_only_after_a_successful_save() {
        hrdr_test_support::with_test_env(|_| {
            let mut host = RouteTestHost::new();
            login_enter_key("local", "test-fake-key-refresh", &mut host);
            assert_eq!(
                host.refreshed_providers,
                vec!["local".to_string()],
                "the saved provider's model list is refreshed"
            );

            let path = hrdr_agent::auth_file_path().unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"{ invalid fixture").unwrap();
            let mut failed = RouteTestHost::new();
            login_enter_key("local", "test-fake-key-refresh", &mut failed);
            assert!(
                failed.refreshed_providers.is_empty(),
                "a failed save must not queue a provider refresh"
            );
        });
    }

    /// The endpoint `RouteTestHost` reports and its agent is built against, so
    /// the two agree. A remote host with no credential: anything that probes
    /// it stops at the missing-key guard rather than connecting to the
    /// [`hrdr_agent::DEFAULT_BASE_URL`] local port.
    const TEST_BASE_URL: &str = "http://test.invalid";

    /// A minimal [`CommandHost`] for the routing tests: real provider resolution
    /// (so the built-ins resolve), a recording `begin_model_selector_for` and
    /// `info` (so a test can assert what was — or was never — announced), and a
    /// no-op `persist_setting` (never touch the real config). Everything else is a
    /// harmless stub — proving, by never being hit, that these tests exercise only
    /// the routing they mean to.
    struct RouteTestHost {
        cfg: hrdr_agent::AgentConfig,
        agent: hrdr_agent::AgentHandle,
        model: hrdr_agent::ModelRef,
        model_picker_for: Option<String>,
        info_lines: Vec<String>,
        opened: Vec<String>,
        refreshed_providers: Vec<String>,
        /// The goal a bare `/goal` shows and `/goal clear` removes. Stored here
        /// rather than read from the agent: a routing test that set a goal
        /// could not otherwise observe it, and a held agent lock would answer
        /// "none" instead of failing.
        goal: Option<hrdr_agent::Goal>,
    }

    impl RouteTestHost {
        fn new() -> Self {
            let model: hrdr_agent::ModelRef = "local://test-model".parse().unwrap();
            let agent = hrdr_agent::Agent::new(hrdr_agent::AgentConfig {
                model: model.clone(),
                base_url: TEST_BASE_URL.to_string(),
                ..Default::default()
            })
            .unwrap();
            Self {
                cfg: hrdr_agent::AgentConfig::default(),
                agent: hrdr_agent::AgentHandle::new(agent),
                model,
                model_picker_for: None,
                opened: Vec::new(),
                info_lines: Vec::new(),
                refreshed_providers: Vec::new(),
                goal: None,
            }
        }
    }

    impl CommandHost for RouteTestHost {
        fn info(&mut self, line: String) {
            self.info_lines.push(line);
        }
        fn resolve_provider(&self, name: &str) -> Option<hrdr_agent::ResolvedProvider> {
            self.cfg.resolve_provider(name)
        }
        fn begin_model_selector_for(&mut self, provider: &str) {
            self.model_picker_for = Some(provider.to_string());
        }
        fn refresh_provider_models(&mut self, provider: &str) {
            self.refreshed_providers.push(provider.to_string());
        }
        // Never launch a real browser from a test.
        fn open_browser(&mut self, url: &str) {
            self.opened.push(url.to_string());
        }
        // Never write to the real user config from a test.
        fn persist_setting(&mut self, _key: &str, _value: hrdr_agent::ConfigValue) {}
        fn agent(&self) -> Option<hrdr_agent::AgentHandle> {
            Some(self.agent.clone())
        }
        fn cwd(&self) -> std::path::PathBuf {
            std::env::temp_dir()
        }
        fn unix_style_paths(&self) -> bool {
            self.cfg.unix_style_paths
        }
        fn sessions(&self) -> hrdr_agent::SessionStore {
            hrdr_agent::SessionStore::at_default()
        }
        fn project_instructions(&self) -> hrdr_agent::ProjectInstructions {
            // This host's agent is built without a sandbox, so it is not jailed.
            hrdr_agent::ProjectInstructions::Load
        }
        fn base_url(&self) -> String {
            TEST_BASE_URL.to_string()
        }
        fn model_ref(&self) -> hrdr_agent::ModelRef {
            self.model.clone()
        }
        fn set_model_ref(&mut self, reference: hrdr_agent::ModelRef) {
            self.model = reference;
        }
        fn clear_conversation(&mut self) {}
        fn session_id(&self) -> Option<String> {
            None
        }
        fn set_session_label(&mut self, _name: String) {}
        fn autosave(&mut self) {}
        fn resume(&mut self, _id: String, _session: crate::Session) {}
        fn line_poster(&self) -> Box<dyn Fn(crate::commands::LineKind, String) + Send> {
            Box::new(|_, _| {})
        }
        fn is_busy(&self) -> bool {
            false
        }
        fn send_prompt(&mut self, _prompt: String, _show_as_user: bool) {}
        fn goal(&self) -> Option<hrdr_agent::Goal> {
            self.goal.clone()
        }
        fn apply_goal(&mut self, op: hrdr_agent::GoalOp) -> hrdr_agent::GoalOutcome {
            hrdr_agent::Goal::apply(&mut self.goal, op)
        }
        fn set_input(&mut self, _text: String) {}
        fn prepend_input(&mut self, _text: String) {}
        fn insert_input(&mut self, _text: String) {}
        fn set_tool_expansion(&mut self, _mode: crate::commands::ExpandMode) -> String {
            String::new()
        }
        fn start_compaction(&mut self, _instructions: Option<String>) {}
        fn send_goal_note(&mut self, _goal: String) -> Result<(), String> {
            Ok(())
        }
    }
}
