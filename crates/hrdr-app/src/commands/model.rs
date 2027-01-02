use hrdr_agent::{
    Agent,
    ModelRef,
    ProviderName,
};

use super::helpers::busy_generic;
use super::host::CommandHost;

/// Why switching to a named provider didn't happen.
///
/// [`NeedsModel`](Self::NeedsModel) is the one that matters: a provider names an
/// endpoint, not a model, and the model you were using belongs to the provider you
/// are leaving. It is a *question for the user*, not a failure — a frontend with a
/// picker answers it by opening one ([`CommandHost::begin_model_selector_for`]),
/// and only a frontend without one surfaces the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderSwitchError {
    /// No built-in and no `[providers.<name>]` by that name.
    Unknown(String),
    /// A turn is running.
    Busy(String),
    /// The pane on screen has no agent behind it — a run restored from a saved
    /// session is history, so there is no conversation to switch.
    Unavailable(String),
    /// The provider declares no model, and none was ever used on it.
    NeedsModel { provider: String, message: String },
}

impl std::fmt::Display for ProviderSwitchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown(m) | Self::Busy(m) | Self::Unavailable(m) => f.write_str(m),
            Self::NeedsModel { message, .. } => f.write_str(message),
        }
    }
}

/// Switch the live session to provider `name` — the `/login` path, and the only
/// one that names a provider WITHOUT a model.
///
/// Which model? **Not the one you were using**: that one belongs to the provider
/// you are leaving, and following you onto this one is the bug this refactor
/// exists to kill. [`hrdr_agent::model_for_provider`] answers it — the model you
/// last used on THIS provider, else one the provider itself declares — and when it
/// has no answer, this says so ([`ProviderSwitchError::NeedsModel`]) rather than
/// inventing one.
pub fn apply_provider(
    host: &mut dyn CommandHost,
    name: &str,
) -> Result<(hrdr_agent::ResolvedProvider, ModelRef), ProviderSwitchError> {
    let Some(p) = host.resolve_provider(name) else {
        return Err(ProviderSwitchError::Unknown(format!(
            "unknown provider '{name}'"
        )));
    };
    if host.is_busy() {
        return Err(ProviderSwitchError::Busy(busy_generic()));
    }
    // The conversation being switched is the one on screen, and a pane showing a
    // run restored from a saved session has none.
    let Some(agent) = host.agent() else {
        return Err(ProviderSwitchError::Unavailable(host.no_agent_notice()));
    };
    let provider = ProviderName::new(name);
    let reference = hrdr_agent::model_for_resolved_provider(&provider, &p).map_err(|e| {
        ProviderSwitchError::NeedsModel {
            provider: name.to_string(),
            message: format!("{e:#}"),
        }
    })?;
    let pane = host.agent_pane();
    apply_reference(
        host,
        agent,
        pane,
        Switch {
            reference: reference.clone(),
            options: SwitchOptions {
                window: p.context_window,
                fallback_window: None,
                remember: true,
                protect_context: true,
            },
        },
    );
    // Hand the resolved `provider://model` identity back so callers persist it as
    // the default in that single form — never a separate, now-defunct `provider`
    // key (config rejects the old split provider/model layout).
    Ok((p, reference))
}

/// Switch to provider `name`, and when it cannot name a model, **ask** — open the
/// model picker filtered to that provider instead of reporting an error the user
/// can do nothing with. The `/login` completion path.
///
/// Returns the resolved provider when the switch happened.
pub fn apply_provider_or_pick(
    host: &mut dyn CommandHost,
    name: &str,
) -> Result<(hrdr_agent::ResolvedProvider, ModelRef), ProviderSwitchError> {
    let outcome = apply_provider(host, name);
    if let Err(ProviderSwitchError::NeedsModel { provider, message }) = &outcome {
        host.info(format!("{message} — pick one:"));
        host.begin_model_selector_for(provider);
    }
    outcome
}

/// How a switch treats the conversation it leaves and the window it adopts.
struct SwitchOptions {
    /// A window already known for the target (a picker row's or the provider's
    /// configured one), which wins over a derived one.
    window: Option<u32>,
    /// A resumed session's saved window, used only when nothing derives one — a
    /// saved figure can describe a launch model it was recorded under, not the
    /// model being restored.
    fallback_window: Option<u32>,
    /// Record the identity as last-used (a deliberate choice — a session resume
    /// does not).
    remember: bool,
    /// Compact the outgoing conversation before an interactive switch;
    /// administrative resume restoration disables it because the resumed
    /// messages already belong to the incoming provider.
    protect_context: bool,
}

/// The identity a switch moves an agent to and how it treats the conversation
/// it leaves.
struct Switch {
    reference: ModelRef,
    options: SwitchOptions,
}

/// The provider and model a switch resolves to and how it does it.
struct SwitchTarget<'a> {
    provider: &'a str,
    model: String,
    options: SwitchOptions,
}

/// The ONE place an identity is applied to the agent *and* to the chrome that
/// describes it — so the two cannot drift apart.
///
/// Without a known `window` it is derived: the cached catalog, then a probe of
/// the endpoint (which falls back to a catalog fetch).
fn apply_reference(
    host: &mut dyn CommandHost,
    agent: hrdr_agent::AgentHandle,
    pane: crate::PaneId,
    switch: Switch,
) {
    let Switch {
        reference,
        options:
            SwitchOptions {
                window,
                fallback_window,
                remember,
                protect_context,
            },
    } = switch;
    let show = host.identity_poster(pane);
    let post_event = host.agent_event_poster(pane);
    let post_completion = host.switch_completion_poster(pane);
    let generation = agent.switch_generation();
    let conversation = agent.conversation();
    // The switch task's first await is `agent.lock()`. A handover queued on a
    // busy lock starts only a drain that applies pending work, and the switch is
    // spawned in the same UI turn the handover was queued in — before any turn
    // can be — so a prompt typed after a resume queues behind this switch on the
    // FIFO mutex and its first request uses the resumed model.
    host.spawn_line(Box::pin(async move {
        let mut a = agent.lock().await;
        let mut usage_emitted = false;
        // A resume that superseded this conversation while the switch waited for
        // the lock owns the agent now: give up without adopting or reporting.
        if !agent.is_current_switch(generation) {
            return refuse_switch(
                a,
                usage_emitted,
                &post_completion,
                superseded_line(remember, &reference),
            );
        }
        // A resume's restoration onto the identity the agent already runs on is
        // harmless: switching it would only invalidate a known window and probe
        // again. Report what the agent has so the chrome and completion settle.
        if !protect_context && a.model_ref() == &reference && a.context_window().is_some() {
            let endpoint = Some(a.client().base_url().to_string());
            let adopted_window = a.context_window();
            drop(a);
            show(reference.clone(), endpoint, adopted_window, None);
            post_completion(super::host::SwitchCompletion {
                succeeded: true,
                usage_emitted: false,
                history_changed: false,
                stayed_on: None,
            });
            return String::new();
        }
        // Is this identity even REAL? The cached pass is network-free; settling it may
        // not be (a ChatGPT slug our cached entitlement list has never seen has to be
        // confirmed against a fresh one before anyone is told it does not exist).
        //
        // NOTHING has moved yet — not the agent, not the chrome. A refusal returns
        // here, and both stay exactly where they were, together. That is why the
        // chrome is written below, from this task, rather than optimistically on the
        // keystroke: the display must never run ahead of the agent.
        let verdict = match a.validate_ref(&reference) {
            Ok(v) => v,
            Err(e) => {
                return refuse_switch(a, usage_emitted, &post_completion, format!("{e:#}"));
            }
        };
        let mut warnings = match hrdr_agent::confirm_identity(verdict).await {
            Ok(w) => w,
            Err(e) => {
                let line = if agent.is_current_switch(generation) {
                    format!("{e:#}")
                } else {
                    superseded_line(remember, &reference)
                };
                return refuse_switch(a, usage_emitted, &post_completion, line);
            }
        };
        if !agent.is_current_switch(generation) {
            return refuse_switch(
                a,
                usage_emitted,
                &post_completion,
                superseded_line(remember, &reference),
            );
        }
        // ONE transaction: interactive changes compact against the outgoing
        // provider before adoption. Resume restoration is administrative: its
        // messages already came from the incoming provider and must never be sent
        // back to the launch provider as a compaction request.
        let mut on_event = |event| {
            if agent.is_current_switch(generation) && agent.is_current_conversation(conversation) {
                usage_emitted |= matches!(event, hrdr_agent::AgentEvent::Usage { .. });
                post_event(event);
            }
        };
        let report = if protect_context {
            match a
                .switch_model_ref(reference.clone(), window, &mut on_event, || {
                    agent.is_current_switch(generation)
                })
                .await
            {
                Ok(hrdr_agent::SwitchOutcome::Adopted(report)) => report,
                Ok(hrdr_agent::SwitchOutcome::Superseded) => {
                    return refuse_switch(
                        a,
                        usage_emitted,
                        &post_completion,
                        superseded_line(remember, &reference),
                    );
                }
                Err(e) => {
                    let line = if agent.is_current_switch(generation) {
                        format!("{e:#}")
                    } else {
                        superseded_line(remember, &reference)
                    };
                    return refuse_switch(a, usage_emitted, &post_completion, line);
                }
            }
        } else {
            if let Err(e) = a.set_model_ref(reference.clone()) {
                return refuse_switch(a, usage_emitted, &post_completion, format!("{e:#}"));
            }
            let derived = window.or_else(|| a.resolved().context_window());
            a.set_context_window(derived);
            None
        };
        // A `/new` while the switch compacted replaced the conversation: the
        // identity still lands, but the old conversation's report does not.
        let report = report.filter(|_| agent.is_current_conversation(conversation));
        // Probe after adoption while the identity transaction still owns the agent.
        // Capture the result now, then release the mutex before posting Identity:
        // handling Identity may autosave through try_lock and must see this history.
        let probed = if a.context_window().is_none() {
            Some(a.probe_context_window().await)
        } else {
            None
        };
        if !agent.is_current_switch(generation) {
            return refuse_switch(
                a,
                usage_emitted,
                &post_completion,
                superseded_line(remember, &reference),
            );
        }
        if a.context_window().is_none()
            && let Some(Some(probed)) = probed
        {
            a.set_context_window(Some(probed));
        }
        if a.context_window().is_none() && fallback_window.is_some() {
            a.set_context_window(fallback_window);
        }
        let adopted_endpoint = Some(a.client().base_url().to_string());
        let adopted_window = a.context_window();
        // The agent pre-flights every identity it adopts and queues what it found for
        // the next turn. Drain that here: the switch just happened, so this is where
        // the answer belongs — and taking it now is also what keeps the next turn from
        // repeating what this line already said.
        for notice in a.take_pending_notices() {
            if !warnings.contains(&notice) {
                warnings.push(notice);
            }
        }
        let history_changed = report.is_some();
        drop(a);
        show(reference.clone(), adopted_endpoint, adopted_window, report);
        post_completion(super::host::SwitchCompletion {
            succeeded: true,
            usage_emitted,
            history_changed,
            stayed_on: None,
        });
        if remember {
            // Remembered per provider, so a later `/login <provider>` (which names no
            // model) can come back to the model you were actually using there.
            hrdr_agent::record_last_model(&reference);
        }
        // What merely LOOKS wrong (models.dev has never heard of this id; we could not
        // reach the entitlement catalog to check) is said, not enforced.
        warnings.join("\n")
    }));
}

/// Refuse or give up a switch: report what the agent stayed on, then hand back
/// the line the task returns.
fn refuse_switch(
    a: hrdr_agent::AgentGuard<'_>,
    usage_emitted: bool,
    post_completion: &impl Fn(super::host::SwitchCompletion),
    line: String,
) -> String {
    let completion = refused(&a, usage_emitted);
    drop(a);
    post_completion(completion);
    line
}

/// The completion of a switch `agent` refused or gave up, naming what it stayed on.
fn refused(agent: &Agent, usage_emitted: bool) -> super::host::SwitchCompletion {
    super::host::SwitchCompletion {
        succeeded: false,
        usage_emitted,
        history_changed: false,
        stayed_on: Some(super::host::AgentIdentity::of(agent)),
    }
}

/// What a switch the user picked reads when a resume superseded it; a resume's
/// own switch gives up silently.
fn superseded_line(remember: bool, reference: &ModelRef) -> String {
    if remember {
        format!("model switch to {reference} was cancelled by a newer resume")
    } else {
        String::new()
    }
}

/// Repoint the agent to the `(provider, model)` a **resumed session** was on.
///
/// A conversation's model and provider are part of it: resuming one and then
/// talking to a different provider's endpoint is not the same conversation. The
/// chrome already adopts them, and the agent has to be repointed with them —
/// otherwise the two disagree, and it is the agent that is doing the talking.
///
/// Regression: resume adopted the session's model *name* and provider *label*
/// into the display, told the agent only the model, and left it pointing at
/// whatever endpoint the process launched on. A session saved on one provider,
/// resumed in a process configured for another, showed the right thing in the
/// status bar and sent the request somewhere else — where the model does not exist
/// and the key is not valid.
///
/// Nothing is remembered as a "last used" combo (unlike [`apply_choice`]): a
/// resume is restoring a conversation, not choosing a model.
///
/// The window is re-derived for the restored model (configured, catalog, probe)
/// and `saved_window` is used only when none of those answers. Regression: the
/// saved window won outright, so a stale one — recorded before the model's
/// catalog entry or endpoint said otherwise — set the restored model's
/// auto-compaction threshold, and no probe ever ran to correct it.
///
/// The caller passes the session's main agent and its pane: a resume concerns
/// the session's conversation whatever pane happens to be on screen. It is no
/// user pick, so it also skips the busy refusal — a switch that started
/// compacting between the resume's check and here queues on the handle like the
/// others.
pub fn restore_session_provider(
    host: &mut dyn CommandHost,
    agent: hrdr_agent::AgentHandle,
    pane: crate::PaneId,
    provider_name: &str,
    model: String,
    saved_window: Option<u32>,
) -> Result<(), String> {
    repoint(
        host,
        agent,
        pane,
        SwitchTarget {
            provider: provider_name,
            model,
            options: SwitchOptions {
                window: None,
                fallback_window: saved_window,
                remember: false,
                protect_context: false,
            },
        },
    )
}

/// Switch to a specific `(provider, model)` pair chosen in the `/model`
/// selector — repoint the endpoint/key/headers to `provider` *and* set the
/// exact `model` in one locked step (so a probe can't race a half-applied
/// switch), then update the displayed chrome. Like [`apply_provider`] but with
/// an explicit model instead of the provider's default. `Err(message)` when the
/// provider is unknown or a turn is running.
pub fn apply_choice(
    host: &mut dyn CommandHost,
    provider_name: &str,
    model: String,
    choice_context_window: Option<u32>,
) -> Result<(), String> {
    if host.is_busy() {
        return Err(busy_generic());
    }
    // The agent on screen is the one to repoint; a pane showing a run restored
    // from a saved session has none, and switching the session's agent instead
    // would repoint a conversation the user is not looking at.
    let Some(agent) = host.agent() else {
        return Err(host.no_agent_notice());
    };
    let pane = host.agent_pane();
    repoint(
        host,
        agent,
        pane,
        SwitchTarget {
            provider: provider_name,
            model,
            options: SwitchOptions {
                window: choice_context_window,
                fallback_window: None,
                remember: true,
                protect_context: true,
            },
        },
    )
}

/// Apply a `(provider, model)` pair from a two-key source (a picker row, a saved
/// session) — collapsed into one identity here, at the edge, and applied through
/// [`apply_reference`]. `remember` records it as the last-used identity (a
/// deliberate choice), which a resume does not.
fn repoint(
    host: &mut dyn CommandHost,
    agent: hrdr_agent::AgentHandle,
    pane: crate::PaneId,
    target: SwitchTarget<'_>,
) -> Result<(), String> {
    let Some(p) = host.resolve_provider(target.provider) else {
        return Err(format!("unknown provider '{}'", target.provider));
    };
    let reference = ModelRef::new(ProviderName::new(target.provider), &target.model)
        .map_err(|e| format!("{}://{}: {e}", target.provider, target.model))?;
    // Prefer the chosen model's own context window (e.g. an entitled ChatGPT
    // row) over the provider's; probe the endpoint only when neither is known.
    let window = target.options.window.or(p.context_window);
    apply_reference(
        host,
        agent,
        pane,
        Switch {
            reference,
            options: SwitchOptions {
                window,
                ..target.options
            },
        },
    );
    Ok(())
}

/// Guidance for a remote endpoint we hold no credential for. This is a *config*
/// problem, not a reachability one — so it must not be reported as one.
///
/// Regression: the health probe called `/models` unauthenticated, got the 401 it
/// was always going to get, and rendered it through [`unreachable_guidance`] —
/// telling a user whose only mistake was not running `/login` that api.openai.com
/// "looks unreachable" and suggesting they start a local llama-server on it.
pub(crate) fn missing_credential_guidance(provider: Option<&str>, base_url: &str) -> String {
    let shown = hrdr_agent::display_endpoint(base_url);
    let who = provider.unwrap_or(&shown);
    format!(
        "⚠ no API key configured for {who} — hrdr won't call it until there is one.\n\
         Run `/login` to set one up, or set the provider's key env var. To use a local \
         model instead, point hrdr at a server that needs no key (e.g. `infr serve <model> \
         --addr 127.0.0.1:8080`)."
    )
}

/// First-run guidance for an unreachable endpoint: what `base_url` failed and
/// how to get hrdr talking to a model. Pure (no I/O) so it's unit-testable.
/// Now that hrdr never spawns a server, this is the nudge a fresh user sees
/// when nothing is listening yet.
pub(crate) fn unreachable_guidance(base_url: &str, err: &str) -> String {
    let base_url = hrdr_agent::display_endpoint(base_url);
    format!(
        "⚠ endpoint {base_url} looks unreachable: {err}\n\
         hrdr talks to a running OpenAI-compatible server. Start one listening at \
         {base_url} — e.g. `infr serve <model> --addr 127.0.0.1:8080` or `llama-server \
         -hf <ref> --jinja --port 8080` — and it connects on your next message. Or run \
         `/login` to set up a hosted provider (zen/openai/openrouter/claude/deepseek) and its API key."
    )
}

/// Probe the endpoint the agent is talking to (list its models) and return a
/// warning line when it looks unreachable, doesn't advertise the agent's model,
/// or is being addressed with the `default` placeholder despite serving a model
/// list; `None` when healthy. The startup health-check core — the caller spawns
/// it and surfaces the warning as a system line before the first turn.
///
/// The model and endpoint are the AGENT's, read under its lock, never the
/// chrome's: the chrome can name an identity the agent never adopted (a resumed
/// session whose switch was refused), and a warning about that would describe
/// an endpoint nothing is talking to.
///
/// The `default` rule rides on THIS probe rather than one of its own: `/v1/models`
/// is already on the wire here, and its answer is exactly what decides whether
/// `default` names anything (see [`hrdr_agent::validate_placeholder_model`]).
pub async fn endpoint_health_warning(agent: hrdr_agent::AgentHandle) -> Option<String> {
    let (client, kind, is_acp, has_credential, provider, reference) = {
        let a = agent.lock().await;
        (
            a.client(),
            a.provider_kind(),
            a.resolved().is_acp(),
            a.has_credential(),
            a.provider_name().to_string(),
            a.model_ref().clone(),
        )
    };
    let model = reference.model();
    let base_url = client.base_url().to_string();
    // ACP providers communicate over stdio JSON-RPC rather than HTTP `/models`
    // and handle their own auth, so skip the HTTP health probe entirely.
    if is_acp {
        return None;
    }
    // Never call a provider that requires auth with no auth. The 401 that comes
    // back is a fact about the missing key, not about the endpoint — reporting it
    // as "unreachable" sends the user off to debug a server that is fine. A local
    // endpoint legitimately needs no key, so it is still probed.
    if !has_credential && !hrdr_agent::is_local_endpoint(&base_url) {
        return Some(missing_credential_guidance(Some(&provider), &base_url));
    }
    // Trusted ChatGPT OAuth: the Codex backend does not expose the generic
    // unauthenticated `/models` shape, so this probe only yields a false 401
    // warning. Its authenticated catalog (Task 3) has its own health/fallback
    // path and still surfaces a genuine 401/403 as an auth warning, so a real
    // revoked credential is not masked. Discovered + fixed in v1
    // (fix-chatgpt-oauth-model-discovery, endpoint_health_warning). Custom
    // shadows keep probing.
    if matches!(
        kind,
        hrdr_agent::ResolvedProviderKind::ChatGptOAuth
            | hrdr_agent::ResolvedProviderKind::ChatGptPlan
    ) {
        return None;
    }
    match client.list_models().await {
        Err(e) => Some(unreachable_guidance(&base_url, &e.to_string())),
        Ok(models) => {
            // `default` is a PLACEHOLDER, and an endpoint that advertises a model
            // namespace has something to name — so it names nothing there.
            if let Err(e) = hrdr_agent::validate_placeholder_model(&reference, Some(&models)) {
                return Some(format!("⚠ {e}"));
            }
            if model != hrdr_agent::PLACEHOLDER_MODEL
                && !models.is_empty()
                && !models.iter().any(|m| m == model)
            {
                let sample = models
                    .iter()
                    .take(8)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                Some(format!(
                    "⚠ model '{model}' not found at {}; available: {sample}",
                    hrdr_agent::display_endpoint(&base_url)
                ))
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::with_isolated_config;

    #[test]
    fn endpoint_warnings_leave_the_urls_credentials_out() {
        let url = "http://fake-user:fake-pass@127.0.0.1:8080/v1?key=fake-query-key";
        for text in [
            unreachable_guidance(url, "models request failed"),
            missing_credential_guidance(None, url),
        ] {
            assert!(text.contains("http://127.0.0.1:8080/v1"), "{text}");
            assert!(!text.contains("fake-"), "{text}");
        }
    }

    struct AcpTestHost {
        cfg: hrdr_agent::AgentConfig,
        agent: hrdr_agent::AgentHandle,
        model: ModelRef,
        spawned: std::sync::Mutex<Vec<crate::commands::LineFuture>>,
    }

    impl CommandHost for AcpTestHost {
        fn info(&mut self, _line: String) {}
        fn cwd(&self) -> std::path::PathBuf {
            self.cfg.cwd.clone()
        }
        fn unix_style_paths(&self) -> bool {
            self.cfg.unix_style_paths
        }
        fn sessions(&self) -> hrdr_agent::SessionStore {
            hrdr_agent::SessionStore::at_default()
        }
        fn project_instructions(&self) -> hrdr_agent::ProjectInstructions {
            hrdr_agent::ProjectInstructions::Load
        }
        fn base_url(&self) -> String {
            String::new()
        }
        fn model_ref(&self) -> ModelRef {
            self.model.clone()
        }
        fn set_model_ref(&mut self, reference: ModelRef) {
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
            None
        }
        fn apply_goal(&mut self, _op: hrdr_agent::GoalOp) -> hrdr_agent::GoalOutcome {
            hrdr_agent::GoalOutcome::NoGoal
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
        fn agent(&self) -> Option<hrdr_agent::AgentHandle> {
            Some(self.agent.clone())
        }
        fn resolve_provider(&self, name: &str) -> Option<hrdr_agent::ResolvedProvider> {
            self.cfg.resolve_provider(name)
        }
        fn spawn_line(&self, fut: crate::commands::LineFuture) {
            self.spawned.lock().unwrap().push(fut);
        }
    }

    /// Serializes the two tests in this binary that are sensitive to the
    /// built-in `openai` stored OAuth credentials: the merged `openai` provider
    /// becomes ChatGptOAuth when a credential is present (the auth-derived
    /// switch reads the shared per-process store), so a test that seeds one and
    /// a test that must see NONE cannot overlap.
    static OPENAI_OAUTH_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Store an OpenAI OAuth credential in the `openai` slot (valid, or neutralized
    /// with empty tokens so the switch stops firing). Empty tokens are how the store
    /// is "cleared" without deleting sibling entries — there is no remove helper.
    fn set_openai_oauth(valid: bool) {
        let creds = hrdr_agent::OAuthCreds {
            access: if valid { "acc".into() } else { String::new() },
            refresh: if valid { "ref".into() } else { String::new() },
            expires_ms: if valid {
                u64::MAX / 2 // comfortably in the future
            } else {
                0
            },
            account_id: None,
        };
        hrdr_agent::save_oauth("openai", &creds, false).expect("seed openai oauth");
    }

    /// A remote provider with no credential is not probed at all: the request
    /// would 401 by construction, and a 401 is a fact about the missing key, not
    /// about the endpoint.
    ///
    /// Regression: hrdr called `https://api.openai.com/v1/models` with no bearer,
    /// got "Missing bearer authentication in header", and reported the endpoint as
    /// "unreachable" — advising the user to start a local llama-server on
    /// api.openai.com. The only thing actually wrong was that they hadn't run
    /// `/login`.
    ///
    /// The endpoint here is real, but no call is made — the guard returns before
    /// `list_models`.
    #[tokio::test]
    async fn a_remote_provider_with_no_key_is_told_to_log_in_not_that_it_is_down() {
        // The agent's resolved identity is fixed at construction, so the gate only
        // needs to cover the store-reading `Agent::new` — dropped before the await.
        // This keyless `openai` must resolve WITHOUT the auth-derived OAuth switch,
        // so no sibling may have a credential seeded while it is built.
        let agent = hrdr_test_support::with_test_env(|_| {
            let _gate = OPENAI_OAUTH_GATE.lock().unwrap_or_else(|e| e.into_inner());
            set_openai_oauth(false); // ensure the store has no usable openai credential
            let config = hrdr_agent::AgentConfig {
                model: "openai://gpt-5".parse().unwrap(),
                base_url: "https://api.openai.com/v1".to_string(),
                api_key: None,
                ..Default::default()
            };
            hrdr_agent::AgentHandle::new(hrdr_agent::Agent::new(config).unwrap())
        });
        let warning = endpoint_health_warning(agent)
            .await
            .expect("an unconfigured provider is still worth a word");

        assert!(
            warning.contains("no API key configured for openai") && warning.contains("/login"),
            "it names the real problem and the fix: {warning}"
        );
        assert!(
            !warning.contains("unreachable") && !warning.contains("llama-server"),
            "and does not blame the endpoint: {warning}"
        );
    }

    /// A *local* endpoint with no key is the normal case — llama-server, vLLM and
    /// `infr serve` need none — so it is still probed, and a genuinely dead one
    /// still gets the "start a server" guidance.
    #[tokio::test]
    async fn a_local_endpoint_with_no_key_is_still_probed() {
        let base_url = "http://127.0.0.1:1/v1".to_string(); // nothing listens on port 1
        let config = hrdr_agent::AgentConfig {
            base_url: base_url.clone(),
            api_key: None,
            ..Default::default()
        };
        let agent = hrdr_agent::AgentHandle::new(hrdr_agent::Agent::new(config).unwrap());
        let warning = endpoint_health_warning(agent)
            .await
            .expect("a dead local endpoint is reported");
        assert!(
            warning.contains("looks unreachable"),
            "the no-key guard must not swallow a real local failure: {warning}"
        );
    }

    /// Trusted ChatGPT OAuth skips the generic `/models` probe — the Codex
    /// backend returns a false 401 to it (v1 provenance). The skip happens before
    /// `list_models`, so this returns `None` without any network call.
    ///
    /// The merged `openai` provider reaches ChatGptOAuth via the auth-derived switch
    /// when a credential is present, so this seeds one (holding the gate so no
    /// sibling sees it) and neutralizes it again on the way out.
    #[tokio::test]
    async fn health_probe_skipped_for_trusted_chatgpt_oauth() {
        // The agent's resolved kind is fixed at construction, so the gate only needs
        // to cover the store-reading `Agent::new` (and the credential it seeds) —
        // dropped before the await. `chatgpt://` folds onto `openai`; with a stored
        // OAuth credential and no key, the auth-derived switch resolves it to
        // ChatGptOAuth/Codex.
        let agent = hrdr_test_support::with_test_env(|_| {
            let _gate = OPENAI_OAUTH_GATE.lock().unwrap_or_else(|e| e.into_inner());
            set_openai_oauth(true);
            let config = hrdr_agent::AgentConfig {
                model: "chatgpt://gpt-5.5".parse().unwrap(),
                ..Default::default()
            };
            let agent = hrdr_agent::Agent::new(config).unwrap();
            set_openai_oauth(false); // neutralize before releasing the gate
            assert_eq!(
                agent.provider_kind(),
                hrdr_agent::ResolvedProviderKind::ChatGptOAuth,
                "the auth-derived switch made this trusted ChatGPT OAuth"
            );
            hrdr_agent::AgentHandle::new(agent)
        });
        let warning = endpoint_health_warning(agent).await;
        assert!(
            warning.is_none(),
            "trusted ChatGPT OAuth must skip the false-401 probe"
        );
    }

    /// [`repoint`] asks the config TWICE about one provider: once by the RAW name it
    /// was handed (`host.resolve_provider` — the auth gate, whose answer supplies the
    /// endpoint and the trust kind) and once by the FOLDED name inside the identity it
    /// builds (`ModelRef::new(ProviderName::new(..))` — what the agent then talks to).
    ///
    /// Those two must name the same entry, or the switch validates one endpoint and
    /// talks to another. They didn't: the map was keyed raw, so `codex` hit the map on
    /// the first lookup and *missed* it on the second, resolving the built-in
    /// `ChatGptOAuth` preset — the user's own endpoint, handed the account's OAuth
    /// bearer. Both lookups now fold, and this pins that they agree.
    #[test]
    fn the_auth_gate_and_the_identity_name_the_same_provider() {
        const URL: &str = "http://localhost:9099/v1";
        let mut cfg = hrdr_agent::AgentConfig::default();
        cfg.providers.insert(
            "codex".to_string(),
            hrdr_agent::ProviderConfig {
                base_url: URL.to_string(),
                ..Default::default()
            },
        );

        for raw in ["codex", "Codex", "openai-oauth", "chatgpt"] {
            // What `repoint` validates (the auth gate), from the raw name…
            let gate = cfg
                .resolve_provider(raw)
                .expect("the user's entry answers for every spelling of it");
            // …and what it then builds and talks to, from the folded one.
            let reference = ModelRef::new(ProviderName::new(raw), "gpt-5.5").unwrap();
            let talked_to = cfg
                .resolve_provider(reference.provider().as_str())
                .expect("the identity resolves too");

            assert_eq!(gate.base_url, talked_to.base_url, "{raw}: one endpoint");
            assert_eq!(gate.kind, talked_to.kind, "{raw}: one trust kind");
            assert_eq!(talked_to.base_url, URL, "{raw}: the user's endpoint");
            assert_eq!(
                talked_to.kind,
                hrdr_agent::ResolvedProviderKind::Custom,
                "{raw}: a user-defined entry never earns OAuth trust"
            );
            assert!(
                !hrdr_agent::is_codex_oauth(talked_to.kind, &talked_to.base_url),
                "{raw}: no account bearer for an endpoint the user configured"
            );
        }
    }

    /// Runs under a private data root: `apply_choice` remembers each pick in
    /// `last_model.json`, which the switch task resolves through the
    /// process-wide `XDG_DATA_HOME` — unisolated, whichever root a sibling test
    /// has swapped in at that moment.
    #[test]
    fn acp_model_choice_resolves_and_switches_without_api_key() {
        with_isolated_config(async {
            let mut cfg = hrdr_agent::AgentConfig::default();
            cfg.providers.insert(
                "my_acp".to_string(),
                hrdr_agent::ProviderConfig {
                    kind: Some(hrdr_agent::ProviderProtocol::Acp),
                    command: Some("fake-acp".to_string()),
                    args: vec!["--acp".to_string()],
                    ..Default::default()
                },
            );
            let agent = hrdr_agent::AgentHandle::new(hrdr_agent::Agent::new(cfg.clone()).unwrap());
            let mut host = AcpTestHost {
                cfg,
                agent: agent.clone(),
                model: "local://default".parse().unwrap(),
                spawned: std::sync::Mutex::new(Vec::new()),
            };

            // Built-in `agy` preset switches cleanly without demanding an API key.
            apply_choice(&mut host, "agy", "gemini-4-neon-high".to_string(), None)
                .expect("agy://gemini-4-neon-high resolves through apply_choice");
            let switch_task = host
                .spawned
                .lock()
                .unwrap()
                .pop()
                .expect("switch task spawned");
            let warning = switch_task.await;
            assert!(
                warning.is_empty(),
                "expected no warnings on ACP switch, got: {warning}"
            );
            {
                let a = agent.lock().await;
                assert_eq!(a.model_ref().to_string(), "agy://gemini-4-neon-high");
                assert!(a.resolved().is_acp());
                assert!(a.has_credential());
            }
            assert_eq!(
                endpoint_health_warning(agent.clone()).await,
                None,
                "ACP providers skip HTTP health probes and missing-key warnings"
            );

            // User-defined `[providers.my_acp]` also switches cleanly.
            apply_choice(&mut host, "my_acp", "custom-model".to_string(), None)
                .expect("my_acp://custom-model resolves through apply_choice");
            let switch_task = host
                .spawned
                .lock()
                .unwrap()
                .pop()
                .expect("switch task spawned");
            let warning = switch_task.await;
            assert!(
                warning.is_empty(),
                "expected no warnings on custom ACP switch, got: {warning}"
            );
            let a = agent.lock().await;
            assert_eq!(a.model_ref().to_string(), "my_acp://custom-model");
            assert_eq!(
                a.resolved().acp().map(|s| s.command.as_str()),
                Some("fake-acp")
            );
        });
    }
}
