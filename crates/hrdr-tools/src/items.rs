use std::sync::Arc;

#[cfg(doc)]
use crate::ToolContext;

/// A single TODO item, kept by `todo_create` and `todo_update`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TodoItem {
    pub content: String,
    /// Stable per-item reference id, minted by `todo_create` from the session's
    /// counter and shown in the panel as `#N`.
    #[serde(default)]
    pub id: u64,
    /// `pending` | `in_progress` | `completed` | `cancelled`.
    #[serde(default = "default_status")]
    pub status: String,
    /// How the item was verified — the command that was run and what it said.
    ///
    /// Required to move an item to `completed`, and the reason the field exists:
    /// "done" was costing nothing to say. A model that has to name the check
    /// alongside the tick either has one to name or discovers, while writing the
    /// call, that it does not. `None` on anything not newly completed, and on
    /// items restored from a session saved before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// The id of what this item is waiting on: another todo, a background
    /// command or a sub-agent (every id names one thing, so one field holds
    /// all three). While that todo is `pending` or `in_progress`, or that task
    /// is running, the item is blocked, not neglected, so the turn-end nudge
    /// leaves it alone; once a task finishes, its delivery names the item for
    /// reassessment. A link to a finished todo or task is inert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits_on: Option<u64>,
}

impl TodoItem {
    /// Whether the item still represents work to do.
    ///
    /// Excludes `"completed"` and `"cancelled"` because both end an item's
    /// claim on the agent's attention: neither should keep a turn-end nudge
    /// or an idle-wait nudge armed.
    pub fn is_unfinished(&self) -> bool {
        !matches!(self.status.as_str(), "completed" | "cancelled")
    }
}

fn default_status() -> String {
    "pending".to_string()
}

/// Normalize persisted cron and goal content at creation and session adoption.
/// Newlines and tabs remain meaningful content; every other control character is
/// discarded before trimming outer whitespace.
pub fn normalize_cron_goal_content(content: &str) -> String {
    content
        .chars()
        .filter(|&c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect::<String>()
        .trim()
        .to_string()
}

/// A single recurring reminder tracked by the cron tools — a schedule
/// (5-field cron expression) plus the reminder content delivered to the model
/// each time it fires. The per-cron scheduler task is spawned by
/// `cron_create` (and re-armed on session resume) and delivers each fire as a
/// finished `BackgroundTask`, the same path background `shell` commands use.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CronItem {
    /// Stable per-cron id, minted by `cron_create` and shown to the model as
    /// `#N` so it can cancel a specific cron.
    pub id: u64,
    /// The 5-field cron expression (`minute hour dom month dow`), as the model
    /// passed it. Kept verbatim so a resume can re-parse and re-arm.
    pub schedule: String,
    /// The reminder content delivered to the model at each fire.
    pub content: String,
}

/// A session's id counter: the one source of every id the model or the user
/// refers to across kinds — todos, crons, background `shell` commands,
/// sub-agent `task#N`, detached tool calls and cron deliveries — so an id names
/// exactly one thing.
///
/// A cheap clonable handle: every clone mints from the same counter. The
/// session's agent registry in `hrdr-agent` owns the instance for a session
/// (main agent and every sub-agent mint from it), persists its high-water mark
/// in the session file and seeds it on resume above every id the file carries.
/// It lives in this crate only because [`ToolContext`] carries it to the tools
/// that mint.
///
/// [`ToolContext::new`] gives a bare context a counter of its own: that is the
/// fallback for a context no session owns (unit tests, a tool driven outside an
/// agent), and ids from it are unique within that context only.
#[derive(Debug, Clone, Default)]
pub struct SessionIds(Arc<std::sync::atomic::AtomicU64>);

/// The highest value [`SessionIds::seed_above`] accepts. A session file is
/// untrusted input, and seeding from an id near `u64::MAX` would leave no room
/// to mint: the counter would overflow, and in release wrap to `0`, the main
/// agent's key. Clamped here, the counter keeps half the id space ahead of it,
/// which no session can spend. Only a corrupted or hand-edited file carries an
/// id above this, and new ids stay below such an id rather than above it.
pub const SESSION_ID_SEED_MAX: u64 = u64::MAX / 2;

impl SessionIds {
    /// A fresh counter whose first id is 1.
    pub fn new() -> Self {
        Self::default()
    }

    /// Mint the next id. Ids start at 1 and never repeat within the counter.
    ///
    /// # Panics
    ///
    /// When the id space is spent, rather than wrapping to `0` and repeating
    /// ids. Unreachable in practice: [`Self::seed_above`] never starts the
    /// counter above [`SESSION_ID_SEED_MAX`].
    pub fn next(&self) -> u64 {
        let previous = self
            .0
            .try_update(
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
                |n| n.checked_add(1),
            )
            .expect("the session id space is exhausted");
        previous + 1
    }

    /// The highest id minted (or seeded) so far; `0` before the first.
    pub fn last(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Make every later id larger than `highest`, clamped to
    /// [`SESSION_ID_SEED_MAX`]. Never lowers the counter, so seeding from an
    /// older record cannot rewind past ids already handed out.
    pub fn seed_above(&self, highest: u64) {
        self.0.fetch_max(
            highest.min(SESSION_ID_SEED_MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CronCreateTool, TodoCreateTool, Tool, ToolContext};

    /// A session file is untrusted: seeding from an id at the top of the range
    /// must still leave the counter minting fresh ids, never panicking,
    /// wrapping to `0` (the main agent's key) or repeating one.
    #[test]
    fn a_huge_persisted_id_never_makes_the_counter_wrap_or_repeat() {
        let ids = SessionIds::new();
        ids.seed_above(u64::MAX);
        let a = ids.next();
        let b = ids.next();
        assert_ne!(a, 0, "an id is never the main agent's key");
        assert!(b > a, "ids keep increasing: {a} then {b}");
        assert_eq!(a, SESSION_ID_SEED_MAX + 1, "the seed is clamped");
    }

    /// Every kind mints from the one session counter, so an id argument names
    /// exactly one thing: a todo, cron and background command started in one
    /// session never share an id.
    #[tokio::test]
    async fn no_two_kinds_share_an_id_within_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        // A background command's row, minted as `shell` mints one.
        let command = ctx.ids.next();
        TodoCreateTool
            .execute(
                serde_json::json!({"items": [
                    {"content": "first", "status": "in_progress"},
                    {"content": "second", "status": "pending"}
                ]}),
                &ctx,
            )
            .await
            .unwrap();
        CronCreateTool
            .execute(
                serde_json::json!({"schedule": "0 9 * * *", "content": "standup"}),
                &ctx,
            )
            .await
            .unwrap();

        let mut ids = vec![command];
        ids.extend(ctx.todos.lock().unwrap().iter().map(|t| t.id));
        ids.extend(ctx.crons.lock().unwrap().iter().map(|c| c.id));
        let distinct: std::collections::HashSet<u64> = ids.iter().copied().collect();
        assert_eq!(
            distinct.len(),
            ids.len(),
            "every id names one thing: {ids:?}"
        );
    }

    #[test]
    fn normalizes_cron_and_goal_content() {
        assert_eq!(
            normalize_cron_goal_content(" \u{1b}review\r\n\t日本語\u{7f}\u{85}\u{1}\u{9f} "),
            "review\n\t日本語"
        );
        assert_eq!(normalize_cron_goal_content("\u{1b}\r\u{1}\u{85}\u{9f}"), "");
    }
}
