//! "Continue with ChatGPT" and `/logout`: the keys of the ChatGPT pages, the
//! tasks they start, and what those report back.

use super::*;
use crossterm::event::{
    KeyCode,
    KeyEvent,
    KeyModifiers,
};
use hrdr_agent::ResolvedProviderKind;
use hrdr_agent::chatgpt_sign_in::{
    AccountSummary,
    ChatGptSignIn,
};
use hrdr_app::{
    ChatGptAccount,
    ChatGptPlan,
    ChatGptTarget,
    CommandHost,
};

impl super::App {
    /// Open "Continue with ChatGPT": the saved accounts, or the browser at once
    /// when there are none.
    pub(in crate::app) fn begin_chatgpt(&mut self) {
        self.login_modal = None;
        if self.chatgpt_openai().is_none() {
            self.system(
                "openai is a custom provider in your config, so it has no ChatGPT sign-in — \
                 log in to it with an API key",
            );
            return;
        }
        let Some(sign_in) = self.chatgpt.clone() else {
            self.system("no config directory to keep a ChatGPT sign-in in");
            return;
        };
        match sign_in.accounts() {
            Ok(accounts) if accounts.is_empty() => {
                self.start_chatgpt_sign_in(ChatGptTarget::New);
            }
            Ok(accounts) => {
                let selected = accounts.iter().position(|a| a.active).unwrap_or(0);
                let api_key_in_use = self.chatgpt_openai().is_some_and(|p| {
                    hrdr_agent::resolve_api_key("openai", &p, None, None).is_some()
                });
                self.login_modal = Some(LoginModal::ChatGpt(ChatGptPage::Accounts {
                    accounts,
                    selected,
                    api_key_in_use,
                }));
            }
            Err(e) => self.popup = Some(NoticePopup::new(format!("{e:#}"))),
        }
    }

    /// `/logout`: sign the active account out.
    pub(in crate::app) fn logout_chatgpt(&mut self) {
        let active = match self.chatgpt.as_ref().map(ChatGptSignIn::active_account) {
            Some(Ok(account)) => account,
            Some(Err(e)) => {
                self.popup = Some(NoticePopup::new(format!("{e:#}")));
                return;
            }
            None => None,
        };
        match active.filter(|a| a.status.plan_use().is_some()) {
            Some(account) => self.sign_out_chatgpt(account),
            None => self.system("no ChatGPT account is signed in"),
        }
    }

    /// Route one key to the open ChatGPT page.
    pub(super) fn chatgpt_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let close = key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('c'));
        let Some(LoginModal::ChatGpt(page)) = &mut self.login_modal else {
            return;
        };
        match page {
            ChatGptPage::Accounts {
                accounts, selected, ..
            } => match key.code {
                _ if close => self.login_modal = None,
                KeyCode::Up => *selected = selected.saturating_sub(1),
                // One past the accounts is the row that adds one.
                KeyCode::Down => *selected = (*selected + 1).min(accounts.len()),
                KeyCode::Enter => {
                    let chosen = accounts.get(*selected).cloned();
                    self.choose_chatgpt_account(chosen);
                }
                KeyCode::Char('o') | KeyCode::Delete if !ctrl => {
                    if let Some(account) = accounts.get(*selected).cloned()
                        && account.status.plan_use().is_some()
                    {
                        self.sign_out_chatgpt(account);
                    }
                }
                _ => {}
            },
            ChatGptPage::Browser { page, .. } => {
                if close {
                    self.cancel_chatgpt_sign_in();
                } else if key.code == KeyCode::Char('c')
                    && let Some(url) = page.as_ref().map(|page| page.url.clone())
                {
                    self.copy_selection(&url);
                }
            }
            ChatGptPage::Working { .. } => {
                if close {
                    self.login_modal = None;
                }
            }
            ChatGptPage::SavedKey {
                account,
                current,
                selected,
            } => match key.code {
                _ if close => self.keep_saved_key(),
                KeyCode::Up => *selected = 0,
                KeyCode::Down => *selected = 1,
                KeyCode::Enter if *selected == 0 => self.keep_saved_key(),
                KeyCode::Enter => {
                    let (account, current) = (account.clone(), current.clone());
                    self.use_plan_over_saved_key(account, current);
                }
                _ => {}
            },
            ChatGptPage::Welcome => {
                if close || matches!(key.code, KeyCode::Enter | KeyCode::Char(' ')) {
                    self.login_modal = None;
                }
            }
        }
    }

    /// Enter on a row of the accounts page: `None` is "Add another account".
    fn choose_chatgpt_account(&mut self, chosen: Option<AccountSummary>) {
        let Some(account) = chosen else {
            self.start_chatgpt_sign_in(ChatGptTarget::New);
            return;
        };
        match account.status.plan_use() {
            None => self.start_chatgpt_sign_in(ChatGptTarget::Saved(account.client_id)),
            // Choosing it is the user asking to enable plan use.
            Some(false) => {
                self.start_chatgpt_sign_in(ChatGptTarget::EnablePlan(account.client_id));
            }
            Some(true) => self.switch_chatgpt_account(account),
        }
    }

    /// The built-in `openai`, which a ChatGPT sign-in is for; `None` when the
    /// config replaces it.
    fn chatgpt_openai(&self) -> Option<hrdr_agent::ResolvedProvider> {
        let mut openai = self
            .cfg
            .resolve_provider("openai")
            .filter(|p| p.kind != ResolvedProviderKind::Custom)?;
        if self.openai_config_key {
            openai.api_key.clone_from(&self.cfg.api_key);
        }
        Some(openai)
    }

    /// Note a key the launch config alone holds for `openai`, which comes
    /// before a plan on every launch.
    pub(in crate::app) fn note_openai_config_key(&mut self) {
        self.openai_config_key = self.cfg.model.provider().as_str() == "openai"
            && self.cfg.api_key.is_some()
            && self
                .chatgpt_openai()
                .is_some_and(|p| hrdr_agent::resolve_api_key("openai", &p, None, None).is_none());
    }

    fn start_chatgpt_sign_in(&mut self, target: ChatGptTarget) {
        let Some(sign_in) = self.chatgpt.clone() else {
            return;
        };
        self.next_login_id += 1;
        let login_id = self.next_login_id;
        let tx = self.tx.clone();
        self.browser_login_task = Some(tokio::spawn(async move {
            let pages = tx.clone();
            let outcome =
                hrdr_app::chatgpt_sign_in(sign_in, target, move |authorize, printable| {
                    let error = hrdr_app::open_chatgpt_page(authorize.expose())
                        .err()
                        .map(|e| e.to_string());
                    let page = BrowserPage {
                        url: printable.to_string(),
                        error,
                    };
                    // The channel is idle while the modal waits.
                    let _ = pages.try_send(TurnMsg::ChatGpt(ChatGptEvent::Page { login_id, page }));
                })
                .await;
            let event = ChatGptEvent::SignedIn { login_id, outcome };
            let _ = tx.send(TurnMsg::ChatGpt(event)).await;
        }));
        self.login_modal = Some(LoginModal::ChatGpt(ChatGptPage::Browser {
            login_id,
            page: None,
        }));
    }

    /// Abandon a browser sign-in: dropping its task closes the listener.
    fn cancel_chatgpt_sign_in(&mut self) {
        if let Some(task) = self.browser_login_task.take() {
            task.abort();
        }
        self.login_modal = None;
        self.system(hrdr_app::CHATGPT_SIGN_IN_CANCELLED);
    }

    fn switch_chatgpt_account(&mut self, account: AccountSummary) {
        let (Some(sign_in), Some(openai)) = (self.chatgpt.clone(), self.chatgpt_openai()) else {
            return;
        };
        let pane = self.panes.active_pane();
        let current = (pane.provider() == "openai").then(|| pane.state().model.model().to_string());
        let label = hrdr_app::chatgpt_account_label(&account);
        let login_id = self.open_chatgpt_working(format!("Switching to {label}…"));
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let outcome =
                hrdr_app::chatgpt_switch_account(sign_in, account.client_id, openai, current)
                    .await
                    .map(Box::new);
            let event = ChatGptEvent::Adopted { login_id, outcome };
            let _ = tx.send(TurnMsg::ChatGpt(event)).await;
        });
    }

    /// Take up an account the browser just signed in. Not cancellable: it is
    /// saved already.
    fn adopt_chatgpt(&mut self, account: AccountSummary) {
        let (Some(sign_in), Some(openai)) = (self.chatgpt.clone(), self.chatgpt_openai()) else {
            return;
        };
        let login_id = self.open_chatgpt_working("Signed in — loading your models…".to_string());
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let adopted = hrdr_app::adopt_chatgpt_account(&sign_in, account, &openai, None).await;
            let event = ChatGptEvent::Adopted {
                login_id,
                outcome: Ok(Box::new(adopted)),
            };
            let _ = tx.send(TurnMsg::ChatGpt(event)).await;
        });
    }

    fn keep_saved_key(&mut self) {
        self.login_modal = None;
        self.system(
            "Keeping the saved OpenAI API key: requests use it. You stay signed in to ChatGPT.",
        );
    }

    /// The explicit choice that removes the saved key.
    fn use_plan_over_saved_key(&mut self, account: AccountSummary, current: Option<String>) {
        // The running turn holds the key, and would go on using it.
        if self.running() {
            self.system("a turn is running — choose again when it ends");
            return;
        }
        let (Some(sign_in), Some(openai)) = (self.chatgpt.clone(), self.chatgpt_openai()) else {
            return;
        };
        let unix_style_paths = self.unix_style_paths();
        let login_id = self.open_chatgpt_working("Switching to your ChatGPT plan…".to_string());
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let outcome = hrdr_app::use_chatgpt_plan_over_saved_key(
                &sign_in,
                account,
                &openai,
                current,
                unix_style_paths,
            )
            .await
            .map(Box::new);
            let event = ChatGptEvent::Adopted { login_id, outcome };
            let _ = tx.send(TurnMsg::ChatGpt(event)).await;
        });
    }

    /// The plan is now in use: show the welcome notice if it was never shown.
    pub(in crate::app) fn offer_chatgpt_welcome(&mut self) {
        let Some(sign_in) = self.chatgpt.clone() else {
            return;
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            // A notice that cannot be recorded would come back every time.
            let due = sign_in.take_plan_notice().await.unwrap_or(false);
            let _ = tx
                .send(TurnMsg::ChatGpt(ChatGptEvent::Welcome { due }))
                .await;
        });
    }

    fn sign_out_chatgpt(&mut self, account: AccountSummary) {
        let Some(sign_in) = self.chatgpt.clone() else {
            return;
        };
        let label = hrdr_app::chatgpt_account_label(&account);
        let login_id = self.open_chatgpt_working(format!("Signing out of {label}…"));
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let outcome = sign_in
                .sign_out(&account.client_id)
                .await
                .map_err(|e| format!("{e:#}"));
            let event = ChatGptEvent::SignedOut {
                login_id,
                label,
                outcome,
            };
            let _ = tx.send(TurnMsg::ChatGpt(event)).await;
        });
    }

    /// Show `what` is going on, giving the id its report must carry to close
    /// the page.
    fn open_chatgpt_working(&mut self, what: String) -> u64 {
        self.next_login_id += 1;
        let login_id = self.next_login_id;
        self.login_modal = Some(LoginModal::ChatGpt(ChatGptPage::Working { login_id, what }));
        login_id
    }

    /// Whether the open page is the one waiting for `id`.
    fn waits_for_chatgpt(&self, id: u64) -> bool {
        matches!(
            &self.login_modal,
            Some(LoginModal::ChatGpt(
                ChatGptPage::Browser { login_id, .. } | ChatGptPage::Working { login_id, .. }
            )) if *login_id == id
        )
    }

    pub(in crate::app) fn on_chatgpt_event(&mut self, event: ChatGptEvent) {
        match event {
            ChatGptEvent::Page { login_id, page } => {
                if let Some(LoginModal::ChatGpt(ChatGptPage::Browser {
                    login_id: waiting,
                    page: shown,
                })) = &mut self.login_modal
                    && *waiting == login_id
                {
                    *shown = Some(page);
                }
            }
            ChatGptEvent::SignedIn { login_id, outcome } => {
                let waiting = self.waits_for_chatgpt(login_id);
                if waiting {
                    self.browser_login_task = None;
                    self.login_modal = None;
                }
                match outcome {
                    // Also a sign-in cancelled too late: it is saved, so the
                    // session must follow.
                    Ok(account) => self.adopt_chatgpt(account),
                    Err(line) if waiting => self.popup = Some(NoticePopup::new(line)),
                    Err(_) => {}
                }
            }
            ChatGptEvent::Adopted { login_id, outcome } => {
                if self.waits_for_chatgpt(login_id) {
                    self.login_modal = None;
                }
                match outcome {
                    Ok(account) => self.apply_chatgpt_account(*account),
                    Err(line) => self.popup = Some(NoticePopup::new(line)),
                }
            }
            ChatGptEvent::Welcome { due } => {
                if due && self.login_modal.is_none() {
                    // The page would cover what the sign-in said.
                    if let Some(said) = self.popup.take() {
                        self.system(said.text);
                    }
                    self.login_modal = Some(LoginModal::ChatGpt(ChatGptPage::Welcome));
                }
            }
            ChatGptEvent::SignedOut {
                login_id,
                label,
                outcome,
            } => {
                if self.waits_for_chatgpt(login_id) {
                    self.login_modal = None;
                }
                self.refresh_chatgpt_plan();
                self.model_chatgpt.clear();
                let mut host = TuiHost {
                    app: self,
                    from_hub: false,
                    hub_error: None,
                };
                hrdr_app::rederive_login(&mut host);
                host.refresh_provider_models("openai");
                let line = hrdr_app::chatgpt_sign_out_line(&label, &outcome);
                self.popup = Some(NoticePopup::new(line));
            }
        }
    }

    /// Move the session onto the account just taken up, and say what happened.
    fn apply_chatgpt_account(&mut self, taken: ChatGptAccount) {
        let ChatGptAccount { account, plan } = taken;
        self.refresh_chatgpt_plan();
        self.model_chatgpt.clear();
        let label = hrdr_app::chatgpt_account_label(&account);
        let mut lines = Vec::new();
        let mut in_use = false;
        match plan {
            // Nothing changed: the key is what requests use.
            ChatGptPlan::SavedKey { current } => {
                if self.login_modal.is_none() {
                    self.login_modal = Some(LoginModal::ChatGpt(ChatGptPage::SavedKey {
                        account,
                        current,
                        selected: 0,
                    }));
                    return;
                }
                lines.push(format!(
                    "Signed in to ChatGPT as {label}, but requests still use the saved OpenAI \
                     API key. To use your plan, choose Continue with ChatGPT in /login and that \
                     account."
                ));
            }
            ChatGptPlan::Shadowed { source } => lines.push(format!(
                "Signed in to ChatGPT as {label}. hrdr still uses {source} for openai, which \
                 comes before your plan; remove it to use the plan."
            )),
            ChatGptPlan::UseOff => {
                let mut host = TuiHost {
                    app: self,
                    from_hub: false,
                    hub_error: None,
                };
                hrdr_app::rederive_login(&mut host);
                host.refresh_provider_models("openai");
                lines.push(format!(
                    "Signed in to ChatGPT as {label}, but ChatGPT plan use is off, so nothing \
                     will be sent on your plan. To enable it, choose Continue with ChatGPT in \
                     /login and that account, or use an OpenAI API key."
                ));
            }
            ChatGptPlan::Ready {
                model,
                removed_api_key,
            } => {
                if removed_api_key {
                    self.forget_openai_key();
                }
                let mut host = TuiHost {
                    app: self,
                    from_hub: false,
                    hub_error: None,
                };
                match model {
                    Ok(slug) => match hrdr_app::use_chatgpt_model(&mut host, &slug) {
                        Ok(reference) => {
                            in_use = true;
                            lines.push(format!(
                                "Signed in to ChatGPT as {label}. {} with {reference} — /model \
                                 to switch. Manage usage: {}",
                                hrdr_app::CHATGPT_PLAN_IN_USE,
                                hrdr_agent::CHATGPT_USAGE_URL
                            ));
                        }
                        Err(why) => {
                            // Once the running turn ends.
                            hrdr_app::rederive_login(&mut host);
                            lines.push(why);
                        }
                    },
                    Err(why) => {
                        hrdr_app::rederive_login(&mut host);
                        lines.push(format!(
                            "Signed in to ChatGPT as {label}, but {why}. Pick a model with /model."
                        ));
                    }
                }
                host.refresh_provider_models("openai");
                if removed_api_key {
                    lines.push("The saved OpenAI API key was removed.".to_string());
                }
            }
        }
        self.popup = Some(NoticePopup::new(lines.join("\n\n")));
        if in_use {
            self.offer_chatgpt_welcome();
        }
    }

    /// Stop handing on the removed key: from the launch config, and from the
    /// main agent when another pane is on screen.
    fn forget_openai_key(&mut self) {
        if self.cfg.model.provider().as_str() == "openai" {
            self.cfg.api_key = None;
        }
        self.agent.mutate_process(|a| {
            let reference = a.model_ref().clone();
            if reference.provider().as_str() == "openai" {
                // It resolved before; a failure leaves it as it was.
                let _ = a.set_model_ref(reference);
            }
        });
    }

    /// Read again whether `openai` runs on a ChatGPT plan.
    pub(in crate::app) fn refresh_chatgpt_plan(&mut self) {
        let plan_use = self
            .chatgpt
            .as_ref()
            .and_then(|sign_in| sign_in.active_account().ok().flatten())
            .and_then(|account| account.status.plan_use());
        // An API key comes first.
        self.chatgpt_plan_use = plan_use.filter(|_| {
            self.chatgpt_openai()
                .is_some_and(|p| hrdr_agent::resolve_api_key("openai", &p, None, None).is_none())
        });
    }

    /// Whether the pane on screen runs on a ChatGPT plan sign-in, and may use
    /// the plan.
    pub(crate) fn pane_chatgpt_plan(&self) -> Option<bool> {
        let pane = self.panes.active_pane();
        let on_api = pane.provider() == "openai"
            && pane.state().base_url == hrdr_agent::chatgpt_sign_in::RESOURCE;
        self.chatgpt_plan_use.filter(|_| on_api)
    }
}
