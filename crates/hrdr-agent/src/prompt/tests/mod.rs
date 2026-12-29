//! Tests of the system prompt, by what they cover; the helpers more than one
//! area uses live here.

use super::*;

mod assembly;
mod bookkeeping;
mod code_quality;
mod environment;
mod listings;
mod messaging;
mod operating;
mod planning;
mod project_docs;
mod safety;
mod verification;

/// Fixed `task` caps, so a rendered Environment block is deterministic.
fn test_limits() -> SubagentLimits {
    SubagentLimits {
        read_only: Some(5),
        write: Some(2),
    }
}

/// Assemble the hrdr-authored prompt for an explicit gate combination — the
/// test-side counterpart of [`capability_sections_for`]. Lets a test ask for
/// any combination (a write agent with no shell, say) without constructing a
/// registry that happens to produce it.
fn render_flags(
    can_write: bool,
    can_delegate: bool,
    delegated: bool,
    shell: Option<hrdr_tools::Shell>,
    has_messaging: bool,
) -> String {
    let mut out = base_section();
    for (_, body) in capability_sections_for(
        can_write,
        // `can_edit` follows `can_write` here to model a main agent that can
        // edit files (`edit`/`replace`); the read-only, jailed and write-only
        // cases are built with `Agent::new` in `lib_tests/prompt.rs`.
        can_write,
        can_delegate,
        delegated,
        shell.as_slice(),
        CapabilityFlags {
            has_jail_tools: false,
            has_messaging,
            has_todo_tools: true,
            has_goal_tools: true,
        },
    ) {
        out.push_str(&section_text(body));
    }
    out
}
