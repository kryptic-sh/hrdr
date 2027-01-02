//! The `/login` modal and the browser OAuth login behind it.

use super::*;
use hrdr_app::CommandHost;

impl super::App {
    /// Route one key to the open `/login` modal. Provider phase: a picker
    /// (Esc cancels, Enter picks — OAuth/keyless finish immediately, a
    /// key-based provider advances to the key phase). Key phase: a masked
    /// input (chars/paste append, Enter saves + switches, Esc cancels).
    /// Caller checks `self.login_modal.is_some()` first.
    pub(in crate::app) fn login_modal_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::{
            KeyCode,
            KeyModifiers,
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match &mut self.login_modal {
            Some(super::LoginModal::Providers(sel)) => match key.code {
                KeyCode::Esc => self.login_modal = None,
                KeyCode::Char('c') if ctrl => self.login_modal = None,
                KeyCode::Up => sel.up(),
                KeyCode::Down => sel.down(),
                KeyCode::Backspace => sel.backspace(),
                KeyCode::Enter => {
                    let chosen = sel.current().cloned();
                    let Some(c) = chosen else {
                        self.login_modal = None;
                        return;
                    };
                    // Dispatch on the CHOSEN row's explicit route (not re-derived
                    // from the shared name — `openai`/`openrouter` each have a key
                    // row and a browser row): a browser login enters the TUI's
                    // typed pending state; keyless/key go through the shared pick.
                    if c.route == hrdr_app::LoginRoute::ChatGpt {
                        self.begin_chatgpt();
                        return;
                    }
                    if c.route == hrdr_app::LoginRoute::Browser {
                        self.start_browser_login(&c.name, c.label.clone());
                        return;
                    }
                    let pick = {
                        let mut host = TuiHost {
                            app: self,
                            from_hub: false,
                            hub_error: None,
                        };
                        hrdr_app::login_pick_choice(&c, &mut host)
                    };
                    self.login_modal = match pick {
                        hrdr_app::LoginPick::Done => None,
                        hrdr_app::LoginPick::NeedsKey { name } => {
                            let warning =
                                hrdr_app::login_key_warning(&name, self.unix_style_paths());
                            Some(super::LoginModal::Key {
                                name,
                                label: c.label,
                                warning,
                                input: String::new(),
                            })
                        }
                    };
                }
                KeyCode::Char(ch) if !ctrl => sel.push_char(ch),
                _ => {}
            },
            // Browser login in flight: Esc / Ctrl+C abandons it (the in-flight
            // task's late result is rejected by login-id mismatch).
            Some(super::LoginModal::Authorizing { .. }) => match key.code {
                KeyCode::Esc => self.cancel_authorizing(),
                KeyCode::Char('c') if ctrl => self.cancel_authorizing(),
                _ => {}
            },
            Some(super::LoginModal::ChatGpt(_)) => self.chatgpt_key(key),
            // The final provider-switch transaction — not interruptible.
            Some(super::LoginModal::Switching { .. }) => {}
            Some(super::LoginModal::Key { name, input, .. }) => match key.code {
                KeyCode::Esc => {
                    self.login_modal = None;
                    self.system("login cancelled.".to_string());
                }
                KeyCode::Char('c') if ctrl => {
                    self.login_modal = None;
                    self.system("login cancelled.".to_string());
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Enter => {
                    if input.is_empty() {
                        return;
                    }
                    let (name, key_text) = (name.clone(), input.clone());
                    self.login_modal = None;
                    let mut host = TuiHost {
                        app: self,
                        from_hub: false,
                        hub_error: None,
                    };
                    hrdr_app::login_enter_key(&name, &key_text, &mut host);
                    // A saved key comes before a ChatGPT plan.
                    self.refresh_chatgpt_plan();
                }
                KeyCode::Char(ch) if !ctrl => input.push(ch),
                _ => {}
            },
            None => {}
        }
    }

    /// Launch a browser OAuth login into the typed `Authorizing` pending state.
    /// Bumps `login_id` so any prior in-flight login's late result is ignored,
    /// opens the browser via the shared worker, and spawns the exchange/save
    /// future — its outcome arrives as [`TurnMsg::BrowserLogin`].
    fn start_browser_login(&mut self, name: &str, label: String) {
        // One browser login at a time — reject a duplicate defensively (the
        // login-id mechanism is the real guard for a late result).
        if matches!(
            self.login_modal,
            Some(super::LoginModal::Authorizing { .. }) | Some(super::LoginModal::Switching { .. })
        ) {
            self.system("a login is already in progress.".to_string());
            return;
        }
        self.next_login_id += 1;
        let id = self.next_login_id;
        let start = {
            let mut host = TuiHost {
                app: self,
                from_hub: false,
                hub_error: None,
            };
            hrdr_app::browser_login_start(name, id, &mut host)
        };
        let start = match start {
            Ok(Some(start)) => start,
            // Not a browser provider — nothing to launch.
            Ok(None) => return,
            // The callback listener could not be bound (e.g. a pre-squatted
            // port): surface it and abort — the browser must not open.
            Err(msg) => {
                self.system(format!("login failed: {msg}"));
                return;
            }
        };
        let provider = start.provider.clone();
        let tx = self.tx.clone();
        let fut = start.future;
        self.browser_login_task = Some(tokio::spawn(async move {
            let outcome = fut.await;
            let _ = tx.send(super::TurnMsg::BrowserLogin(outcome)).await;
        }));
        self.login_modal = Some(super::LoginModal::Authorizing {
            login_id: id,
            provider,
            label,
        });
    }

    /// Abandon an in-flight browser login. The spawned task keeps running but its
    /// [`TurnMsg::BrowserLogin`] will mismatch (no `Authorizing` modal) and be
    /// dropped.
    fn cancel_authorizing(&mut self) {
        // Abort the in-flight task: dropping its future closes the callback
        // listener (freeing the localhost port immediately for a retry) and
        // stops the flow before it can save tokens for an abandoned login.
        if let Some(task) = self.browser_login_task.take() {
            task.abort();
        }
        self.login_modal = None;
        self.system("login cancelled.".to_string());
    }

    /// Handle a finished browser login. Ignores a stale/duplicate result (no
    /// matching `Authorizing` login_id). On success, runs the non-cancellable
    /// switch transaction: persist the default provider, live-switch, report.
    pub(in crate::app) fn on_browser_login(&mut self, outcome: hrdr_app::BrowserLoginOutcome) {
        let label = match &self.login_modal {
            Some(super::LoginModal::Authorizing {
                login_id,
                provider,
                label,
            }) if *login_id == outcome.login_id && *provider == outcome.provider => label.clone(),
            // No matching pending login — a stale or cancelled login's late
            // result. Drop it silently.
            _ => return,
        };
        // This login's task has resolved.
        self.browser_login_task = None;
        if !outcome.token_saved {
            self.login_modal = None;
            self.system(format!(
                "{} login failed: {}",
                outcome.provider,
                outcome.error.as_deref().unwrap_or("unknown error")
            ));
            return;
        }
        // Enter the non-interruptible switch transaction.
        self.login_modal = Some(super::LoginModal::Switching { label });
        // A ChatGPT OAuth login lands in the merged `openai` provider, which
        // declares no default model; seed the subscription default so the switch
        // below resolves a talkable model instead of stalling on `NeedsModel`
        // (OpenRouter is a no-op here — it minted a key and keeps the picker).
        hrdr_app::record_oauth_default_model(&outcome.provider);
        {
            let mut host = TuiHost {
                app: self,
                from_hub: false,
                hub_error: None,
            };
            match hrdr_app::apply_provider_or_pick(&mut host, &outcome.provider) {
                Ok((p, reference)) => {
                    // Persist the resolved identity as one `provider://model` value
                    // (never a separate `provider` key the config loader rejects).
                    host.persist_setting(
                        "model",
                        hrdr_agent::ConfigValue::Str(&reference.to_string()),
                    );
                    host.info(format!(
                        "✓ signed in to {} ({}). Switched — loading models…",
                        outcome.provider,
                        hrdr_agent::display_endpoint(&p.base_url)
                    ))
                }
                // `NeedsModel` opened the picker on this provider's models: the sign-in
                // worked, and picking a model is the next step, not an error.
                Err(hrdr_app::ProviderSwitchError::NeedsModel { .. }) => host.info(format!(
                    "✓ signed in to {} — pick a model to use it.",
                    outcome.provider
                )),
                Err(e) => host.info(format!(
                    "signed in to {}, but the switch failed: {e}",
                    outcome.provider
                )),
            }
        }
        // Trigger a forced ChatGPT catalog refresh + open the picker (Task 5).
        self.refresh_models_after_login(&outcome.provider);
        self.login_modal = None;
    }

    /// After a successful login, force-refresh the catalog and open the model
    /// picker so the entitled models appear without a restart. Login-forced, so
    /// it may open a closed picker (a plain `/model` load never reopens one).
    fn refresh_models_after_login(&mut self, provider: &str) {
        // The credential just changed, so refetch this provider's real model list
        // regardless of which provider it is; the ChatGPT branch below adds the
        // account-catalog load on top. If the switch above already opened the
        // picker, its queued stale pass can overlap this forced single-provider
        // fetch: the overlap is intentional and safe (idempotent GETs, atomic
        // cache writes with the same credential).
        {
            let mut host = TuiHost {
                app: self,
                from_hub: false,
                hub_error: None,
            };
            host.refresh_provider_models(provider);
        }
        // The ChatGPT OAuth login now targets the merged `openai` provider.
        if provider != "openai" {
            return;
        }
        self.model_chatgpt.clear();
        self.model_filter_provider = None;
        let choices = self.build_model_choices();
        self.model_gen = self.model_gen.wrapping_add(1);
        self.model_source = None;
        self.model_selector = Some(super::model_selector(choices));
        // For `openai`, the forced provider refresh above already hit the Codex
        // account catalog (writing the provider listing cache), and this load
        // hits it again to surface the account rows/source/warning in the picker.
        // The duplicate fetch is intentional: the picker needs the catalog
        // result, while the provider refresh is the shared retry/cache path;
        // both are idempotent and cache writes are atomic.
        self.spawn_model_catalog_load(true);
        self.spawn_acp_model_probe();
    }
}
