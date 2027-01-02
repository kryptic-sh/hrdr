//! "Continue with ChatGPT" and `/logout`: the keys of the ChatGPT pages, the
//! tasks they start, and what those report back.

use super::*;
use crossterm::event::{
    KeyCode,
    KeyEvent,
    KeyModifiers,
};
use std::sync::atomic::Ordering;

use hrdr_agent::chatgpt_sign_in::{
    AccountSummary,
    ChatGptSignIn,
    Secret,
};
use hrdr_agent::{
    ModelRef,
    ResolvedProviderKind,
};
use hrdr_app::{
    ChatGptAccount,
    ChatGptPlan,
    ChatGptTarget,
};
use tokio::sync::mpsc::error::TrySendError;

impl super::App {
    /// Open "Continue with ChatGPT": the saved accounts, or the browser at once
    /// when there are none.
    pub(in crate::app) fn begin_chatgpt(&mut self) {
        self.close_login_modal();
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
        match hrdr_app::chatgpt_accounts(&sign_in) {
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
            Err(why) => self.popup = Some(NoticePopup::new(why)),
        }
    }

    /// Close the `/login` modal, abandoning a browser sign-in it waits for.
    pub(in crate::app) fn close_login_modal(&mut self) {
        if let Some(task) = self.browser_login_task.take() {
            task.abort();
        }
        self.login_modal = None;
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
                ..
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
    /// before a plan on every launch. [`Self::chatgpt_openai`] carries it.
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
                    let msg = TurnMsg::ChatGpt(ChatGptEvent::Page { login_id, page });
                    // A full queue delays the address; it must not lose it.
                    if let Err(TrySendError::Full(msg)) = pages.try_send(msg) {
                        let pages = pages.clone();
                        tokio::spawn(async move {
                            let _ = pages.send(msg).await;
                        });
                    }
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
        self.close_login_modal();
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
        self.system(hrdr_app::CHATGPT_KEY_KEPT);
    }

    /// The explicit choice that removes the saved key.
    fn use_plan_over_saved_key(&mut self, account: AccountSummary, current: Option<String>) {
        let (Some(sign_in), Some(openai)) = (self.chatgpt.clone(), self.chatgpt_openai()) else {
            return;
        };
        let unix_style_paths = self.unix_style_paths();
        // The running turn holds the key, and would go on using it.
        let registry = self.registry.clone();
        let login_id = self.open_chatgpt_working("Switching to your ChatGPT plan…".to_string());
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let outcome = hrdr_app::use_chatgpt_plan_over_saved_key(
                &sign_in,
                &account.client_id,
                &openai,
                current,
                move || registry.openai_agent_running(),
                unix_style_paths,
            )
            .await
            .map(Box::new);
            let event = ChatGptEvent::Adopted { login_id, outcome };
            let _ = tx.send(TurnMsg::ChatGpt(event)).await;
        });
    }

    /// The plan is now in use: show the welcome notice if it was never shown,
    /// and record it once on screen.
    pub(in crate::app) fn offer_chatgpt_welcome(&mut self) {
        let Some(sign_in) = self.chatgpt.clone() else {
            return;
        };
        // Behind another modal it stays owed.
        if self.login_modal.is_some() || !sign_in.plan_notice_due().unwrap_or(false) {
            return;
        }
        // The page would cover what the sign-in said.
        if let Some(said) = self.popup.take() {
            self.system(said.text);
        }
        self.login_modal = Some(LoginModal::ChatGpt(ChatGptPage::Welcome));
        tokio::spawn(async move {
            // Unrecorded, it is only shown again.
            let _ = sign_in.take_plan_notice().await;
        });
    }

    /// The switch onto the plan ended.
    pub(in crate::app) fn on_chatgpt_switched(
        &mut self,
        succeeded: bool,
        label: &str,
        reference: &ModelRef,
    ) {
        let outcome = if succeeded {
            hrdr_app::chatgpt_switched_line(reference)
        } else {
            hrdr_app::chatgpt_switch_refused_line(label, reference)
        };
        // The popup still open must not go on saying that it is under way.
        let under_way = hrdr_app::chatgpt_switching_line(label, reference);
        match &mut self.popup {
            Some(said) if said.text.contains(&under_way) => {
                said.text = said.text.replace(&under_way, &outcome);
            }
            _ => self.system(outcome),
        }
        if succeeded {
            self.refresh_chatgpt_plan();
            self.offer_chatgpt_welcome();
        }
    }

    /// Move every live `openai` agent onto the login it should now have.
    fn rederive_openai_logins(&mut self, removed_key: Option<&Secret>) {
        self.registry.rederive_openai_logins(removed_key);
        self.sync_panes();
    }

    fn sign_out_chatgpt(&mut self, account: AccountSummary) {
        let Some(sign_in) = self.chatgpt.clone() else {
            return;
        };
        let label = hrdr_app::chatgpt_account_label(&account);
        let login_id = self.open_chatgpt_working(format!("Signing out of {label}…"));
        let tx = self.tx.clone();
        tokio::spawn(async move {
            // Another process may have switched since the page was opened.
            let was_active = sign_in
                .active_account()
                .ok()
                .flatten()
                .is_some_and(|active| active.client_id == account.client_id);
            let outcome = sign_in
                .sign_out(&account.client_id)
                .await
                .map_err(|e| format!("{e:#}"));
            let event = ChatGptEvent::SignedOut {
                login_id,
                was_active,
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
                    Ok(signed) => {
                        if let Some(why) = signed.old_login_error {
                            self.system(hrdr_app::chatgpt_old_login_line(&why));
                        }
                        self.adopt_chatgpt(signed.account);
                    }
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
            ChatGptEvent::SignedOut {
                login_id,
                was_active,
                label,
                outcome,
            } => {
                if self.waits_for_chatgpt(login_id) {
                    self.login_modal = None;
                }
                self.refresh_chatgpt_plan();
                self.model_chatgpt.clear();
                let mut line = hrdr_app::chatgpt_sign_out_line(&label, &outcome);
                // Any other sign-out leaves the login of every agent as it was.
                if was_active && outcome.is_ok() {
                    let on_plan = self
                        .registry
                        .with(|entries| entries.iter().any(|entry| entry.chatgpt_plan));
                    self.rederive_openai_logins(None);
                    self.spawn_provider_models_refresh_for("openai");
                    // As the agents resolve it, without the launch config's key.
                    let moved = self
                        .cfg
                        .resolve_provider("openai")
                        .filter(|_| on_plan)
                        .and_then(|openai| hrdr_app::chatgpt_left_plan_line(&openai));
                    if let Some(moved) = moved {
                        line = format!("{line}\n\n{moved}");
                    }
                }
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
        match plan {
            // Nothing changed: the key is what requests use.
            ChatGptPlan::SavedKey { current } => {
                if self.login_modal.is_none() {
                    let launch_key_set = std::env::var_os("HRDR_API_KEY").is_some();
                    self.login_modal = Some(LoginModal::ChatGpt(ChatGptPage::SavedKey {
                        account,
                        current,
                        selected: 0,
                        warning: hrdr_app::chatgpt_next_launch_warning(launch_key_set),
                    }));
                    return;
                }
                lines.push(hrdr_app::chatgpt_saved_key_line(&label));
            }
            ChatGptPlan::Shadowed { source } => {
                lines.push(hrdr_app::chatgpt_shadowed_line(&label, &source));
            }
            ChatGptPlan::UseOff => {
                self.rederive_openai_logins(None);
                self.spawn_provider_models_refresh_for("openai");
                lines.push(hrdr_app::chatgpt_use_off_line(&label));
            }
            ChatGptPlan::Ready {
                model,
                removed_api_key,
            } => {
                let removed = removed_api_key.as_ref();
                // Nor may the launch config hand the removed key on again.
                if removed.is_some_and(|key| self.cfg.api_key.as_deref() == Some(key.expose())) {
                    self.cfg.api_key = None;
                }
                self.rederive_openai_logins(removed);
                match model {
                    Ok(slug) => {
                        let mut host = TuiHost {
                            app: self,
                            from_hub: false,
                            hub_error: None,
                        };
                        match hrdr_app::use_chatgpt_model(&mut host, &slug) {
                            Ok(reference) => {
                                // The token the switch's completion will carry.
                                let token = self.switch_tokens.load(Ordering::Relaxed);
                                lines.push(hrdr_app::chatgpt_switching_line(&label, &reference));
                                self.chatgpt_switch = Some((token, label, reference));
                            }
                            Err(why) => {
                                lines.push(hrdr_app::chatgpt_not_switched_line(&label, &why));
                            }
                        }
                    }
                    Err(why) => lines.push(hrdr_app::chatgpt_signed_in_but_line(&label, &why)),
                }
                self.spawn_provider_models_refresh_for("openai");
                if removed.is_some() {
                    lines.push(hrdr_app::CHATGPT_KEY_REMOVED.to_string());
                }
            }
        }
        self.popup = Some(NoticePopup::new(lines.join("\n\n")));
    }

    /// Read again whether the active account may use its plan.
    pub(in crate::app) fn refresh_chatgpt_plan(&mut self) {
        self.chatgpt_plan_use = self
            .chatgpt
            .as_ref()
            .and_then(|sign_in| sign_in.active_account().ok().flatten())
            .and_then(|account| account.status.plan_use());
    }

    /// Whether the pane on screen runs on a ChatGPT plan sign-in, and may use
    /// the plan.
    pub(crate) fn pane_chatgpt_plan(&self) -> Option<bool> {
        // What the agent sends with, as it published it.
        let on_plan = self.panes.active_pane().chatgpt_plan;
        self.chatgpt_plan_use.filter(|_| on_plan)
    }
}
