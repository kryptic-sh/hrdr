//! The pages of "Continue with ChatGPT" inside the `/login` modal.

use super::*;
use crate::app::ChatGptPage;

pub(super) fn draw_chatgpt_page(f: &mut Frame, theme: &Theme, inner: Rect, page: &ChatGptPage) {
    let title = Style::default().fg(theme.warn);
    let plain = Style::default().fg(theme.user);
    let muted = Style::default().fg(theme.muted);
    let manage = format!("Manage usage: {}", hrdr_agent::CHATGPT_USAGE_URL);
    let mut lines: Vec<Line> = Vec::new();
    let mut line = |text: String, style: Style| lines.push(Line::from(Span::styled(text, style)));
    match page {
        ChatGptPage::Accounts {
            accounts,
            selected,
            api_key_in_use,
        } => {
            line("ChatGPT accounts".to_string(), title);
            line(String::new(), muted);
            let rows = accounts
                .iter()
                .map(|account| {
                    format!(
                        "{}  —  {}",
                        hrdr_app::chatgpt_account_label(account),
                        hrdr_app::chatgpt_account_detail(account)
                    )
                })
                .chain(std::iter::once("Add another account".to_string()));
            // The header and the footer take the rest of the height.
            let visible = usize::from(inner.height).saturating_sub(6).max(1);
            let first = selected.saturating_sub(visible - 1);
            for (i, row) in rows.enumerate().skip(first).take(visible) {
                if i == *selected {
                    let accent = Style::default().fg(theme.accent);
                    line(format!("› {row}"), accent);
                } else {
                    line(format!("  {row}"), plain);
                }
            }
            line(String::new(), muted);
            if *api_key_in_use {
                line(
                    "An openai API key comes before these plans".to_string(),
                    title,
                );
            }
            line(manage, muted);
            line(
                "↑↓ select · Enter use · o sign out · Esc close".to_string(),
                muted,
            );
        }
        ChatGptPage::Browser { page, .. } => {
            line(
                format!(
                    "{} — waiting for your browser…",
                    hrdr_app::CHATGPT_SIGN_IN_LABEL
                ),
                title,
            );
            line(String::new(), muted);
            if let Some(page) = page {
                let lead = match &page.error {
                    Some(why) => format!(
                        "Couldn't open a browser ({why}). Open this address in a browser on \
                         this machine:"
                    ),
                    None => "If no browser opened, open this address on this machine:".to_string(),
                };
                line(lead, muted);
                line(page.url.clone(), plain);
                line(String::new(), muted);
                line("c copy the address · Esc cancel".to_string(), muted);
            } else {
                line("Esc cancel".to_string(), muted);
            }
        }
        ChatGptPage::Working { what, .. } => {
            line(what.clone(), title);
            line(String::new(), muted);
            line("Esc close".to_string(), muted);
        }
        ChatGptPage::SavedKey {
            account,
            selected,
            warning,
            ..
        } => {
            line(
                format!(
                    "Signed in to ChatGPT as {}",
                    hrdr_app::chatgpt_account_label(account)
                ),
                title,
            );
            line(String::new(), muted);
            line(
                "Requests still use your saved OpenAI API key, not your ChatGPT plan.".to_string(),
                plain,
            );
            if let Some(warning) = warning {
                line((*warning).to_string(), title);
            }
            line(String::new(), muted);
            let rows = [
                hrdr_app::CHATGPT_KEEP_KEY_ACTION,
                hrdr_app::CHATGPT_USE_PLAN_ACTION,
            ];
            for (i, row) in rows.into_iter().enumerate() {
                if i == *selected {
                    let accent = Style::default().fg(theme.accent);
                    line(format!("› {row}"), accent);
                } else {
                    line(format!("  {row}"), plain);
                }
            }
            line(String::new(), muted);
            line(
                "↑↓ select · Enter choose · Esc keep the key".to_string(),
                muted,
            );
        }
        ChatGptPage::Welcome => {
            line(hrdr_app::CHATGPT_NOTICE_TITLE.to_string(), title);
            line(String::new(), muted);
            line(hrdr_app::CHATGPT_NOTICE_BODY.to_string(), plain);
            line(manage, plain);
            line(String::new(), muted);
            line("Got it — Enter".to_string(), muted);
        }
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}
