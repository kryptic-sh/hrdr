//! The commands and skills listings.

use super::*;

/// A registry that has the `command` tool — what gates the listing section.
fn tools_with_command() -> ToolRegistry {
    let mut tools = ToolRegistry::with_defaults();
    tools.register(std::sync::Arc::new(crate::commands::CommandTool {
        commands: std::sync::Arc::new(std::sync::Mutex::new(Default::default())),
    }));
    tools
}

fn test_command(name: &str, description: &str) -> crate::Command {
    crate::Command {
        name: name.to_string(),
        description: description.to_string(),
        body: "THE BODY".to_string(),
        source: "~/secret/place".to_string(),
        source_path: None,
        args: Vec::new(),
        model_invocable: true,
    }
}

/// The listing is a menu: one line per command, name and description only. No
/// bodies (that is what the tool is for) and no source paths (absolute,
/// per-machine, and they would split the shared cache prefix).
#[test]
fn commands_section_lists_names_and_descriptions_only() {
    let commands = [test_command(
        "commit",
        "stage and commit the working changes",
    )];
    let s = commands_section(&tools_with_command(), &commands);
    assert!(
        s.starts_with("\n\nCommands"),
        "own separator + header: {s:?}"
    );
    assert!(says(&s, "`command` tool"), "names the tool that loads one");
    assert!(s.contains("\n- commit — stage and commit the working changes"));
    assert!(!says(&s, "THE BODY"), "bodies are never inlined: {s}");
    assert!(!says(&s, "secret/place"), "no source paths: {s}");
}

/// No commands, or no `command` tool, means no section — the second case is the
/// one that matters: a profile whose `tools:` allow-list drops `command` must
/// not be handed a menu it cannot order from.
#[test]
fn commands_section_is_empty_without_commands_or_without_the_tool() {
    assert!(commands_section(&tools_with_command(), &[]).is_empty());
    let commands = [test_command("commit", "commit the changes")];
    assert!(
        commands_section(&ToolRegistry::with_defaults(), &commands).is_empty(),
        "the default registry has no `command` tool, so nothing may be listed"
    );
}

/// Under budget pressure the descriptions go and the names stay: a name the
/// model cannot see is a command it can never load, while a missing description
/// only costs it a guess.
#[test]
fn commands_section_keeps_every_name_when_the_budget_runs_out() {
    let long = "d".repeat(LISTING_DESCRIPTION_MAX_CHARS);
    let commands: Vec<crate::Command> = (0..200)
        .map(|i| test_command(&format!("command{i:03}"), &long))
        .collect();
    let s = commands_section(&tools_with_command(), &commands);
    assert!(
        s.len() < LISTING_SECTION_MAX_BYTES * 2,
        "the listing stays bounded: {} bytes",
        s.len()
    );
    for i in 0..200 {
        assert!(
            s.contains(&format!("\n- command{i:03}")),
            "every name survives; command{i:03} did not"
        );
    }
    assert!(
        !s.contains(&format!("command199 — {long}")),
        "the tail loses its description, not its name"
    );
}

/// A `model_invocable: false` command is not on the menu: listing it would
/// invite a call the tool then refuses, and burn tokens describing something
/// only the user can start.
#[test]
fn commands_section_omits_user_only_commands() {
    let mut release = test_command("release", "cut a release");
    release.model_invocable = false;
    let commands = [release, test_command("commit", "commit the changes")];
    let s = commands_section(&tools_with_command(), &commands);
    assert!(s.contains("\n- commit — "));
    assert!(!says(&s, "release"), "user-only command is unlisted: {s}");

    // Nothing invocable at all → no section, same as no commands.
    let mut only = test_command("release", "cut a release");
    only.model_invocable = false;
    assert!(commands_section(&tools_with_command(), &[only]).is_empty());
}

/// What the built-ins actually cost every agent that has the `command`
/// tool. Pinned because this section sits in the cached prefix of every
/// prompt: a built-in whose `description:` grows into a paragraph should
/// fail here, not quietly tax every session. One line per command, ~60 bytes
/// each — the current 13-command set costs ~1.2 KiB. Discovery-heavy commands
/// (`:deps` → `:cli`) deliberately stay generic rather than adding one
/// entry per tool, which is what keeps this budget from growing.
#[test]
fn the_builtin_listing_stays_cheap() {
    let s = commands_section(&tools_with_command(), &crate::builtin_commands());
    assert!(
        s.len() < 1800,
        "the built-in commands list in {} bytes:\n{s}",
        s.len()
    );
    for command in crate::builtin_commands() {
        assert!(
            s.contains(&format!("\n- {} — ", command.name)),
            "{} is listed",
            command.name
        );
    }
}

/// A `description:` block scalar is legal YAML, so a description can arrive
/// with newlines and be paragraph-long. The listing is one line per command:
/// flatten it and cut at a word boundary.
#[test]
fn commands_section_flattens_and_trims_a_long_description() {
    let commands = [test_command(
        "verbose",
        &format!("line one\nline two {}", "word ".repeat(60)),
    )];
    let s = commands_section(&tools_with_command(), &commands);
    let line = s
        .lines()
        .find(|l| l.starts_with("- verbose"))
        .expect("the command is listed");
    assert!(!line.contains('\n'));
    assert!(says(line, "line one line two"), "flattened: {line}");
    assert!(line.ends_with('…'), "trimmed with an ellipsis: {line}");
    assert!(line.chars().count() <= LISTING_DESCRIPTION_MAX_CHARS + 20);
}

/// A registry that has the `skill` tool — what gates the skill listing.
fn tools_with_skill() -> ToolRegistry {
    let mut tools = ToolRegistry::with_defaults();
    tools.register(std::sync::Arc::new(crate::skills::SkillTool {
        skills: std::sync::Arc::new(std::sync::Mutex::new(Default::default())),
        available_tools: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    }));
    tools
}

fn test_skill(name: &str, description: &str) -> crate::Skill {
    crate::Skill {
        name: name.to_string(),
        description: description.to_string(),
        body: "THE BODY".to_string(),
        source: "~/secret/place".to_string(),
        source_path: None,
        base_dir: std::path::PathBuf::from("/secret/place/skills").join(name),
        license: None,
        compatibility: None,
        metadata: Default::default(),
    }
}

/// The skill listing is a menu too: names and descriptions, no bodies and no
/// paths — the base directory travels with the tool's result, where it is
/// actually needed and does not split the shared cache prefix.
#[test]
fn skills_section_lists_names_and_descriptions_only() {
    let skills = [test_skill("pdf-fill", "fill in a PDF form")];
    let s = skills_section(&tools_with_skill(), &skills);
    assert!(s.starts_with("\n\nSkills"), "own separator + header: {s:?}");
    assert!(says(&s, "`skill` tool"), "names the tool that loads one");
    assert!(s.contains("\n- pdf-fill — fill in a PDF form"));
    assert!(!says(&s, "THE BODY"), "bodies are never inlined: {s}");
    assert!(!says(&s, "secret/place"), "no paths: {s}");
}

/// No skills, or no `skill` tool, means no section — the second case being the
/// one that matters: a profile whose `tools:` allow-list drops `skill` must
/// not be handed a menu it cannot order from.
#[test]
fn skills_section_is_empty_without_skills_or_without_the_tool() {
    assert!(skills_section(&tools_with_skill(), &[]).is_empty());
    let skills = [test_skill("pdf-fill", "fill in a PDF form")];
    assert!(
        skills_section(&ToolRegistry::with_defaults(), &skills).is_empty(),
        "the default registry has no `skill` tool, so nothing may be listed"
    );
}

/// Same degradation as the command listing, because both go through
/// `name_description_listing`: every name survives a blown budget, the
/// descriptions are what gives.
#[test]
fn skills_section_keeps_every_name_when_the_budget_runs_out() {
    let long = "d".repeat(LISTING_DESCRIPTION_MAX_CHARS);
    let skills: Vec<crate::Skill> = (0..200)
        .map(|i| test_skill(&format!("skill{i:03}"), &long))
        .collect();
    let s = skills_section(&tools_with_skill(), &skills);
    assert!(
        s.len() < LISTING_SECTION_MAX_BYTES * 2,
        "the listing stays bounded: {} bytes",
        s.len()
    );
    for i in 0..200 {
        assert!(
            s.contains(&format!("\n- skill{i:03}")),
            "every name survives; skill{i:03} did not"
        );
    }
    assert!(
        !s.contains(&format!("skill199 — {long}")),
        "the tail loses its description, not its name"
    );
}
