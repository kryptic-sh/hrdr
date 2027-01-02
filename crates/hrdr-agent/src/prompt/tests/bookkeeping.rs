//! Guidance on releases, the changelog, the backlog, message stamps and slices.

use super::*;

/// "cut a release" is a whole workflow, and the prompt spells it out.
///
/// Left to itself a model does part of it — bumps the manifest and stops, or
/// tags without touching the changelog, or invents a version out of the air.
/// The steps are ordered (version → changelog → manifest → commit → tag → push),
/// the version comes from semver applied to what actually changed, and the
/// manifest is wherever *this* ecosystem keeps it — a Rust project and a PHP one
/// do not agree on what "bump the version" means.
///
/// The tag is the part that cannot be taken back: pushing it is usually what
/// makes CI publish. So the prompt says to be green first, and never to move a
/// tag that already exists.
#[test]
fn the_prompt_spells_out_how_to_cut_a_release() {
    let tools = ToolRegistry::with_defaults();
    let p = render_system(&tools, false).unwrap();
    assert!(p.contains(r#"Releasing — "cut a release""#));
    assert!(
        says(
            &p,
            "pick the version, update the changelog, bump the manifest, commit, tag, push"
        ),
        "the steps, in order — a half-cut release is a broken one"
    );

    // Semver, including the 0.x rule that a released-software habit gets wrong.
    assert!(says(&p, "a breaking change\n  is MAJOR"));
    assert!(
        says(&p, "Below 1.0 (`0.y.z`), a breaking change bumps the MINOR"),
        "pre-1.0 has its own rule and this project is 0.2.x"
    );

    // The manifest is wherever this ecosystem keeps it — a manifest, a
    // gemspec, a `VERSION` file — not an itemized per-language table; and
    // the lockfile that records it has to move with it.
    assert!(
        says(&p, "a manifest, a gemspec, a\n  `VERSION` file"),
        "the version lives wherever this ecosystem keeps it"
    );
    assert!(
        says(&p, "regenerate the lockfile with the project's own package"),
        "lockfiles follow"
    );
    assert!(
        says(&p, "the tag _is_ the version"),
        "Go has no manifest to bump"
    );
    assert!(
        says(
            &p,
            "No version field\n  anywhere is a question for the user"
        ),
        "an invented version is worse than asking"
    );

    // The changelog is updated — or STARTED, if the project has none: a
    // release with no record is worse than one whose record began late.
    assert!(says(
        &p,
        "If the project has no changelog at all, start one"
    ));
    assert!(says(&p, "Name the APIs, files and behaviours that changed"));

    // The irreversible step, guarded.
    assert!(says(&p, "Make sure the tree is green"));
    assert!(says(&p, "Never move or reuse a tag"));
    // Staging stays explicit here too — a release commit is still a commit.
    assert!(says(&p, "**by name**"));
}

/// The main agent is told to log notable changes in `[Unreleased]` as it
/// works, so a release is an audit of an already-complete changelog rather
/// than the moment it gets written. A read-only agent — which commits
/// nothing — is not.
#[test]
fn the_prompt_says_keep_the_changelog_current_as_you_work() {
    let tools = ToolRegistry::with_defaults();
    let write = render_system(&tools, false).unwrap();
    assert!(
        says(&write, "Keep the changelog current as you work"),
        "{write}"
    );
    assert!(
        says(&write, "in the SAME commit as the change"),
        "the entry ships with the change, not at release time"
    );
    assert!(
        says(&write, "cutting a release is just an audit"),
        "release audits an already-complete changelog"
    );

    let mut ro = ToolRegistry::with_defaults();
    let names = ro.read_only_names();
    ro.retain_only(&names);
    let read = render_system(&ro, false).unwrap();
    assert!(
        !says(&read, "Keep the changelog current as you work"),
        "a read-only agent commits nothing, so it gets no changelog discipline"
    );
}

/// A backlog doubles as the queue of what the user asked for, so a session
/// can stop and resume: every new request is recorded there when it is made,
/// even one that arrives while another task is running. Only the committing
/// main agent maintains it; a read-only agent or a sub-agent does not.
#[test]
fn the_prompt_says_record_every_requested_task_in_the_backlog() {
    let tools = ToolRegistry::with_defaults();
    let write = render_system(&tools, false).unwrap();
    assert!(
        says(&write, "record every new task the user asks for in it"),
        "{write}"
    );
    assert!(
        says(
            &write,
            "including work requested while another task is still in progress"
        ),
        "requests added mid-task are queued too"
    );
    assert!(
        says(&write, "resumable from it without losing a request"),
        "the point of the rule is stop/resume"
    );

    let mut ro = ToolRegistry::with_defaults();
    let names = ro.read_only_names();
    ro.retain_only(&names);
    let read = render_system(&ro, false).unwrap();
    assert!(!says(&read, "record every new task the user asks for"));
    let sub = render_system(&tools, true).unwrap();
    assert!(!says(&sub, "record every new task the user asks for"));
}

/// The tool sets the bookkeeping tests compare: a main writer, a write
/// sub-agent, a read-only main agent, and a delegated read-only explorer.
fn bookkeeping_prompts() -> [(&'static str, String); 4] {
    let tools = ToolRegistry::with_defaults();
    let mut ro = ToolRegistry::with_defaults();
    let names = ro.read_only_names();
    ro.retain_only(&names);
    [
        ("main write", render_system(&tools, false).unwrap()),
        ("write sub-agent", render_system(&tools, true).unwrap()),
        ("read-only", render_system(&ro, false).unwrap()),
        ("read-only explorer", render_system(&ro, true).unwrap()),
    ]
}

/// The example stamp the base prompt shows the model.
const EXAMPLE_USER_STAMP: &str = "[2026-07-16 14:30:05 +08:00]";

/// Most user-role messages carry hrdr's `[date time offset]` stamp
/// (`timestamped_user_message`), so every agent — main or sub, writing or
/// read-only — is told what it is: hrdr's clock, not the sender's text.
#[test]
fn every_agent_is_told_the_user_message_stamp_is_hrdrs_clock() {
    for (who, prompt) in bookkeeping_prompts() {
        for rule in [
            "hrdr starts most user-role messages",
            &format!("with a stamp like `{EXAMPLE_USER_STAMP}`"),
            "a compaction summary and a flattened tool result carry none",
            "hrdr writes the stamp, not the sender, so it is not part of what they typed",
            "Use it as your clock",
            "set when the system prompt was last built and can be days old",
            "if you have been working since it, time has passed",
        ] {
            assert!(says(&prompt, rule), "{who} is missing {rule:?}");
        }
    }
}

/// The example in the prompt is the real stamp format, not an
/// approximation of it: `strip_user_timestamp` only strips a group that
/// parses as `USER_TIMESTAMP_FMT`.
#[test]
fn the_prompts_example_stamp_is_the_real_format() {
    let stamped = format!("{EXAMPLE_USER_STAMP} hello");
    assert_eq!(crate::strip_user_timestamp(&stamped), "hello");
    assert!(says(&base_section(), EXAMPLE_USER_STAMP));
}

/// Any agent that can write is told to work and commit in small slices; a
/// read-only agent, which commits nothing, is not.
#[test]
fn a_writing_agent_works_in_small_slices() {
    for (who, prompt) in bookkeeping_prompts() {
        let writes = who.contains("write");
        for rule in [
            "Work in small slices, and keep commits small",
            "reviewable in one read",
            "a move or rename lands apart from the behaviour change",
            "split that growth into the next slice",
        ] {
            assert_eq!(says(&prompt, rule), writes, "{who}: {rule:?}");
        }
    }
}

/// Backlog and plan edits made mid-slice are committed and pushed on their
/// own, so the record does not wait on the slice's code. Only the main agent
/// commits and pushes, so only it gets the rule.
#[test]
fn the_main_agent_commits_backlog_edits_apart_from_uncommitted_slice_code() {
    for (who, prompt) in bookkeeping_prompts() {
        let main = who == "main write";
        for rule in [
            "Commit and push backlog and plan edits that are not part of the slice in progress",
            "even while that slice's code is still uncommitted",
            "Stage only those docs by name and leave the code unstaged",
            "`git add -p` is interactive and refused",
            "write `git diff -U0 -- <file>` to a patch outside the tree",
            "`git apply --cached --unidiff-zero` the rest, and delete the patch",
            "This is the one exception to running the full gate before a commit",
            "the code gate would test your uncommitted slice, not the commit",
            "Edits the slice itself ships or closes",
        ] {
            assert_eq!(says(&prompt, rule), main, "{who}: {rule:?}");
        }
    }
}

/// The backlog holds open work only; facts, decisions and declined ideas go
/// to the doc that owns the topic; done entries are deleted, never
/// annotated; the backlog is pruned as it grows; a plan is deleted when it
/// ships; a move lands apart from wording edits; the project's own layout
/// comes first, and the new layout is one file per item; the old instruction
/// to keep declined ideas and coverage gaps in the backlog is gone.
#[test]
fn the_backlog_holds_open_work_and_topic_docs_own_the_facts() {
    for (who, prompt) in bookkeeping_prompts() {
        let main = who == "main write";
        for rule in [
            "Follow the project's own",
            "Never convert it or start a second",
            "docs/backlog/README.md",
            "one `docs/backlog/<kebab-name>.md` per open item",
            "plans in `docs/plan/` listed in its `README.md`",
        ] {
            assert!(says(&prompt, rule), "{who} is missing {rule:?}");
        }
        for rule in [
            "In any layout, the plan says what we intend to build and in what order",
            "Delete a completed plan: move what it established to the doc that owns the topic and mark its index line done without the link",
            "retire a nearly completed one the same way after moving its open items to the backlog",
            "with a title, date, what is open, what it would take",
            "Never convert a project's layout unasked or start a second beside it",
            "`docs/backlog/README.md` is the list, one line per open item",
            "`- [Title](kebab-name.md) (#123)`), nothing else",
            "Decisions waiting on the owner and what to pick up next come first",
            "then the rest, grouped by area and sorted by file name",
            "Each open item is `docs/backlog/<kebab-name>.md`",
            "the evidence in a line or two",
            "the options where it waits on a decision",
            "Plans are `docs/plan/NN-name.md`, numbered in build order and listed in `docs/plan/README.md`",
            "A new project starts with a backlog and a plan",
            "Only the backlog and open plans cite a plan's slice ids",
            "delete its entry in the same commit as the work",
            "in the new layout, its file and its line",
            "It holds open work only",
            "Name symbols and files, not line numbers: line numbers rot",
            "Delete, never annotate",
            "cut a partly done one down to what is left",
            "re-check its claims against the tree",
            "Prune as you go, without being asked",
            "Facts do not live in the backlog or a plan",
            "Each topic has one doc that owns it",
            "ideas considered and declined (with the reason)",
            "coverage gaps",
            "When no doc owns the topic yet, start `docs/<topic>.md` and list it",
            "Only conventions, commands and gotchas go to `AGENTS.md`",
            "it gets what a session must know before it works, while the topic doc gets the record",
            "Moving a doc or a section changes no wording",
        ] {
            assert_eq!(says(&prompt, rule), main, "{who}: {rule:?}");
        }
        assert!(
            !says(&prompt, "something considered and declined with the reason"),
            "{who}: declined ideas no longer go to the backlog"
        );
    }
}

/// `write.md` tells every writer not to create files on its own, so the
/// main agent's bookkeeping (plan files, topic docs) is named as an
/// exception there — and a write sub-agent, which gets the same Scope rule,
/// is told the exception is not its own.
#[test]
fn the_scope_rule_excepts_the_main_agents_plan_and_topic_docs() {
    for (who, prompt) in bookkeeping_prompts() {
        let writes = who.contains("write");
        for rule in [
            "The main agent's bookkeeping adds two more: a plan file in the project's layout and a topic doc (`docs/<topic>.md`)",
            "A sub-agent creates neither unless its task names it",
        ] {
            assert_eq!(says(&prompt, rule), writes, "{who}: {rule:?}");
        }
        assert_eq!(
            says(
                &prompt,
                "A missing item in a project with no layout is `docs/backlog/<kebab-name>.md`: title, date, what is open, what it would take, the evidence, the options"
            ),
            writes,
            "{who}: a writer knows the shape of a new backlog item"
        );
    }
}

/// Sub-agents run in parallel in one tree, so each appending to
/// `[Unreleased]` would collide. A sub-agent is therefore told NOT to touch the
/// changelog — it does not get the "log as you work" rule — and the main
/// agent records the entry when it integrates the sub-agent's work.
#[test]
fn a_subagent_does_not_touch_the_changelog() {
    let tools = ToolRegistry::with_defaults();
    let sub = render_system(&tools, true).unwrap();

    // The sub-agent is told to leave the changelog alone, and does NOT get
    // the main agent's log-as-you-work rule.
    assert!(
        says(&sub, "Do NOT edit the changelog"),
        "sub-agent is told to leave the changelog untouched"
    );
    assert!(
        !says(&sub, "Keep the changelog current as you work"),
        "sub-agent must not get the append-as-you-work rule (it would collide)"
    );

    // A delegating main agent (render directly with can_delegate — the
    // default registry has no `task`/`models` tools) is told to record the
    // entry itself at integration, and does NOT get the sub-agent's
    // don't-touch rule.
    let main = render_flags(true, true, false, Some(hrdr_tools::Shell::Bash), false);
    assert!(
        says(&main, "Record the changelog entries yourself, batched"),
        "the integrating agent adds the entries the sub-agents skipped"
    );
    assert!(
        says(&main, "Do NOT add an entry per merge"),
        "entries are batched after all merges, not written one per merge"
    );
    assert!(
        says(&main, "Keep the changelog current as you work"),
        "the main agent still logs its own direct changes as it works"
    );
    assert!(
        !says(&main, "Do NOT edit the changelog"),
        "the don't-touch rule is sub-agent-only"
    );
}

/// Every built-in template, prompt fragments and commands alike, read from
/// disk so a new file is covered without listing it here.
fn template_files() -> Vec<(String, String)> {
    fn walk(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|x| x == "md") {
                let rel = path
                    .strip_prefix(std::path::Path::new(env!("CARGO_MANIFEST_DIR")))
                    .unwrap()
                    .display()
                    .to_string()
                    .replace('\\', "/");
                out.push((rel, std::fs::read_to_string(&path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/templates"),
        &mut out,
    );
    out.sort();
    out
}

/// A template that names a backlog or plan path must say the project's own
/// layout or convention comes first, so a session reading only that template
/// does not invent a layout or convert one that exists.
#[test]
fn every_template_naming_a_backlog_or_plan_path_says_project_convention_first() {
    let path_markers = [
        "backlog.md",
        "backlog/",
        "docs/backlog",
        "docs/plan",
        "00-index",
        "-plan.md",
        "plan/",
    ];
    let mut matched = Vec::new();
    for (name, body) in template_files() {
        let flat = unwrapped(&body).to_ascii_lowercase();
        if path_markers.iter().any(|marker| flat.contains(marker)) {
            matched.push(name.clone());
            let own_first = flat.match_indices("project's own").any(|(idx, _)| {
                let tail: String = flat[idx..].chars().take(80).collect();
                tail.contains("layout") || tail.contains("convention")
            });
            assert!(
                own_first,
                "{name} names a backlog or plan path without saying the project's own layout comes first"
            );
        }
    }
    for must in [
        "base.md",
        "committing_main.md",
        "commands/work.md",
        "write.md",
    ] {
        assert!(
            matched.iter().any(|name| name.ends_with(must)),
            "the guard matched no {must}: {matched:?}"
        );
    }
}

/// The sentence containing `idx`, ending at a blank line, `; ` or `. ` so a
/// path's own dots do not split it.
fn sentence_around(flat: &str, idx: usize) -> &str {
    let before = &flat[..idx];
    let start = before
        .rfind('\n')
        .map(|i| i + 1)
        .unwrap_or(0)
        .max(before.rfind(". ").map(|i| i + 2).unwrap_or(0))
        .max(before.rfind("; ").map(|i| i + 2).unwrap_or(0));
    let after = &flat[idx..];
    let end = after
        .find('\n')
        .map(|i| idx + i)
        .unwrap_or(flat.len())
        .min(after.find(". ").map(|i| idx + i).unwrap_or(flat.len()))
        .min(after.find("; ").map(|i| idx + i).unwrap_or(flat.len()));
    &flat[start..end]
}

/// No template may send a session to create `backlog.md` at the repository
/// root or `docs/backlog.md`: either is an existing layout to follow as found,
/// and a missing layout uses `docs/backlog/README.md` with one file per item.
#[test]
fn no_template_names_the_root_backlog_as_the_place_to_create() {
    let creates = [
        "create", "creates", "write", "writes", "append", "appends", "add", "adds", "put", "puts",
        "record", "records", "store", "stores", "file", "files", "use", "uses", "start", "starts",
    ];
    let root_forms = [
        "at the root",
        "at the repo root",
        "at the repository root",
        "root file",
    ];
    let mut matched = Vec::new();
    for (name, body) in template_files() {
        let flat = unwrapped(&body).to_ascii_lowercase();
        for (target, noun) in [
            ("backlog.md", "root `backlog.md`"),
            ("docs/backlog.md", "`docs/backlog.md`"),
        ] {
            for (idx, _) in flat.match_indices(target) {
                if target == "backlog.md" && flat[..idx].ends_with('/') {
                    continue;
                }
                matched.push(name.clone());
                let sentence = sentence_around(&flat, idx);
                if sentence.contains("as found") {
                    continue;
                }
                let words: Vec<&str> = sentence
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|word| !word.is_empty())
                    .collect();
                assert!(
                    !creates.iter().any(|verb| words.contains(verb)),
                    "{name}: {noun} is named as a place to create: {sentence}"
                );
                assert!(
                    !root_forms.iter().any(|form| sentence.contains(form)),
                    "{name}: {noun} is named as a creation target: {sentence}"
                );
            }
        }
    }
    for must in ["base.md", "committing_main.md", "commands/work.md"] {
        assert!(
            matched.iter().any(|name| name.ends_with(must)),
            "the guard matched no {must}: {matched:?}"
        );
    }
}
