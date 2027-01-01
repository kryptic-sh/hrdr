use super::assembly::separator;
use super::modals::truncate_columns;
use super::pulse::loader_pulse;
use super::working_line::{
    retry_phrases,
    working_phrases,
};
use super::*;

use hrdr_app::relative_time;

use crate::app::PanelScroll;

/// Most body rows one live panel draws — the capped header row included — so
/// the share of the screen a panel takes is the same however long its list is.
/// Rows past the window are reached by scrolling the panel: the wheel over it
/// moves its window one row a notch.
const LIVE_PANEL_MAX_ROWS: usize = 5;

/// Which live panel a wheel notch or a remembered scroll offset belongs to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PanelId {
    Todo,
    Agents,
    Background,
}

impl PanelId {
    /// Every panel, in the order they are drawn and indexed. A new panel is
    /// added here (and to `title`) — the state array and the index derive from
    /// it, so a fourth cannot silently share another's slot.
    const ALL: [PanelId; 3] = [Self::Todo, Self::Agents, Self::Background];

    /// How many panels there are — the length of the app's per-panel scroll
    /// state.
    pub(crate) const COUNT: usize = PanelId::ALL.len();

    /// This panel's slot in the app's per-panel scroll state, which is its place
    /// in [`Self::ALL`].
    pub(crate) fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|panel| *panel == self)
            .expect("every PanelId is listed in ALL")
    }

    /// The name its capped header leads with, so the reader knows which list
    /// the rows below belong to while the header hides the rest.
    fn title(self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::Agents => "agents",
            Self::Background => "background",
        }
    }
}

/// The rows of a panel body its bounded window draws.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct PanelWindow {
    /// Index of the first body row drawn.
    start: usize,
    /// Body rows drawn — the capped header row is not counted.
    visible: usize,
    /// Whether anything is hidden, so the header row goes above the rows.
    capped: bool,
}

/// Which rows of a `total`-row panel body the window draws, when the reader has
/// scrolled it to `offset` or (`None`) left it following `follow`.
///
/// A body that fits `max_rows` is drawn whole and with no header: a short list
/// keeps exactly the panel it had. A longer one spends one of its `max_rows`
/// rows on the header that names the window, and shows the `max_rows - 1` rows
/// from `start` — the scrolled offset, or, while following, the window that
/// puts `follow` at its bottom, like the newest output at the bottom of the
/// transcript. The window never runs past either end of the body.
fn panel_window(
    total: usize,
    follow: usize,
    offset: Option<usize>,
    max_rows: usize,
) -> PanelWindow {
    if total <= max_rows {
        return PanelWindow {
            start: 0,
            visible: total,
            capped: false,
        };
    }
    // A capped panel spends one of its rows on the header, so the window itself
    // shows the rest of the budget.
    let visible = max_rows.saturating_sub(1).max(1);
    let max_start = total.saturating_sub(visible);
    let start = match offset {
        Some(offset) => offset,
        None => follow.saturating_sub(visible - 1),
    }
    .min(max_start);
    PanelWindow {
        start,
        visible,
        capped: true,
    }
}

/// The capped panel's header: which rows of how many the window is showing, so
/// the reader sees there is more than the panel draws and where the window sits
/// in it.
fn panel_header(
    id: PanelId,
    window: PanelWindow,
    total: usize,
    inner: usize,
    theme: &Theme,
) -> Line<'static> {
    let label = format!(
        "{} {}–{} of {total}",
        id.title(),
        window.start + 1,
        window.start + window.visible
    );
    Line::from(Span::styled(
        truncate_columns(&label, inner),
        Style::default().fg(theme.muted).bg(theme.user_bg),
    ))
}

/// One live panel's whole list, before the bounded window picks the rows it
/// draws.
struct PanelBody {
    /// Which panel this is: the scroll state and the wheel target it owns.
    id: PanelId,
    /// Every row the panel would draw, in order.
    lines: Vec<Line<'static>>,
    /// What a click on each row does, by index into `lines`.
    hits: Vec<(usize, RowHit)>,
    /// The row the window keeps in view while the reader has not scrolled the
    /// panel: the in-progress todo, the agent on screen, the newest command.
    follow: usize,
}

/// TODO-panel sort order by status: in-progress items on top, the not-yet-
/// started (pending) ones next, then completed ones, and the cancelled ones
/// last. An unknown status is treated as pending.
fn todo_sort_key(status: &str) -> u8 {
    match status {
        "in_progress" => 0,
        "completed" => 2,
        "cancelled" => 3,
        _ => 1,
    }
}

/// Whether a task is over — completed or cancelled. The panel folds these away
/// behind one row (see [`todo_lines`]), and the status-line payload counts what
/// is left.
pub(crate) fn todo_is_finished(status: &str) -> bool {
    matches!(status, "completed" | "cancelled")
}

/// The agent panel's status leg within a group: running and idle rows before
/// the finished (Done) ones. Main's 0 here keeps a sort by this key alone
/// leading with main; in the panel its top row comes from its own rank in
/// [`agent_panel_rows`].
fn agent_sort_key(row: &hrdr_app::PaneRow) -> u8 {
    if row.id.is_main() {
        0
    } else if row.status == hrdr_app::PaneStatus::Done {
        2
    } else {
        1
    }
}

/// The agent panel's rows in the order they are drawn: the main agent on top,
/// then one contiguous block per agent type (`PaneRow.kind`).
///
/// A type's group sits where its oldest **listed** agent spawned — the first
/// index of that `kind` among the sub-agent rows of `rows`, which `pane_rows`
/// returns in spawn order — and a type first seen later appends below the
/// groups already there. The rank is read from the rows passed in, nothing is
/// carried between calls: a group can drop lower only when its oldest listed
/// agent's row drops out of `rows` while a later agent of that type is still
/// listed (a released finished sub-agent) — the next-oldest listed agent then
/// anchors it, and the groups below it move up. While a group's oldest agent is
/// listed, the panel is a stable column of click targets (row N means agent N)
/// as agents start and finish. Inside a group the order is the panel's usual
/// one ([`agent_sort_key`], then spawn order): running/idle before Done, so a
/// finished oldest agent keeps its group's place and sorts below its siblings.
fn agent_panel_rows(rows: Vec<hrdr_app::PaneRow>) -> Vec<hrdr_app::PaneRow> {
    // Group rank per row: 0 for main (pinned first), then the type's
    // first-appearance index + 1. Main's own kind never claims a rank, so a
    // profile main runs as still gives its sub-agents a group of their own.
    let mut kinds: Vec<String> = Vec::new();
    let mut keyed: Vec<(usize, u8, usize, hrdr_app::PaneRow)> = Vec::with_capacity(rows.len());
    for (spawn, row) in rows.into_iter().enumerate() {
        let rank = if row.id.is_main() {
            0
        } else {
            let group = kinds.iter().position(|kind| *kind == row.kind);
            let group = match group {
                Some(group) => group,
                None => {
                    kinds.push(row.kind.clone());
                    kinds.len() - 1
                }
            };
            group + 1
        };
        keyed.push((rank, agent_sort_key(&row), spawn, row));
    }
    keyed.sort_by_key(|(rank, status, spawn, _)| (*rank, *status, *spawn));
    keyed.into_iter().map(|(_, _, _, row)| row).collect()
}

/// One TODO panel row: `mark #id content`. The `#N` is the same stable
/// reference the todo tools' render shows, so a row the user sees here can be
/// pointed at from the input box (`todo#N` / `task#N`). The status mark leads —
/// the spinner that shows the item being worked on comes before the number.
fn todo_row(t: &hrdr_tools::TodoItem, mark: &str) -> String {
    format!("{mark} #{} {}", t.id, t.content)
}

/// The goal panel's one row: a compact label for the goal's state, so a long
/// intention cannot push the tasks off the panel. The goal itself lives in the
/// popup (a bare `/goal`, or a click on this row).
fn goal_row(goal: &hrdr_tools::Goal) -> String {
    let state = if goal.is_paused() { "paused" } else { "active" };
    format!("○ /goal {state}")
}

/// The TODO panel's rows — one compact goal row first (when a goal is set),
/// then one row per task still to do, marked by status — and what a
/// click on each row does. `None` when the panel has nothing to show at all.
///
/// Active tasks past the configured `todo_panel_max_items` are folded behind a
/// `more` row that reveals them when clicked. Finished tasks (completed,
/// cancelled) are folded away behind a last row: the panel is about what is
/// left, and a list that keeps everything ever done pushes the live work off the
/// bottom. Clicking the row unfolds every finished task, until they age out of
/// the list entirely (`todo_ttl`).
///
/// The list belongs to the agent on screen — every agent has its own, and the
/// todo tools a sub-agent calls write to *its* list, not the main one's.
///
/// Rows are truncated to the panel's inner width, never wrapped: one row is one
/// click target, and a wrapped row would put every hit below it one line off.
fn todo_lines(app: &App, width: usize) -> Option<PanelBody> {
    // Read under the goal's own lock. A poisoned lock still yields its data,
    // as it does for the goal tools and a bare `/goal` — a poisoned goal must
    // not make the row vanish while the popup shows it.
    let goal_row = app
        .panes
        .active_pane()
        .goal
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map(goal_row);
    // Sorted by reference under the lock: this runs every frame, and the rows
    // below format fresh strings anyway, so cloning the items would buy nothing.
    let todos_guard = app.panes.active_pane().todos.lock().ok();
    let mut todos: Vec<&hrdr_tools::TodoItem> = todos_guard
        .as_deref()
        .map(|todos| todos.iter().collect())
        .unwrap_or_default();
    if goal_row.is_none() && todos.is_empty() {
        return None;
    }
    // In-progress items at the top, then the not-yet-started (pending) ones,
    // then completed, then cancelled. Stable, so items keep their relative
    // order within each group.
    todos.sort_by_key(|t| todo_sort_key(&t.status));
    let finished: Vec<&hrdr_tools::TodoItem> = todos
        .iter()
        .copied()
        .filter(|t| todo_is_finished(&t.status))
        .collect();
    let mut active: Vec<&hrdr_tools::TodoItem> = todos
        .into_iter()
        .filter(|t| !todo_is_finished(&t.status))
        .collect();
    let active_total = active.len();
    if !app.show_all_todos {
        active.truncate(app.todo_panel_max_items);
    }

    let bg = app.theme.user_bg;
    // The in_progress mark turns only while the panel's own agent has a turn
    // running — the todo list it shows is that agent's, and a spinner over an
    // idle list claims work nobody is doing. Otherwise the mark is the still
    // `▸`. The other panels' animated marks each cover work that really runs
    // (a Running pane, a live background command, the resume), so they stay.
    let working = app.panes.active_pane().status == hrdr_app::PaneStatus::Running;
    let frame = if working {
        spinner_frame(app.header_anchor.elapsed())
    } else {
        "▸"
    };
    let inner = inner_width(width) as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut hits: Vec<(usize, RowHit)> = Vec::new();
    // The row the panel follows while the reader has not scrolled it: the task
    // being worked on. With nothing in progress it stays at the top of the list.
    let mut follow: Option<usize> = None;
    if let Some(goal_row) = goal_row {
        lines.push(Line::from(Span::styled(
            truncate_columns(&goal_row, inner),
            Style::default().fg(app.theme.accent).bg(bg),
        )));
        hits.push((0, RowHit::ShowGoal));
    }

    let push_todo = |lines: &mut Vec<Line<'static>>, t: &hrdr_tools::TodoItem| {
        let (mark, color) = match t.status.as_str() {
            "completed" => ("✓", app.theme.success),
            "cancelled" => ("✗", app.theme.muted),
            "in_progress" => (frame, app.theme.warn),
            _ => (" ", app.theme.muted),
        };
        lines.push(Line::from(Span::styled(
            truncate_columns(&todo_row(t, mark), inner),
            Style::default().fg(color).bg(bg),
        )));
    };
    for t in &active {
        if follow.is_none() && t.status == "in_progress" {
            follow = Some(lines.len());
        }
        push_todo(&mut lines, t);
    }
    // The rest of the active work is one click away rather than silently cut —
    // a folded count with rows missing under it is how the panel lied before.
    if active_total > app.todo_panel_max_items {
        let label = if app.show_all_todos {
            "▾ show less — click to hide".to_string()
        } else {
            format!(
                "▸ {} more — click to show",
                active_total - app.todo_panel_max_items
            )
        };
        lines.push(Line::from(Span::styled(
            truncate_columns(&label, inner),
            Style::default().fg(app.theme.muted).bg(bg),
        )));
        hits.push((lines.len() - 1, RowHit::ToggleAllTodos));
    }
    // Every finished task is shown once unfolded — the row's count and the rows
    // under it always agree.
    if app.show_done_todos {
        for t in &finished {
            push_todo(&mut lines, t);
        }
    }
    // The finished ones are still in the list (they age out after `todo_ttl`),
    // so the panel offers them rather than pretending they never happened.
    let done = finished.len();
    if done > 0 {
        let label = if app.show_done_todos {
            format!("▾ {done} finished — click to hide")
        } else {
            format!("▸ {done} finished — click to show")
        };
        lines.push(Line::from(Span::styled(
            truncate_columns(&label, inner),
            Style::default().fg(app.theme.muted).bg(bg),
        )));
        hits.push((lines.len() - 1, RowHit::ToggleDoneTodos));
    }
    if lines.is_empty() {
        return None;
    }
    Some(PanelBody {
        id: PanelId::Todo,
        lines,
        hits,
        follow: follow.unwrap_or(0),
    })
}

/// One agent switcher row: its marker, the agent's type beside its name, cut to
/// the panel's inner columns so a click on row N keeps meaning agent N. The pane
/// on screen wears the pointer's hover surface across the whole row — pads and
/// bar included — so the selection reads as a full-width background like a
/// hovered click target. At [`ColorDepth::None`] every colour is reset on the
/// way out, so that row falls back to reverse video, the one marker a
/// monochrome frame can show.
fn agent_row_line(
    item: &hrdr_app::PaneRow,
    frame: &str,
    inner: usize,
    theme: &Theme,
    depth: ColorDepth,
) -> Line<'static> {
    let fg = match item.status {
        hrdr_app::PaneStatus::Done => theme.success,
        _ => theme.accent,
    };
    let (fg, bg) = if item.active {
        hover_colors(fg, theme.user_bg, theme.background, depth)
    } else {
        (fg, theme.user_bg)
    };
    // The type is secondary text, and it rides the same hover surface the row
    // does: `hover_colors` raises a foreground only where that surface would
    // drop it below the readable contrast.
    let type_fg = match item.active {
        true => hover_colors(theme.muted, theme.user_bg, theme.background, depth).0,
        false => theme.muted,
    };
    let selected = if item.active && depth == ColorDepth::None {
        Modifier::REVERSED
    } else {
        Modifier::empty()
    };
    let marker = hrdr_app::pane_row_marker(item.status, frame);
    let [marker, kind, name] = agent_row_title(&marker, &item.kind, &item.title, inner);
    // The name is primary — the status colour, bold — and the type beside it is
    // secondary text, so what the agent *is* reads without displacing what it is
    // called.
    let primary = Style::default()
        .fg(fg)
        .bg(bg)
        .add_modifier(Modifier::BOLD | selected);
    let secondary = Style::default().fg(type_fg).bg(bg).add_modifier(selected);
    let spans: Vec<Span<'static>> = [(marker, primary), (kind, secondary), (name, primary)]
        .into_iter()
        .filter(|(text, _)| !text.is_empty())
        .map(|(text, style)| Span::styled(text, style))
        .collect();
    Line::from(spans)
        // The line's own background is what carries the highlight through the
        // block's padding and left bar (see `render_block`).
        .style(Style::default().bg(bg))
}

/// The agent switcher's rows — one per agent, and the id each row switches to
/// when clicked. `None` while the main agent is the only one: a one-row list of
/// the thing you are already looking at is noise.
///
/// The rows are grouped by agent type in first-appearance order, main pinned
/// first, and each group runs running/idle before Done ([`agent_panel_rows`]).
/// No header separates the groups: every row already prints its type beside
/// its name, and a header would spend a row that is not a click target.
///
/// The panel follows the agent on screen: while the reader has not scrolled it
/// the window keeps the focused agent's row in view, and past
/// [`LIVE_PANEL_MAX_ROWS`] agents the rest are a wheel notch away.
fn subagent_lines(app: &App, width: usize) -> Option<PanelBody> {
    if !app.panes.show_switcher() {
        return None;
    }
    let items = agent_panel_rows(hrdr_app::pane_rows(&app.panes));
    if items.is_empty() {
        return None;
    }
    let follow = items
        .iter()
        .position(|item| item.id == app.panes.active())
        .unwrap_or(0);

    // A running row leads with the same animated spinner as the inference loader
    // (driven off the free-running header clock so it ticks even while idle).
    let frame = spinner_frame(app.header_anchor.elapsed());
    let inner = inner_width(width) as usize;
    let (lines, hits) = items
        .iter()
        .enumerate()
        .map(|(row, item)| {
            (
                agent_row_line(item, frame, inner, &app.theme, app.color_depth),
                (row, RowHit::Agent(item.id)),
            )
        })
        .unzip();
    Some(PanelBody {
        id: PanelId::Agents,
        lines,
        hits,
        follow,
    })
}

/// One switcher row's pieces — the marker, the agent's type with its `·`
/// separator, and the name — cut together to the panel's inner **columns**: the
/// row is a click target, so it must never wrap.
///
/// The type comes before the name, so the columns a narrow panel has go to the
/// type first and the cut lands on the name. A type that *is* the name (the
/// built-in main agent, `main`) is not repeated.
fn agent_row_title(marker: &str, kind: &str, title: &str, inner: usize) -> [String; 3] {
    let name = title.trim();
    let label = match kind == name {
        true => format!("{marker} "),
        false => format!("{marker} {kind} · "),
    };
    let cut = truncate_columns(&format!("{label}{name}"), inner);
    // Only the tail is ever cut, so each piece keeps the part of its own text
    // that fits — the `…` lands in whichever piece the cut fell in.
    let marker_end = char_boundary(&cut, marker.chars().count() + 1);
    let label_end = char_boundary(&cut, label.chars().count());
    [
        cut[..marker_end].to_string(),
        cut[marker_end..label_end].to_string(),
        cut[label_end..].to_string(),
    ]
}

/// The byte index just past `chars` characters of `s`, or its end when it is
/// shorter.
fn char_boundary(s: &str, chars: usize) -> usize {
    s.char_indices().nth(chars).map_or(s.len(), |(i, _)| i)
}

/// The background-command panel's rows — one per running detached `shell`
/// command, and the command id each row opens. `None` while nothing is running.
///
/// The registry is snapshotted through [`hrdr_app::running_rows`], which copies
/// only what a row shows (id, label and the log's last line) under the lock;
/// formatting happens after it is released. This runs every frame, and a running
/// command's log streams into that same lock from its spawned task. Sub-agents
/// are not here (they have their own panels, and their output is shown
/// elsewhere); a finished command is not here either — slice 1 lists what is
/// running, and a finished one is delivered and pruned by the agent's next drain.
///
/// Each row is one line, columns shared out by [`background_row_line`]: a muted
/// leading column (spinner, `#id`, a sub-agent's `[owner]`) as wide as the
/// widest id on screen, the compact label in its own column, then the log's
/// last line in a muted suffix.
///
/// The panel follows the newest running command (the highest id): the window
/// keeps its row in view while the reader has not scrolled the panel, and the
/// rest are a wheel notch away. The full `/background` list stays on the status
/// bar's count and on `/background`.
fn background_lines(app: &App, width: usize) -> Option<PanelBody> {
    let rows = hrdr_app::running_rows_across(&app.background_task_sources());
    if rows.is_empty() {
        return None;
    }
    let bg = app.theme.user_bg;
    // The same animated marker the loader and the agent rows use, driven off the
    // header clock so it ticks even while nothing else is moving.
    let frame = spinner_frame(app.header_anchor.elapsed());
    let inner = inner_width(width) as usize;
    // One column width for every id the panel lists, so the labels and the
    // previews start in the same column whichever ids they are.
    let id_columns = rows
        .iter()
        .map(|row| format!("#{}", row.id).len())
        .max()
        .unwrap_or_default();
    let lines: Vec<Line<'static>> = rows
        .iter()
        .map(|command| background_row_line(command, frame, id_columns, inner, &app.theme, bg))
        .collect();
    let hits: Vec<(usize, RowHit)> = rows
        .iter()
        .enumerate()
        .map(|(row, command)| (row, RowHit::Background(command.id, command.owner.clone())))
        .collect();
    let follow = rows
        .iter()
        .enumerate()
        .max_by_key(|(_, command)| command.id)
        .map_or(0, |(row, _)| row);
    Some(PanelBody {
        id: PanelId::Background,
        lines,
        hits,
        follow,
    })
}

/// Share of the columns left after the leading column that the label takes when
/// a preview shares the row: two fifths, so the log line keeps the rest.
const BACKGROUND_LABEL_SHARE_NUM: usize = 2;
const BACKGROUND_LABEL_SHARE_DEN: usize = 5;

/// The gap between the label column and the preview.
const BACKGROUND_PREVIEW_SEPARATOR: &str = " — ";

/// One background panel row, laid out in columns:
/// `⠹ #267 watch: watch_issue.py — {"id": "8268341239", …`.
///
/// The leading column — the spinner, the right-aligned `#id` (`id_columns`
/// wide) and a sub-agent's `[owner]` — is muted, and its fixed width is what
/// lines every label up under the one above. The label is the compact display
/// form ([`hrdr_tools::compact_background_label`]): a watch running
/// `python3 /home/me/.cache/w/watch_issue.py` reads `watch: watch_issue.py`.
/// The log's last line follows in a muted suffix whose whitespace is collapsed
/// to single spaces and whose home directory is `~`, cut to its own column. A
/// row with no output yet gives the label the whole line instead.
///
/// Every piece is cut by display columns ([`truncate_columns`]): the row is one
/// click target and must never wrap onto a second, which would shift every hit
/// below it.
fn background_row_line(
    row: &hrdr_app::BackgroundRow,
    frame: &str,
    id_columns: usize,
    inner: usize,
    theme: &Theme,
    bg: Color,
) -> Line<'static> {
    let muted = Style::default().fg(theme.muted).bg(bg);
    let primary = Style::default().fg(theme.warn).bg(bg);
    let id = format!("#{}", row.id);
    let mut lead = format!("{frame} {id:>id_columns$} ");
    if let Some(owner) = &row.owner {
        lead.push_str(&format!("[{}] ", expand_tabs(owner)));
    }
    let lead_width = UnicodeWidthStr::width(lead.as_str());
    // A leading column that alone fills the row is the whole row.
    if lead_width >= inner {
        return Line::from(Span::styled(truncate_columns(&lead, inner), muted));
    }
    let avail = inner - lead_width;
    // The label is the model's own command text: sanitized before styling, so a
    // raw ESC in a command cannot reach the terminal as a live escape.
    let label = expand_tabs(&hrdr_tools::compact_background_label(&row.label));
    let preview = row
        .last_line
        .as_deref()
        .map(background_preview)
        .unwrap_or_default();
    let mut spans = vec![Span::styled(lead, muted)];
    let sep_width = UnicodeWidthStr::width(BACKGROUND_PREVIEW_SEPARATOR);
    let label_columns = avail * BACKGROUND_LABEL_SHARE_NUM / BACKGROUND_LABEL_SHARE_DEN;
    let preview_columns = if preview.is_empty() {
        0
    } else {
        avail.saturating_sub(label_columns + sep_width)
    };
    // No preview, or no room left for one: the label takes the rest of the row
    // and nothing is padded.
    if preview_columns == 0 {
        spans.push(Span::styled(truncate_columns(&label, avail), primary));
        return Line::from(spans);
    }
    // The label is cut to its column and padded to it, so the previews of the
    // rows on screen start in one column.
    let label = truncate_columns(&label, label_columns);
    let pad = label_columns.saturating_sub(UnicodeWidthStr::width(label.as_str()));
    spans.push(Span::styled(format!("{label}{}", " ".repeat(pad)), primary));
    spans.push(Span::styled(BACKGROUND_PREVIEW_SEPARATOR, muted));
    spans.push(Span::styled(
        truncate_columns(&preview, preview_columns),
        muted,
    ));
    Line::from(spans)
}

/// The log's last line as a row's preview text: control characters neutralized
/// ([`expand_tabs`]), all whitespace collapsed to single spaces and the home
/// directory shortened to `~`. The line is the command's own raw output, so a
/// tab, a multi-line JSON object or a live ESC must not reach the terminal or
/// the row's one line as it was written.
fn background_preview(line: &str) -> String {
    let clean = expand_tabs(line);
    let collapsed = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    hrdr_tools::shorten_home(&collapsed)
}

/// The turn status row: spinner + live stats (context size, in/out ratio,
/// token throughput), closing the transcript while a turn runs. `None` when the
/// agent on screen isn't working.
///
/// While a turn runs on the pane in view, one row shows it **without
/// `/verbose`** — what it is doing (`⣾ waiting for <model>…`, `⣾ editing
/// src/lib.rs`, `⣾ running 2 tools: "run the session tests"`), the wall time
/// since the turn began and (on the main pane) the Esc-Esc hint. It is the one
/// animated line: the activity summary line carries only settled counts plus,
/// while a member is in flight, the live tail in its accent colour. The row is
/// one line at every width — the hint drops first, then the description
/// shortens ([`working_phrases`]), then the row is cut at its tail (which cuts
/// the time, and past the spinner on a very narrow terminal) — so the layout
/// does not move as a turn passes from one phase to the next. With `/verbose`
/// the statistics rows stay as they are while the model works; during a tool
/// call, where they hide, the short row takes over. Compaction's row is
/// unchanged.
///
/// The stats are packed into lines of at most `width` cells, breaking between
/// ` · `-delimited segments: on a narrow terminal the line wraps by section, so
/// a continuation row never starts with the `·` separator. A single segment
/// wider than the terminal still wraps at word boundaries downstream.
///
/// Every row here wears the colour pulse ([`loader_pulse`]) on the same tick
/// its spinner steps on — this is the active row, and no other row on screen
/// pulses.
fn loader_line(app: &App, width: u16) -> Option<Vec<Line<'static>>> {
    if app.auto_resume_in_flight && app.panes.active().is_main() {
        let elapsed = app.header_anchor.elapsed();
        let frame = spinner_frame(elapsed);
        let tick = animation_tick(elapsed);
        let segments = [format!(" {frame} resuming session…")];
        return Some(
            pack_loader_segments(&segments, width as usize)
                .into_iter()
                .map(|text| loader_pulse(&text, app, tick))
                .collect(),
        );
    }
    let pane = app.panes.active_pane();
    // Compaction is chrome the status bar never announces: nothing else on
    // screen says the conversation is being summarized, so its indicator shows
    // either way. No turn and not compacting → no row at all.
    if !pane.compacting && pane.status != hrdr_app::PaneStatus::Running {
        return None;
    }
    // With `/verbose` the statistics rows stay as they are while the model
    // works. Without it — and during a tool call, where the stats hide because
    // the model is idle — the short row carries the phase instead.
    if !(pane.compacting || (app.verbose && pane.turn.inferring())) {
        let text = working_line(app, pane, width);
        return Some(vec![loader_pulse(
            &text,
            app,
            animation_tick(working_wall(pane)),
        )]);
    }
    // The loader describes **the agent you are looking at**, and the clock it reads
    // is that agent's own. Watching a sub-agent work used to show the *main* agent's
    // spinner, throughput and elapsed time — and a sub-agent grinding away under an
    // idle main agent showed no loader at all.
    let turn = &pane.turn;
    // The model's own working time: the tool calls it waited on don't count, so
    // the clock freezes while they run rather than inflating the turn.
    let elapsed = turn.infer_elapsed();
    let frame = spinner_frame(elapsed);
    let speed = turn.tok_per_sec();

    let ctx = match pane.state().usage.last() {
        Some((prompt, completion)) => {
            let ratio = if completion > 0 {
                prompt as f64 / completion as f64
            } else {
                0.0
            };
            format!("ctx {prompt} tok · in/out {prompt}/{completion} ({ratio:.1}:1)")
        }
        None => "ctx —".to_string(),
    };

    // "started …" segment, in relative terms.
    let started_at = turn.started_at.map(hrdr_app::time_from_system);
    let started = started_at.map_or(String::new(), |t| format!("started {}", relative_time(t)));
    // Compaction is the session's agent summarizing itself — not something a
    // sub-agent's pane should claim to be doing.
    let segments: Vec<String> = if pane.compacting {
        vec![
            format!(" {frame} compacting context — summarizing the conversation…"),
            format!("{:.1}s", elapsed.as_secs_f64()),
            started,
        ]
    } else {
        // Time to first token: how long the provider took to start streaming.
        let ttft = match turn.ttft() {
            Some(secs) => format!("ttft {secs:.2}s"),
            None => String::new(),
        };
        let phase = if turn.first_token_at.is_some() {
            "generating"
        } else {
            "inferring"
        };
        // A retry being waited out is the round's state: the stats row carries
        // the countdown where it would otherwise claim the model is working.
        let phase = retry_phrases(pane, std::time::Instant::now())
            .map_or_else(|| phase.to_string(), |(line, _)| line);
        vec![
            format!(" {frame} {phase}"),
            ctx,
            format!("{speed:.1} tok/s ({} out)", turn.out_tokens()),
            ttft,
            format!("{:.1}s", elapsed.as_secs_f64()),
            started,
        ]
    };
    // Warn-colored, normal weight: the loader is a status row, not a heading —
    // the spinner and the pulse carry the animation's emphasis.
    let tick = animation_tick(elapsed);
    Some(
        pack_loader_segments(&segments, width as usize)
            .into_iter()
            .map(|text| loader_pulse(&text, app, tick))
            .collect(),
    )
}

/// The wall time since `pane`'s turn began: the clock the turn status row's
/// spinner and its colour pulse ride, so both keep moving while the model's own
/// working clock ([`hrdr_agent::TurnStats::infer_elapsed`]) is frozen on a tool
/// call.
fn working_wall(pane: &hrdr_agent::Pane) -> std::time::Duration {
    pane.turn.started.map(|t| t.elapsed()).unwrap_or_default()
}

/// The one-row turn status: `⣾ waiting for <model>… · 6s · Esc Esc to stop`,
/// `⣾ editing src/lib.rs · …` or `⣾ running 2 tools: "run the session
/// tests" · …` — what the turn is doing right now, at every width.
///
/// The description is **what is actually running**: the live call's own words,
/// which the collapsed activity summary hides while the call is a section
/// member — a `shell` call's `description` in quotes, any other tool's
/// tool-line summary behind its progressive verb (`tool_words`). Every
/// phase reads as a phrase rather than a fragment: `waiting for <model>…`
/// before the round's first token, `writing…` while its reply streams,
/// `thinking…` while a thought block is still open at the tail
/// (`reasoning_open` — no delta alone tells reasoning apart from reply
/// text), and `running …` while tools run.
///
/// The time is wall time since the turn began ([`hrdr_agent::TurnStats::started`],
/// the turn clock's own monotonic start), not the model's working time: while
/// tools run the working clock freezes, and this row is exactly what says the
/// turn is still going. The spinner rides the same wall clock so it keeps
/// turning through every phase. Width rules, in order — the first candidate
/// that fits is the row: the descriptive phrase and the hint, the descriptive
/// phrase, then each shorter level [`working_phrases`] offers for the phase,
/// then the bare row cut. A single mapped call goes phrase → kind (`editing
/// a file`) → `running a tool`, one the verb table does not name phrase →
/// `running a tool`; several calls go `running N tools: <detail>`
/// → `running N tools` → `running tools`, with no kind level; waiting goes
/// `waiting for <model>…` → `waiting…`; `writing…` and `thinking…` have one
/// phrase, so they are cut once the hint drops. No level but the first carries
/// the hint, so the waiting row never promises `Esc Esc` while dropping the
/// model's name; the row is cut last rather than wrapped — one row is what
/// keeps the layout still across phases.
fn working_line(app: &App, pane: &hrdr_agent::Pane, width: u16) -> String {
    let wall = working_wall(pane);
    let frame = spinner_frame(wall);
    let time = human_duration(wall.as_millis() as u64);
    let rows: Vec<String> = working_phrases(app, pane, std::time::Instant::now())
        .into_iter()
        .map(|phrase| format!(" {frame} {phrase} · {time}"))
        .collect();
    // Esc-Esc stops this turn only on the main pane: elsewhere the chord
    // cancels the *main* turn (or a `!command`), never the one on screen, so
    // promising it there would be a lie.
    let Some(descriptive) = rows.first() else {
        return String::new();
    };
    let with_hint = if app.panes.active().is_main() {
        format!("{descriptive} · Esc Esc to stop")
    } else {
        descriptive.clone()
    };
    if with_hint.width() <= width as usize {
        return with_hint;
    }
    if let Some(fit) = rows.iter().find(|row| row.width() <= width as usize) {
        return fit.clone();
    }
    let bare = rows.last().map(String::as_str).unwrap_or_default();
    truncate_columns(bare, width as usize)
}

/// Pack ` · `-delimited loader segments into lines of at most `width` cells,
/// breaking between segments so a wrapped line never leads with the `·`
/// separator. Every line after the first is indented one cell — a wrapped row
/// lines up under the spinner instead of starting flush at the terminal's edge
/// — and the indent counts against `width`. Empty segments (an absent
/// ttft/started) are dropped.
pub(super) fn pack_loader_segments(segments: &[String], width: usize) -> Vec<String> {
    pack_segment_rows(segments, width)
        .into_iter()
        .map(|row| row.join(" · "))
        .collect()
}

/// The rows [`pack_loader_segments`] joins, as the segments each row holds: the
/// first row's first segment verbatim, a wrapped row's first segment carrying
/// the one-cell indent. A renderer that paints the ` · ` separators itself —
/// the activity summary fades them — packs through this and keeps the segments
/// whole.
pub(super) fn pack_segment_rows(segments: &[String], width: usize) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut line = String::new();
    for seg in segments.iter().filter(|s| !s.is_empty()) {
        if line.is_empty() {
            // The first line carries the spinner's own leading space; each line
            // after it gets a fresh indent when it starts.
            line = if rows.is_empty() {
                seg.clone()
            } else {
                format!(" {seg}")
            };
            rows.push(vec![line.clone()]);
        } else {
            let joined = format!("{line} · {seg}");
            // Display cells, not chars: a wide (CJK) segment takes two cells
            // per char and would overrun a row measured in chars.
            if joined.width() <= width {
                line = joined;
                if let Some(row) = rows.last_mut() {
                    row.push(seg.clone());
                }
            } else {
                line = format!(" {seg}");
                rows.push(vec![line.clone()]);
            }
        }
    }
    rows
}

/// What sits directly above a trailing block of the frame — the working status
/// row, the queued prompts, or the live panels — and so whether the block
/// needs a separator row of its own above it in the comfy style.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Above {
    /// Nothing: the transcript rendered no blocks and nothing trailing has been
    /// placed yet.
    Nothing,
    /// A rendered block on `bg`. A **tinted** surface above gets a separator
    /// between its pad and the next block's own; an **untinted** one already
    /// supplies the blank row in its bottom pad. A listed activity section's
    /// trailing gap row is reported untinted whatever its surface: it is that
    /// blank row itself, so no separator stacks on it. A queued prompt is
    /// reported untinted for the same reason: the trailing separator row it
    /// draws is what the block below it sits off.
    Block(Color),
    /// The working status row: one plain row on the terminal's own background
    /// with no pad rows of its own, so a tinted block below it always needs the
    /// separator.
    WorkingRow,
}

/// The working status row: the turn status row while a turn runs on the pane
/// in view, on the terminal's own background with no block chrome — as it was
/// when it sat above the input. It heads the live blocks, **above the queued
/// prompts**: a queued message always sits below what the turn is doing.
///
/// `above` is the surface it sits off. Its top is exactly one blank row off
/// that surface either way — the separator when that surface is tinted or
/// absent (the transcript's first row), the block's own bottom pad when it is
/// untinted — and it has no bottom pad, so the tinted block below it (a queued
/// prompt or a live panel) gets the separator. The compact layout style has no
/// pad rows and no separators: the row sits flush against the blocks either
/// side of it.
///
/// Empty when the pane in view is neither working, compacting, nor
/// auto-resuming.
pub(super) fn working_row_chunks(app: &App, width: u16, above: Above) -> Vec<Chunk<'static>> {
    let Some(lines) = loader_line(app, width) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(2);
    if app.layout != LayoutStyle::Compact
        && !matches!(above, Above::Block(bg) if bg == Color::Reset)
    {
        out.push(separator());
    }
    out.push(Chunk::plain(ChunkRows::Ready(Rc::new(lines)), None));
    out
}

/// The live panels that close the transcript: the TODO list, the sub-agent
/// switcher and the background commands, in that order, below the queued
/// prompts and the working status row ([`working_row_chunks`]).
///
/// They used to be fixed sections between the transcript and the input, which
/// charged the reader those rows on every frame whether or not anything was in
/// them. As trailing chunks they cost only what they show, and they scroll away
/// with the rest of the scrollback — so the reader's viewport is the whole
/// window minus the input.
///
/// `above` is what precedes the first panel. The panels sit off it exactly as a
/// transcript block would: a tinted surface above gets a separator between its
/// pad and the panel's own, an untinted surface already supplies the blank row
/// in its bottom pad, and the turn status row — which has no pad — asks for the
/// separator. Either way the panel's bg section is preceded by exactly one
/// blank line, like every other box, after a queued prompt's own trailing
/// separator. The compact layout style has no pad rows and no separators: every
/// panel is its own body rows, flush against the one above it.
///
/// Each panel's body is clipped to [`LIVE_PANEL_MAX_ROWS`] rows — the capped
/// header row included — so a long list costs the same rows as a short one; the
/// rows past the window are a wheel notch away ([`panel_window`]). Beside the
/// chunks it hands back the scroll state the frame publishes — the window
/// bounds a wheel notch clamps against, by panel index — which the frame writes
/// back once the chunks it borrowed are gone.
pub(super) fn live_panel_chunks(
    app: &App,
    width: u16,
    above: Above,
) -> (Vec<Chunk<'static>>, [PanelScroll; PanelId::COUNT]) {
    let w = width as usize;
    let compact = app.layout == LayoutStyle::Compact;
    let mut out = Vec::new();
    let mut scrolls = [PanelScroll::default(); PanelId::COUNT];
    // Whether the next tinted panel needs a separator above it: a tinted
    // surface above — or the turn status row, which has no bottom pad of its own —
    // does; an untinted block's pad row and a queued prompt's trailing
    // separator are already that blank row. The compact style never separates
    // two blocks, so it never starts a panel with one.
    let mut spacer = !compact
        && match above {
            Above::Nothing => false,
            Above::Block(bg) => bg != Color::Reset,
            Above::WorkingRow => true,
        };
    let bodies = [
        todo_lines(app, w),
        subagent_lines(app, w),
        background_lines(app, w),
    ];
    for (id, body) in PanelId::ALL.into_iter().zip(bodies) {
        // A panel with nothing to show holds no scroll: it opens on its own
        // active row the next time it has a list. Its slot stays the default,
        // which is what the frame writes back.
        let Some(body) = body else {
            continue;
        };
        let total = body.lines.len();
        let offset = app.panel_scroll[id.index()].offset;
        let window = panel_window(total, body.follow, offset, LIVE_PANEL_MAX_ROWS);
        scrolls[id.index()] = PanelScroll {
            start: window.start,
            // Offsets only exist for a panel the reader scrolled: following
            // stays `None` (writing `Some(window.start)` back here would turn
            // the followed window into a scroll offset, and the panel would stop
            // following the active row after one draw), and a list that fits
            // again drops the offset so following resumes. A remembered offset
            // is the row the frame clamped it to, so a burst of notches cannot
            // drift past the end.
            offset: match (window.capped, offset) {
                (true, Some(_)) => Some(window.start),
                _ => None,
            },
        };
        let (body, hits) = window_body(body, window, w, &app.theme);
        let rule = match id {
            PanelId::Todo => app.theme.success,
            PanelId::Agents => app.theme.accent,
            PanelId::Background => app.theme.warn,
        };
        if spacer {
            out.push(separator());
        }
        out.extend(panel(
            body,
            w,
            app.theme.user_bg,
            rule,
            app.layout,
            hits,
            id,
        ));
        // The panel below is tinted too: it needs its own separator.
        spacer = !compact;
    }
    (out, scrolls)
}

/// Draw one panel's body through its bounded window: the capped header row when
/// anything is hidden, the rows the window shows, and the click hits rebased
/// onto the rows actually drawn, so a click still lands on what is under the
/// pointer.
fn window_body(
    body: PanelBody,
    window: PanelWindow,
    width: usize,
    theme: &Theme,
) -> (Vec<Line<'static>>, Vec<(usize, RowHit)>) {
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(window.visible + 1);
    // The header takes the first row, so every hit below it moves down one.
    let shift = match window.capped {
        true => {
            let total = body.lines.len();
            lines.push(panel_header(
                body.id,
                window,
                total,
                inner_width(width) as usize,
                theme,
            ));
            1
        }
        false => 0,
    };
    lines.extend(
        body.lines
            .into_iter()
            .skip(window.start)
            .take(window.visible),
    );
    let end = window.start + window.visible;
    let hits = body
        .hits
        .into_iter()
        .filter(|(row, _)| (window.start..end).contains(row))
        .map(|(row, hit)| (row - window.start + shift, hit))
        .collect();
    (lines, hits)
}

/// One live panel: the panel itself — `bg` behind it, a `rule`-colored left
/// edge — and `hits` saying what a click on each of its body rows does. The
/// block wears the same chrome as every transcript entry ([`render_block`]
/// supplies its own pad row above and below in the comfy style; the compact
/// style `layout_pad` keeps none); [`live_panel_chunks`] adds the separator a
/// tinted surface above needs, so a panel's spacing matches the blocks around
/// it in every case. The panel never emits a separator of its own.
///
/// The chunk carries its [`PanelId`], which is how the frame publishes the
/// panel's screen rect for the wheel and where its scroll state lives.
fn panel(
    body: Vec<Line<'static>>,
    width: usize,
    bg: Color,
    rule: Color,
    style: LayoutStyle,
    hits: Vec<(usize, RowHit)>,
    id: PanelId,
) -> [Chunk<'static>; 1] {
    [Chunk {
        rows: ChunkRows::Ready(Rc::new(render_block(body, width, bg, Some(rule), style))),
        logo: false,
        hit_target: None,
        row_hits: hits,
        panel: Some(id),
    }]
}

#[cfg(test)]
mod tests;
