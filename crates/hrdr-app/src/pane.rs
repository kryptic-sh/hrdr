//! Pane switcher view-model: the render-facing rows a frontend draws for the
//! agent list.
//!
//! The panes themselves — the manage-a-set-of-agent-conversations core — live in
//! [`hrdr_agent`] ([`Pane`], [`PaneSet`], [`PaneStatus`]). This module turns that
//! set into a flat list of rows for the TUI's pane switcher, and picks the marker
//! a row shows given a frontend-supplied running spinner.

use crate::{
    PaneId,
    PaneSet,
    PaneStatus,
};

/// One row of the pane switcher: the main agent first, then each sub-agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneRow {
    pub id: PaneId,
    /// The agent's type, as the list names it: the profile it runs as, or —
    /// with no profile — the built-in main agent or the plain sub-agent.
    pub kind: String,
    pub title: String,
    pub status: PaneStatus,
    /// The row is the pane currently being displayed.
    pub active: bool,
}

/// The switcher's rows. Main is always first — it is how you get back.
pub fn pane_rows(panes: &PaneSet) -> Vec<PaneRow> {
    std::iter::once(panes.main())
        .chain(panes.subs())
        .map(|p| PaneRow {
            id: p.id,
            kind: pane_row_kind(p.id.is_main(), p.profile.as_deref()).to_string(),
            title: p.title().to_string(),
            status: p.status,
            active: panes.active() == p.id,
        })
        .collect()
}

/// The type a row shows beside its name: the agent profile it runs as, or —
/// with none — `main` for the session's own agent and `subagent` for a
/// delegated one.
fn pane_row_kind(is_main: bool, profile: Option<&str>) -> String {
    let profile = profile.map(str::trim).filter(|name| !name.is_empty());
    match (is_main, profile) {
        (_, Some(name)) => name.to_string(),
        (true, None) => "main".to_string(),
        (false, None) => "subagent".to_string(),
    }
}

/// The marker a row shows: running spinner, finished tick, or idle dot.
pub fn pane_row_marker(status: PaneStatus, running_marker: &str) -> String {
    match status {
        PaneStatus::Running => running_marker.to_string(),
        PaneStatus::Done => "✓".to_string(),
        PaneStatus::Idle => "·".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_is_always_the_first_row_so_you_can_get_back() {
        let mut panes = PaneSet::new();
        let rows = pane_rows(&panes);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, PaneId::MAIN);
        assert!(rows[0].active, "main is active by default");
        assert_eq!(rows[0].title, "main");
        assert_eq!(rows[0].kind, "main", "the built-in main agent's type");

        // The row names the *agent*, not the session — naming it after the session
        // (which the status bar already shows) says nothing about which agent it is.
        panes.main_mut().state_mut().name = "my session".to_string();
        assert_eq!(pane_rows(&panes)[0].title, "main");
    }

    /// Every row carries its agent's type beside its name: the profile the main
    /// agent launched with, the built-in `main` when it had none, and for a
    /// sub-agent its own profile — or `subagent` when its `task` call named none.
    #[test]
    fn a_row_carries_the_agents_profile_as_its_type() {
        let mut panes = PaneSet::new();
        panes.main_mut().profile = Some("reviewer".to_string());

        let live = hrdr_agent::AgentRegistry::new();
        let register = |label: &str, profile: Option<&str>| {
            live.register_restored_run(
                hrdr_agent::PersistedSubagentRun {
                    label: label.to_string(),
                    profile: profile.map(str::to_string),
                    ..Default::default()
                },
                Vec::new(),
                hrdr_agent::AgentUsage::default(),
                std::path::Path::new("/tmp"),
            )
            .expect("a run this process never spawned registers")
        };
        register("audit the auth module", Some("explorer"));
        register("fix the build", None);
        panes.sync(&live);

        let rows = pane_rows(&panes);
        let shown: Vec<(&str, &str)> = rows
            .iter()
            .map(|row| (row.kind.as_str(), row.title.as_str()))
            .collect();
        assert_eq!(
            shown,
            vec![
                ("reviewer", "main"),
                ("explorer", "audit the auth module"),
                ("subagent", "fix the build"),
            ]
        );

        // A main agent that launched with no profile is the built-in main agent.
        panes.main_mut().profile = None;
        assert_eq!(pane_rows(&panes)[0].kind, "main");
    }
}
