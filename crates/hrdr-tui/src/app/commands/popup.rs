//! Key routing for the notice popup, and the background command detail it opens.

use super::*;

impl super::App {
    /// Open background command `(id, owner)`'s live detail view, recording
    /// whether `Esc` should return to the `/background` list. The entry may
    /// have finished, delivered and been pruned since the frame that drew the
    /// row; that says so instead of opening an empty popup.
    pub(in crate::app) fn open_background_detail_for(
        &mut self,
        id: u64,
        owner: Option<String>,
        from_list: bool,
    ) {
        let sources = self.background_task_sources();
        match hrdr_app::background_command_across(&sources, id, Some(owner.as_deref())) {
            Some(entry) => {
                let text = hrdr_app::background_detail_text_with_owner(
                    &entry.task,
                    entry.owner.as_deref(),
                );
                self.popup = Some(NoticePopup::background_detail(
                    text,
                    entry.task.id,
                    entry.owner,
                    from_list,
                ));
            }
            None => {
                self.toasts
                    .info(format!("background command #{id} is gone"));
            }
        }
    }

    /// Route one key to the open notice popup (a slash command's data output):
    /// Esc or Ctrl+C dismisses it, Up/Down and PgUp/PgDn scroll when the text
    /// overflows, never past the last page. For `BackgroundList`, Up/Down/j/k
    /// move selection and Enter opens the selected command's live detail view.
    /// Caller checks `self.popup.is_some()` first.
    pub(in crate::app) fn popup_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::{
            KeyCode,
            KeyModifiers,
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if key.code == KeyCode::F(3) && !ctrl && !alt {
            if matches!(
                self.popup.as_ref().map(|p| &p.kind),
                Some(PopupKind::BackgroundList { .. })
            ) {
                self.popup = None;
            } else {
                self.background_cmd("");
            }
            return;
        }

        if let Some(PopupKind::BackgroundList { .. }) = self.popup.as_ref().map(|p| &p.kind) {
            match key.code {
                KeyCode::Esc => self.popup = None,
                KeyCode::Char('c') if ctrl => self.popup = None,
                KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                    if let Some(p) = &mut self.popup
                        && let PopupKind::BackgroundList { selected, .. } = &mut p.kind
                    {
                        *selected = selected.saturating_sub(1);
                    }
                }
                KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                    if let Some(p) = &mut self.popup
                        && let PopupKind::BackgroundList { selected, items } = &mut p.kind
                        && !items.is_empty()
                    {
                        *selected = (*selected + 1).min(items.len() - 1);
                    }
                }
                KeyCode::PageUp => {
                    if let Some(p) = &mut self.popup {
                        let step = p.page.max(1) as usize;
                        if let PopupKind::BackgroundList { selected, .. } = &mut p.kind {
                            *selected = selected.saturating_sub(step);
                        }
                    }
                }
                KeyCode::PageDown => {
                    if let Some(p) = &mut self.popup {
                        let step = p.page.max(1) as usize;
                        if let PopupKind::BackgroundList { selected, items } = &mut p.kind
                            && !items.is_empty()
                        {
                            *selected = (*selected + step).min(items.len() - 1);
                        }
                    }
                }
                KeyCode::Home => {
                    if let Some(p) = &mut self.popup
                        && let PopupKind::BackgroundList { selected, .. } = &mut p.kind
                    {
                        *selected = 0;
                    }
                }
                KeyCode::End => {
                    if let Some(p) = &mut self.popup
                        && let PopupKind::BackgroundList { selected, items } = &mut p.kind
                        && !items.is_empty()
                    {
                        *selected = items.len() - 1;
                    }
                }
                KeyCode::Enter if !ctrl && !alt => {
                    let target = self.popup.as_ref().and_then(|p| {
                        if let PopupKind::BackgroundList { selected, items } = &p.kind {
                            items.get(*selected).cloned()
                        } else {
                            None
                        }
                    });
                    if let Some((id, owner)) = target {
                        self.open_background_detail_for(id, owner, true);
                    }
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Esc => {
                let return_to_list = matches!(
                    self.popup.as_ref().map(|p| &p.kind),
                    Some(PopupKind::BackgroundDetail {
                        from_list: true,
                        ..
                    })
                );
                self.popup = None;
                if return_to_list {
                    let sources = self.background_task_sources();
                    let entries = hrdr_app::command_tasks_across(&sources);
                    if !entries.is_empty() {
                        let items = entries
                            .iter()
                            .map(|e| (e.task.id, e.owner.clone()))
                            .collect();
                        self.popup = Some(NoticePopup::background_list(
                            hrdr_app::background_list_text_entries(&entries),
                            items,
                        ));
                    }
                }
            }
            KeyCode::Char('c') if ctrl => self.popup = None,
            KeyCode::Char('r')
                if !ctrl
                    && !alt
                    && self
                        .popup
                        .as_ref()
                        .is_some_and(|p| p.kind == PopupKind::Usage) =>
            {
                self.refresh_provider_usage();
            }
            KeyCode::Up => {
                if let Some(p) = &mut self.popup {
                    p.scroll = p.scroll.saturating_sub(1);
                }
            }
            KeyCode::Down => {
                if let Some(p) = &mut self.popup {
                    p.scroll = p.scroll.saturating_add(1).min(p.max_scroll);
                }
            }
            KeyCode::PageUp => {
                if let Some(p) = &mut self.popup {
                    p.scroll = p.scroll.saturating_sub(p.page.max(1));
                }
            }
            KeyCode::PageDown => {
                if let Some(p) = &mut self.popup {
                    p.scroll = p.scroll.saturating_add(p.page.max(1)).min(p.max_scroll);
                }
            }
            _ => {}
        }
    }
}
