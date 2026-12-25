//! Tool gating of the task-list and goal planning sections.

use super::*;

fn without(tools: &mut ToolRegistry, drop: &[&str]) {
    let keep: Vec<String> = tools
        .defs()
        .into_iter()
        .map(|d| d.function.name)
        .filter(|name| !drop.contains(&name.as_str()))
        .collect();
    tools.retain_only(&keep);
}

fn assert_has_todo_section(p: &str) {
    for needle in [
        "Task list:",
        "`todo_create`",
        "`todo_update`",
        "`todo_list`",
        "two or more steps, edits, or checks",
        "Update a TODO the moment its work completes",
        "repair stale statuses first",
        "Before every progress update and final summary, reconcile",
    ] {
        assert!(says(p, needle), "expected {needle:?} in:\n{p}");
    }
}

fn assert_no_todo_section(p: &str) {
    for needle in [
        "Task list:",
        "`todo_create`",
        "`todo_update`",
        "`todo_list`",
        "two or more steps, edits, or checks",
    ] {
        assert!(!says(p, needle), "unexpected {needle:?} in:\n{p}");
    }
}

fn assert_has_goal_section(p: &str) {
    for needle in [
        "Goals:",
        "`goal_set`",
        "`goal_clear`",
        "multiple files, multiple phases, or a long-running task",
        "`reason`",
        "small single-file task does not need a goal",
    ] {
        assert!(says(p, needle), "expected {needle:?} in:\n{p}");
    }
}

fn assert_no_goal_section(p: &str) {
    for needle in [
        "Goals:",
        "`goal_set`",
        "`goal_clear`",
        "`goal`",
        "multiple files, multiple phases, or a long-running task",
    ] {
        assert!(!says(p, needle), "unexpected {needle:?} in:\n{p}");
    }
}

#[test]
fn default_registries_give_main_and_subagents_both_planning_sections() {
    let tools = ToolRegistry::with_defaults();
    for delegated in [false, true] {
        let p = render_system(&tools, delegated).unwrap();
        assert_has_todo_section(&p);
        assert_has_goal_section(&p);
        assert!(says(
            &p,
            "When your tool set includes a task list, pair the goal with it"
        ));
        assert!(!says(&p, "`goal_show`"));
        assert!(!says(&p, "`goal_pause`"));
        assert!(!says(&p, "`goal_resume`"));
        let todo_pos = p.find("Task list:").unwrap();
        let goal_pos = p.find("Goals:").unwrap();
        let jail_or_write = p.find("Searching:").or_else(|| p.find("Scope:")).unwrap();
        assert!(todo_pos < goal_pos && goal_pos < jail_or_write);
    }
}

#[test]
fn removing_todo_tools_drops_only_the_task_list_section() {
    for drop in [
        &["todo_create"][..],
        &["todo_update"][..],
        &["todo_list"][..],
        &["todo_create", "todo_update", "todo_list"][..],
    ] {
        let mut tools = ToolRegistry::with_defaults();
        tools.drop_jail_only_tools();
        without(&mut tools, drop);
        for delegated in [false, true] {
            let p = render_system(&tools, delegated).unwrap();
            assert_no_todo_section(&p);
            assert_has_goal_section(&p);
        }
    }
}

#[test]
fn removing_goal_tools_or_part_of_them_drops_the_goal_section() {
    for drop in [
        &["goal_set"][..],
        &["goal_clear"][..],
        &["goal_set", "goal_clear"][..],
        &[
            "goal_set",
            "goal_show",
            "goal_pause",
            "goal_resume",
            "goal_clear",
        ][..],
    ] {
        let mut tools = ToolRegistry::with_defaults();
        tools.drop_jail_only_tools();
        without(&mut tools, drop);
        for delegated in [false, true] {
            let p = render_system(&tools, delegated).unwrap();
            assert_has_todo_section(&p);
            assert_no_goal_section(&p);
        }
    }
}

#[test]
fn jailed_agents_get_neither_planning_section() {
    for delegated in [false, true] {
        let mut tools = ToolRegistry::with_defaults();
        tools.cap_to_jail_set();
        let p = render_system(&tools, delegated).unwrap();
        assert_no_todo_section(&p);
        assert_no_goal_section(&p);
        assert!(says(&p, "Searching:"), "{p}");
    }
}
