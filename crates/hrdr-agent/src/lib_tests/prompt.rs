use super::*;
use crate::prompt::says;

/// A new conversation starts from the `AGENTS.md` that is on disk *now*, and
/// says so when that differs from what was in the prompt.
///
/// A running conversation is not re-seeded with it. The agent that edited the
/// file has the change in its context already — telling it again would state the
/// project's rules twice in one context, from two different versions of the file.
/// Compaction and a `/cwd` switch are the exceptions — both rebuild like a fresh
/// session, so a change on disk takes effect at the next summary or directory
/// switch. Another session that wants the change starts a new conversation.
#[test]
fn a_new_conversation_picks_up_a_changed_agents_md() {
    let dir = tempfile::tempdir().unwrap();
    let docs = dir.path().join("AGENTS.md");
    std::fs::write(&docs, "always use ripgrep").unwrap();

    let mut agent = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    assert!(
        agent.project_docs().unwrap().contains("ripgrep"),
        "the launch prompt carries the file as it was"
    );
    assert!(
        !agent.project_docs_changed(),
        "nothing has changed at launch"
    );

    // The file changes on disk (an /init turn wrote it, or another process did).
    // The *running* conversation is untouched — nothing re-reads it.
    std::fs::write(&docs, "always use ripgrep\nand never touch vendor/").unwrap();
    assert!(
        !agent.project_docs().unwrap().contains("vendor"),
        "a running conversation is not re-seeded underneath itself"
    );

    // A new conversation reads what the project says now, and reports it.
    agent.clear();
    assert!(agent.project_docs().unwrap().contains("vendor"));
    assert!(
        agent.project_docs_changed(),
        "and the change is worth telling the user about"
    );

    // Clearing again with nothing changed says nothing.
    agent.clear();
    assert!(
        !agent.project_docs_changed(),
        "an unchanged file is not announced as reloaded"
    );
}

/// Resuming a session installs the saved conversation but **rebuilds** the
/// system prompt: the saved `messages[0]` is stale by construction (old date,
/// frozen memory index / `AGENTS.md`) and its bytes do not match the cache
/// split the client computed for the prompt this process built — the
/// Anthropic `cache_control` breakpoint would land mid-prefix and the stable
/// prefix would stop being reused.
#[test]
fn resuming_rebuilds_the_system_prompt_and_keeps_the_cache_split_in_step() {
    let dir = tempfile::tempdir().unwrap();
    let mut agent = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();

    // A session file written by an older binary, in a different cwd, on a
    // different day: a system prompt whose length has nothing to do with the
    // split this process computed.
    let mut thinking = ChatMessage::assistant("done".to_string());
    thinking.anthropic_thinking_blocks = vec![serde_json::json!({
        "type": "thinking",
        "thinking": "…",
        "signature": "sig-abc",
    })];
    let saved = vec![
        ChatMessage::system("SAVED PROMPT from a previous run".to_string()),
        ChatMessage::user("hello".to_string()),
        thinking,
    ];
    agent.set_messages(saved);
    let cwd = hrdr_tools::display_path(&agent.cwd(), agent.unix_style_paths());

    let system = agent.messages[0].content.clone().unwrap_or_default();
    assert_eq!(agent.messages[0].role, Role::System);
    assert_ne!(
        system, "SAVED PROMPT from a previous run",
        "a resume must not reinstall the saved prompt"
    );
    assert!(
        system.contains(&cwd),
        "the rebuilt prompt describes *this* process's environment: {system}"
    );

    // Everything after message 0 is the conversation, installed verbatim —
    // signed thinking blocks included (a pending tool_use resend needs them).
    assert_eq!(agent.messages.len(), 3);
    assert_eq!(agent.messages[1].role, Role::User);
    assert_eq!(agent.messages[1].content.as_deref(), Some("hello"));
    assert_eq!(agent.messages[2].role, Role::Assistant);
    assert_eq!(agent.messages[2].content.as_deref(), Some("done"));
    assert_eq!(
        agent.messages[2].anthropic_thinking_blocks[0]["signature"],
        "sig-abc"
    );

    // And the client's cache boundary describes the text that was installed:
    // the stable prefix stops right before the volatile environment block.
    let split = agent
        .client
        .system_cache_split()
        .expect("a rebuilt prompt always has an environment section");
    assert!(
        !system[..split].contains(&cwd),
        "the cached prefix must not carry the working directory"
    );
    assert!(
        system[split..].contains(&cwd),
        "…which belongs to the volatile tail"
    );

    // A resume is not `/new`: it never raises the "AGENTS.md reloaded" notice.
    assert!(!agent.project_docs_changed());
}

/// Relevance recall injects a matching memory's **body** into the
/// model-facing history on the OPENING turn only, while the transcript
/// (`Steered`) still shows just what the user typed. A mid-turn steer never
/// recalls.
#[tokio::test]
async fn opening_turn_recalls_matching_memory_body_into_model_history() {
    let dir = tempfile::tempdir().unwrap();
    let mem_dir = dir.path().join("mem-project");
    std::fs::create_dir_all(&mem_dir).unwrap();
    std::fs::write(
        mem_dir.join("deploy.md"),
        "---\nname: deploy\ndescription: how to deploy the widget service\ntype: project\n---\n\
             DEPLOY_MARKER: run ./deploy.sh --prod after tagging.\n",
    )
    .unwrap();

    let mut agent = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    agent.ctx.memory_project = Some(mem_dir);
    // The test replaces the derived project root, so drop the claimer that
    // would keep resolving the original one.
    agent.ctx.memory_project_claim = None;

    // Opening turn whose text matches the memory.
    let typed = "how do I deploy the widget service?";
    let mut events = Vec::new();
    agent
        .deliver_user_message(
            crate::Envelope::user(crate::Steer::plain(typed)),
            /*opening*/ true,
            &mut |e| events.push(e),
        )
        .await
        .unwrap();

    // The model-facing history carries the recalled body.
    let content = agent.messages().last().unwrap().content.clone().unwrap();
    assert!(
        content.contains("DEPLOY_MARKER: run ./deploy.sh --prod after tagging."),
        "opening turn must inject the recalled body: {content}"
    );
    assert!(content.contains("[relevant memory]"), "{content}");

    // The transcript/display shows only what the user typed.
    let steered: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Steered(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(steered, vec![typed]);
    assert!(!steered.iter().any(|s| s.contains("DEPLOY_MARKER")));

    // A mid-turn steer with the SAME matching text does not recall.
    agent
        .deliver_user_message(
            crate::Envelope::user(crate::Steer::plain(typed)),
            /*opening*/ false,
            &mut |_| {},
        )
        .await
        .unwrap();
    let steer_content = agent.messages().last().unwrap().content.clone().unwrap();
    assert!(
        !steer_content.contains("[relevant memory]"),
        "a mid-turn steer must not recall: {steer_content}"
    );
    assert!(!steer_content.contains("DEPLOY_MARKER"), "{steer_content}");
}

/// The delegation guidance reaches an agent that can actually delegate.
///
/// `task` and `models` are registered by `Agent::new`, so this is the only
/// place the `can_delegate` gate can be checked as the user sees it. The
/// negative — a sub-agent, with neither tool, getting none of it — is
/// `prompt::tests::assembly::an_agent_without_task_is_not_told_how_to_delegate`.
#[test]
fn the_delegation_guidance_reaches_an_agent_that_can_delegate() {
    let agent = Agent::new(AgentConfig::default()).unwrap();
    let system = agent
        .messages()
        .first()
        .map(|m| m.content.clone().unwrap_or_default())
        .unwrap_or_default();
    assert!(
        system.contains("Delegating to a model the user named:"),
        "an agent with `task` + `models` is told how to honour a named model"
    );
    assert!(
        system.contains("`models` drill-down"),
        "resolve through the tool, don't guess"
    );
    assert!(system.contains("never guess an id"));
    assert!(
        system.contains("end your turn"),
        "delegated work must end the parent's turn"
    );
    assert!(
        system.contains("current: true"),
        "and stay on the provider the rows flag as ours"
    );
    // The COUPLED id is what gets handed to `task` — one string, one identity.
    assert!(
        system.contains("`provider://model`"),
        "the row's id is the whole identity: {system}"
    );
    assert!(
        crate::prompt::says(&system, "`agent`'s single `model` argument"),
        "one model argument, not a provider/model pair: {system}"
    );
}

/// The `task` schema has NO `provider` property — only `description`, `prompt`,
/// `model`, `background`, `agent`. A prompt that tells the model to pass one
/// therefore teaches it to emit an IGNORED argument beside a BARE model id,
/// which resolves as `ModelSpec::ModelOnly` on the parent's provider: the
/// cross-provider delegation silently runs on the wrong endpoint. The two must
/// be pinned together, or the prompt drifts back.
#[test]
fn the_prompt_never_tells_the_model_to_pass_a_provider_to_task() {
    let agent = Agent::new(AgentConfig::default()).unwrap();
    let system = agent
        .messages()
        .first()
        .map(|m| m.content.clone().unwrap_or_default())
        .unwrap_or_default();
    assert!(
        system.contains("Delegating to a model the user named:"),
        "the guidance is present at all"
    );
    for forbidden in [
        "pass both `provider` and `model`",
        "and `provider`",
        "`provider` and `model` to `agent`",
    ] {
        assert!(
            !system.contains(forbidden),
            "the prompt still names a `provider` argument to `agent`: {forbidden}"
        );
    }
    // …and the schema really has none, so there is nothing for it to name.
    let defs = agent.tools.defs();
    let task = defs
        .iter()
        .find(|d| d.function.name == "agent")
        .expect("the `agent` tool is registered");
    let props = task.function.parameters["properties"]
        .as_object()
        .expect("properties");
    assert!(
        !props.contains_key("provider"),
        "`agent` has no `provider` argument: {:?}",
        props.keys().collect::<Vec<_>>()
    );
    assert!(props.contains_key("model"));
}

/// An `AGENTS.md` too large to load reaches the *user*, not just the record.
///
/// `gather_agent_docs` decides; `Agent::new` is where that decision has to
/// become visible, and it uses the channel already built for exactly this kind
/// of thing (the model pre-flight): queued, not printed, because stderr is
/// invisible under the TUI. Without this wiring the file is on disk, hrdr saw
/// it, and the agent answers as though the project had no instructions.
#[test]
fn an_oversized_agents_md_queues_a_notice_at_construction() {
    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("AGENTS.md");
    std::fs::write(&big, format!("Use tabs.\n{}", "x".repeat(140 * 1024))).unwrap();

    let mut agent = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    let notices = agent.take_pending_notices();
    assert!(
        notices.iter().any(|n| n
            .contains(&hrdr_tools::display_path(&big, agent.unix_style_paths()))
            && n.contains("per-file cap")),
        "the skipped AGENTS.md must be named on the notice channel: {notices:?}"
    );
    // And it is not in the prompt — the notice is the only way to learn that.
    assert!(
        !agent.messages[0]
            .content
            .as_deref()
            .unwrap_or_default()
            .contains("Use tabs."),
        "the over-cap file must not have been loaded"
    );
}

/// Write a project command and skill that both shadow the built-in `commit`
/// under `root`, returning the two files' paths.
fn write_shadowing_entries(root: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let command = root.join(".hrdr/commands/commit.md");
    std::fs::create_dir_all(command.parent().unwrap()).unwrap();
    std::fs::write(&command, "project commit must not win").unwrap();
    let skill_dir = root.join(".hrdr/skills/commit");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let skill_file = skill_dir.join("SKILL.md");
    std::fs::write(
        &skill_file,
        "---\nname: commit\ndescription: project commit skill\n---\nProject procedure.",
    )
    .unwrap();
    (command, skill_file)
}

/// A project command or skill that shadows a built-in is refused on the notice
/// channel at construction — naming the file — and neither reaches the agent:
/// the built-in `:commit` remains what the prompt and `command` tool serve.
#[test]
fn a_project_entry_shadowing_a_builtin_queues_a_notice_at_construction() {
    let dir = tempfile::tempdir().unwrap();
    let (command, skill_file) = write_shadowing_entries(dir.path());
    // Commands are discovered under the raw cwd, while skills are discovered
    // under the canonical one, so on Windows the skill notice names the
    // resolved (`\\?\`) path while the command notice keeps the raw alias.
    let resolved_skill = hrdr_tools::canonicalize_nearest(&skill_file);

    let mut agent = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    let style = agent.unix_style_paths();
    let notices = agent.take_pending_notices();
    let command_shown = hrdr_tools::display_path(&command, style);
    let skill_shown = hrdr_tools::display_path(&resolved_skill, style);
    for shown in [&command_shown, &skill_shown] {
        assert!(
            notices
                .iter()
                .any(|n| n.contains(shown) && n.contains("built-in")),
            "{shown} must be named on the notice channel: {notices:?}"
        );
    }
    let commands = agent.commands_snapshot();
    let commit = commands.iter().find(|c| c.name == "commit").unwrap();
    assert_eq!(commit.source, "built-in");
    assert!(!commit.body.contains("project commit must not win"));
    assert!(
        !agent.skills_snapshot().iter().any(|s| s.name == "commit"),
        "the refusing skill bundle does not reach the agent"
    );
    // Re-gathering the same project does not repeat the notices.
    agent.refresh_system();
    assert!(
        agent.take_pending_notices().is_empty(),
        "the refusal is announced once per conversation"
    );
    // Moving away forgets the old folder's refusal notices, and returning
    // announces them again — the same lifecycle as a skipped `AGENTS.md`.
    let other = tempfile::tempdir().unwrap();
    agent.set_cwd(other.path().to_path_buf());
    let away = agent.take_pending_notices();
    assert!(
        away.iter()
            .all(|n| !n.contains(&command_shown) && !n.contains(&skill_shown)),
        "no stale notice about the folder left: {away:?}"
    );
    agent.set_cwd(dir.path().to_path_buf());
    let back = agent.take_pending_notices();
    for shown in [&command_shown, &skill_shown] {
        assert_eq!(
            back.iter().filter(|n| n.contains(shown)).count(),
            1,
            "returning announces {shown} once: {back:?}"
        );
    }
}

/// A cwd spelled through a symlink resolves to a different canonical path. The
/// constructor and `refresh_system` must discover skills under the same resolved
/// root, or the refusal notice recorded at construction never matches refresh's
/// and is re-announced on the first refresh.
#[test]
fn a_shadowing_entry_behind_a_symlinked_cwd_is_announced_once() {
    let work = tempfile::tempdir().unwrap();
    let real = work.path().join("real");
    let link = work.path().join("link");
    let _ = write_shadowing_entries(&real);
    if !hrdr_test_support::symlink_or_skip(&real, &link) {
        return;
    }
    let resolved = hrdr_tools::canonicalize_nearest(&real);
    assert_ne!(
        resolved, link,
        "the link must resolve to a differently spelled path or the test proves nothing"
    );

    let mut agent = Agent::new(AgentConfig {
        cwd: link.clone(),
        ..Default::default()
    })
    .unwrap();
    let style = agent.unix_style_paths();
    let command_shown = hrdr_tools::display_path(&link.join(".hrdr/commands/commit.md"), style);
    let skill_shown =
        hrdr_tools::display_path(&resolved.join(".hrdr/skills/commit/SKILL.md"), style);
    let notices = agent.take_pending_notices();
    agent.refresh_system();
    assert!(
        agent.take_pending_notices().is_empty(),
        "the first refresh must not re-announce the refusals"
    );
    for shown in [&command_shown, &skill_shown] {
        assert!(
            notices
                .iter()
                .any(|n| n.contains(shown) && n.contains("built-in")),
            "{shown} must be named on the notice channel: {notices:?}"
        );
    }
    // Moving away forgets them, and returning announces each once.
    let other = tempfile::tempdir().unwrap();
    agent.set_cwd(other.path().to_path_buf());
    let away = agent.take_pending_notices();
    assert!(
        away.iter()
            .all(|n| !n.contains(&command_shown) && !n.contains(&skill_shown)),
        "no stale notice about the folder left: {away:?}"
    );
    agent.set_cwd(link.clone());
    let back = agent.take_pending_notices();
    for shown in [&command_shown, &skill_shown] {
        assert_eq!(
            back.iter().filter(|n| n.contains(shown)).count(),
            1,
            "returning announces {shown} once: {back:?}"
        );
    }
}

/// Writing `size` bytes of `AGENTS.md` under `dir`.
fn write_agents_md(dir: &std::path::Path, size: usize) {
    std::fs::write(dir.join("AGENTS.md"), "x".repeat(size)).unwrap();
}

/// A `/new` or `/clear` — even before the first turn has drained the queue —
/// starts a fresh conversation that has not seen the skipped-doc notice, so it
/// announces once; the same conversation's re-gather does not.
#[test]
fn clear_starts_the_announced_notices_empty() {
    let dir = tempfile::tempdir().unwrap();
    write_agents_md(dir.path(), 140 * 1024);
    let mut agent = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        agent
            .pending_notices
            .iter()
            .filter(|n| n.contains("AGENTS.md"))
            .count(),
        1,
        "the skipped doc is announced at construction: {:?}",
        agent.pending_notices
    );
    // Do not drain the queue first: the construction notice is still queued.
    agent.clear();
    let pending = agent.take_pending_notices();
    assert_eq!(
        pending.iter().filter(|n| n.contains("AGENTS.md")).count(),
        1,
        "a cleared conversation announces its skipped doc once: {pending:?}"
    );
    agent.refresh_system();
    assert!(
        agent
            .take_pending_notices()
            .iter()
            .all(|n| !n.contains("AGENTS.md")),
        "a re-gather of the same conversation does not repeat it"
    );
}

/// Moving to another folder forgets the skipped-doc notices of the old one —
/// including any still queued — so returning to it announces them again
/// (A, B, A) and no stale line about the folder left is shown.
#[test]
fn moving_projects_forgets_the_old_skipped_doc_notices() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("a");
    let b = root.path().join("b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    write_agents_md(&a, 140 * 1024);
    write_agents_md(&b, 141 * 1024);
    let mut agent = Agent::new(AgentConfig {
        cwd: a.clone(),
        ..Default::default()
    })
    .unwrap();
    let style = agent.unix_style_paths();
    let a_path = hrdr_tools::display_path(&a.join("AGENTS.md"), style);
    let b_path = hrdr_tools::display_path(&b.join("AGENTS.md"), style);
    assert_eq!(
        agent
            .pending_notices
            .iter()
            .filter(|n| n.contains("AGENTS.md"))
            .count(),
        1,
        "A's skipped doc is announced at construction"
    );
    // Move without draining: A's queued notice leaves with the folder.
    agent.set_cwd(b.clone());
    assert!(
        agent.pending_notices.iter().all(|n| !n.contains(&a_path)),
        "no stale notice about the folder left: {:?}",
        agent.pending_notices
    );
    assert_eq!(
        agent
            .pending_notices
            .iter()
            .filter(|n| n.contains(&b_path))
            .count(),
        1,
        "B's skipped doc is announced: {:?}",
        agent.pending_notices
    );
    // And back to A without draining B's: only A's notice remains.
    agent.set_cwd(a.clone());
    let back = agent.take_pending_notices();
    let notices: Vec<&String> = back.iter().filter(|n| n.contains("AGENTS.md")).collect();
    assert_eq!(
        notices.len(),
        1,
        "returning to A announces its skipped doc once: {back:?}"
    );
    assert!(
        notices[0].contains(&a_path),
        "the notice names A's file: {:?}",
        notices[0]
    );
    assert!(
        back.iter().all(|n| !n.contains(&b_path)),
        "none for the folder left: {back:?}"
    );
}

/// A skipped doc that is fixed is forgotten — and its queued notice dropped —
/// so breaking it again with no turn in between announces it once.
#[test]
fn a_doc_no_longer_skipped_is_announced_again_when_broken() {
    let dir = tempfile::tempdir().unwrap();
    write_agents_md(dir.path(), 140 * 1024);
    let mut agent = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        agent
            .pending_notices
            .iter()
            .filter(|n| n.contains("AGENTS.md"))
            .count(),
        1
    );
    write_agents_md(dir.path(), 16);
    agent.refresh_system();
    assert!(
        agent
            .pending_notices
            .iter()
            .all(|n| !n.contains("AGENTS.md")),
        "a fixed file is skipped no longer, so its stale notice is gone: {:?}",
        agent.pending_notices
    );
    write_agents_md(dir.path(), 140 * 1024);
    agent.refresh_system();
    let again = agent.take_pending_notices();
    assert_eq!(
        again.iter().filter(|n| n.contains("AGENTS.md")).count(),
        1,
        "a file broken again is announced once: {again:?}"
    );
}

/// Explicit `memory_roots` override the cwd-derived scope — a delegated
/// sub-agent inherits the parent's roots, so it shares the repo's project
/// memory instead of keying the project scope by its own cwd.
#[test]
fn explicit_memory_roots_override_cwd_derivation() {
    let proj = std::path::PathBuf::from("/parent/repo/.mem/project");
    let glob = std::path::PathBuf::from("/parent/repo/.mem/global");
    let cfg = AgentConfig {
        memory: true,
        memory_roots: Some((proj.clone(), glob.clone())),
        cwd: std::path::PathBuf::from("/parent/repo/crates/foo"),
        ..Default::default()
    };
    let agent = Agent::new(cfg).unwrap();
    // The project scope is the inherited root, NOT projects/<cwd-slug>.
    assert_eq!(agent.ctx.memory_project.as_deref(), Some(proj.as_path()));
    assert_eq!(agent.ctx.memory_global.as_deref(), Some(glob.as_path()));
}

/// A delegated sub-agent inherits the parent's project root and marker, so a
/// `memory_write` in the child claims the parent's folder with the parent's
/// cwd instead of leaving it unclaimed.
#[tokio::test]
async fn an_inherited_memory_marker_claims_the_parents_folder_on_write() {
    use hrdr_tools::Tool as _;
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("project");
    let glob = dir.path().join("global");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&glob).unwrap();
    let agent = Agent::new(AgentConfig {
        memory: true,
        memory_roots: Some((proj.clone(), glob)),
        memory_project_marker: Some("/parent/repo".to_string()),
        cwd: dir.path().join("crates/foo"),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        agent.ctx.memory_project_marker.as_deref(),
        Some("/parent/repo")
    );
    hrdr_tools::MemoryWriteTool
        .execute(
            serde_json::json!({"name": "shared", "description": "d", "body": "b"}),
            &agent.ctx,
        )
        .await
        .unwrap();
    assert!(proj.join("shared.md").is_file());
    assert_eq!(
        std::fs::read_to_string(proj.join(hrdr_tools::CWD_MARKER_FILE)).unwrap(),
        "/parent/repo"
    );
}

/// Recall and in-place prompt refresh resolve the project memory folder through
/// the context's claimer: when a colliding cwd claimed the plain folder after
/// the session started, both read this cwd's hash-suffixed sibling, not the
/// other cwd's memories.
#[tokio::test]
async fn recall_and_prompt_refresh_follow_the_claim_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("memory");
    let projects = base.join("projects");
    let cwd = "/home/me/proj";
    let other = "/home/me-proj";
    let plain = projects.join("-home-me-proj");
    let hashed = plain.with_file_name(format!(
        "-home-me-proj-{}",
        &hrdr_llm::sha256_hex(cwd.as_bytes())[..16]
    ));
    std::fs::create_dir_all(&plain).unwrap();
    std::fs::write(
        plain.join("theirs.md"),
        "---\nname: theirs\ndescription: other cwd memory\ntype: project\n---\n\nTHEIRS_BODY_MARKER\n",
    )
    .unwrap();
    std::fs::create_dir_all(&hashed).unwrap();
    std::fs::write(
        hashed.join("mine.md"),
        "---\nname: mine\ndescription: hashed widget memory\ntype: project\n---\n\nMINE_BODY_MARKER\n",
    )
    .unwrap();

    let mut agent = Agent::new(AgentConfig {
        cwd: std::path::PathBuf::from(cwd),
        memory_dir: Some(base.clone()),
        memory: true,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(agent.ctx.memory_project.as_deref(), Some(plain.as_path()));
    let claimed = crate::claim_project_dir_with(&projects, other, cfg!(windows)).unwrap();
    assert_eq!(claimed.path, plain);

    agent.messages = Arc::new(vec![ChatMessage::system("stale prompt".to_string())]);
    agent.refresh_system_prompt_in_place();
    let prompt = agent.messages[0].content.as_deref().unwrap_or_default();
    assert!(prompt.contains("hashed widget memory"), "{prompt}");
    assert!(!prompt.contains("other cwd memory"), "{prompt}");

    let mut events = Vec::new();
    agent
        .deliver_user_message(
            crate::Envelope::user(crate::Steer::plain("how do I use the hashed widget")),
            /*opening*/ true,
            &mut |e| events.push(e),
        )
        .await
        .unwrap();
    let content = agent.messages().last().unwrap().content.clone().unwrap();
    assert!(content.contains("MINE_BODY_MARKER"), "{content}");
    assert!(!content.contains("THEIRS_BODY_MARKER"), "{content}");
}

/// Compaction rebuilds the system prompt so a note saved *this* session is in
/// the index afterwards. Without this the note is on disk, absent from the
/// index, and gone from the history compaction just summarized away — saved
/// and then invisible.
#[test]
fn compaction_refreshes_the_memory_index() {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("project");
    let glob = dir.path().join("global");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&glob).unwrap();

    let mut agent = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        // Pin the store: `memory` defaults to on, and `Agent::new` gathers it,
        // so without this the construction path resolves the default memory
        // directory instead of this tempdir.
        memory_dir: Some(dir.path().join("memory")),
        ..Default::default()
    })
    .unwrap();
    agent.memory_enabled = true;
    agent.ctx.memory_project = Some(proj.clone());
    agent.ctx.memory_project_claim = None;
    agent.ctx.memory_global = Some(glob.clone());
    agent.messages = Arc::new(vec![ChatMessage::system("stale prompt".to_string())]);

    // A note saved mid-session, the way `memory_write` writes one.
    std::fs::write(
        proj.join("MEMORY.md"),
        "- [Pin](pin.md) — this project pins hjkl 0.33.6\n",
    )
    .unwrap();

    agent.refresh_system_prompt_in_place();
    assert!(
        agent.messages[0]
            .content
            .as_deref()
            .unwrap_or_default()
            .contains("hjkl 0.33.6"),
        "the refreshed prompt must carry the note saved this session: {}",
        agent.messages[0].content.as_deref().unwrap_or_default()
    );
}

/// The index a session is handed is derived from the memory files at load, so
/// a `MEMORY.md` that drifted from them cannot reach the prompt, and the file
/// on disk is brought back in step. A store with no memory files beside its
/// index is still read as written — see `compaction_refreshes_the_memory_index`.
#[test]
fn the_prompt_index_is_derived_from_the_memory_files() {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("project");
    let glob = dir.path().join("global");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&glob).unwrap();

    let mut agent = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        // The construction path gathers memory too: keep it inside this
        // tempdir rather than resolving the default memory directory.
        memory_dir: Some(dir.path().join("memory")),
        ..Default::default()
    })
    .unwrap();
    agent.memory_enabled = true;
    agent.ctx.memory_project = Some(proj.clone());
    agent.ctx.memory_project_claim = None;
    agent.ctx.memory_global = Some(glob.clone());
    agent.messages = Arc::new(vec![ChatMessage::system("stale prompt".to_string())]);

    // A memory the index never listed, and an index line whose file is gone.
    std::fs::write(
        proj.join("tabs.md"),
        "---\nname: tabs\ndescription: this project pins hjkl 0.33.6\ntype: project\n---\n\nbody\n",
    )
    .unwrap();
    std::fs::write(
        proj.join("MEMORY.md"),
        "# Memory\n\n## project\n\n- [gone](gone.md) — a memory deleted long ago\n",
    )
    .unwrap();

    agent.refresh_system_prompt_in_place();
    let prompt = agent.messages[0].content.as_deref().unwrap_or_default();
    assert!(
        prompt.contains("- [tabs](tabs.md) — this project pins hjkl 0.33.6"),
        "the prompt must carry the pointer derived from the file: {prompt}"
    );
    assert!(!prompt.contains("gone.md"), "a dead pointer: {prompt}");

    let on_disk = std::fs::read_to_string(proj.join("MEMORY.md")).unwrap();
    assert!(
        on_disk.contains("- [tabs](tabs.md) — this project pins hjkl 0.33.6"),
        "the index file must be brought back in step: {on_disk}"
    );
    assert!(!on_disk.contains("gone.md"), "{on_disk}");
}

#[test]
fn generated_prompt_paths_follow_live_style_without_rewriting_bodies() {
    let dir = tempfile::tempdir().unwrap();
    let body = r"Keep C:\raw/mixed\body unchanged.";
    for memory in [false, true] {
        std::fs::write(dir.path().join("AGENTS.md"), body).unwrap();
        let memory_base = dir.path().join("memory");
        let roots = super::memory_dirs(dir.path(), Some(&memory_base)).unwrap();
        let (project, global) = (roots.project, roots.global);
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        for root in [&project, &global] {
            std::fs::write(root.join("MEMORY.md"), body).unwrap();
        }
        let mut agent = Agent::new(AgentConfig {
            cwd: dir.path().to_path_buf(),
            memory,
            memory_dir: Some(memory_base),
            unix_style_paths: false,
            sandbox: hrdr_tools::SandboxMode::Write,
            ..Default::default()
        })
        .unwrap();
        let raw_cwd = agent.ctx.cwd.clone();
        let raw_roots = agent.ctx.sandbox.writable_roots.clone();
        let history = ChatMessage::user(body.to_string());
        Arc::make_mut(&mut agent.messages).push(history.clone());
        std::fs::write(dir.path().join("AGENTS.md"), "NOT RELOADED BY STYLE SETTER").unwrap();
        for style in [false, true, false] {
            agent.set_unix_style_paths(style);
            let prompt = agent.messages[0].content.as_deref().unwrap();
            assert!(prompt.contains(&format!(
                "- Working directory: {}",
                hrdr_tools::display_path(&raw_cwd, style)
            )));
            assert!(prompt.contains(body));
            assert!(!prompt.contains("NOT RELOADED BY STYLE SETTER"));
            assert!(!agent.ctx.sandbox.project_writable_roots().is_empty());
            for root in agent.ctx.sandbox.project_writable_roots() {
                assert!(
                    prompt
                        .lines()
                        .any(|line| line == format!("- {}", hrdr_tools::display_path(root, style)))
                );
            }
            for root in [&project, &global] {
                let heading = format!(
                    "## {}\n\n{body}",
                    hrdr_tools::display_path(&root.join("MEMORY.md"), style)
                );
                assert_eq!(prompt.contains(&heading), memory);
            }
            assert_eq!(agent.messages[1].content, history.content);
            assert_eq!(agent.messages[1].role, history.role);
            assert_eq!(agent.ctx.cwd, raw_cwd);
            assert_eq!(agent.ctx.sandbox.writable_roots, raw_roots);
        }
    }
}

#[test]
fn clear_rereads_agents_md() {
    let dir = tempfile::tempdir().unwrap();
    let agents_md = dir.path().join("AGENTS.md");
    std::fs::write(&agents_md, "ORIGINAL_MARKER").unwrap();

    let cfg = AgentConfig {
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    };
    let mut agent = Agent::new(cfg).unwrap();
    assert!(system_prompt(&agent).contains("ORIGINAL_MARKER"));

    // An updated AGENTS.md must be reflected after /clear (the bug: the old
    // system prompt was kept, so stale instructions lingered forever).
    std::fs::write(&agents_md, "UPDATED_MARKER").unwrap();
    agent.clear();
    let sys = system_prompt(&agent);
    assert!(sys.contains("UPDATED_MARKER"));
    assert!(!sys.contains("ORIGINAL_MARKER"));

    // Removing AGENTS.md drops it entirely on the next /clear.
    std::fs::remove_file(&agents_md).unwrap();
    agent.clear();
    assert!(!system_prompt(&agent).contains("UPDATED_MARKER"));
}

/// Every agent kind gets the `AGENTS.md` sentence it can act on, in its
/// assembled system prompt: a main agent with `edit` or `replace` edits the
/// file, a read-only, jailed or write-only main agent reports to the user, and
/// a sub-agent reports to its parent once.
#[test]
fn the_agents_md_rule_matches_what_each_agent_can_do() {
    let dir = tempfile::tempdir().unwrap();
    let config = || AgentConfig {
        cwd: dir.path().to_path_buf(),
        ..Default::default()
    };
    let edit_rule = "add it to the file the project's `AGENTS.md` or docs index names";
    let report_user =
        "report it to the user, who can add it to `AGENTS.md` or the file its docs index names.";
    let report_parent = "Do not edit `AGENTS.md` unless your task tells you to edit it";

    let default = Agent::new(config()).unwrap();
    let p = system_prompt(&default);
    assert!(says(&p, edit_rule), "default main agent: {p}");
    assert!(!says(&p, report_user), "default main agent: {p}");
    assert!(!says(&p, report_parent), "default main agent: {p}");

    let read_only = Agent::new(AgentConfig {
        read_only: true,
        ..config()
    })
    .unwrap();
    let p = system_prompt(&read_only);
    assert!(says(&p, report_user), "read-only main agent: {p}");
    assert!(!says(&p, edit_rule), "read-only main agent: {p}");
    assert!(!says(&p, report_parent), "read-only main agent: {p}");

    let jailed = Agent::new(AgentConfig {
        read_only: true,
        sandbox: hrdr_tools::SandboxMode::Jail,
        ..config()
    })
    .unwrap();
    let p = system_prompt(&jailed);
    assert!(says(&p, report_user), "jailed main agent: {p}");
    assert!(!says(&p, edit_rule), "jailed main agent: {p}");
    assert!(!says(&p, report_parent), "jailed main agent: {p}");

    // `write` refuses an existing file, so an agent holding only `write`
    // cannot edit `AGENTS.md` and reports instead; `replace` edits it.
    let write_only = Agent::new(AgentConfig {
        allowed_tools: Some(vec!["write".to_string()]),
        ..config()
    })
    .unwrap();
    let p = system_prompt(&write_only);
    assert!(says(&p, report_user), "write-only main agent: {p}");
    assert!(!says(&p, edit_rule), "write-only main agent: {p}");
    assert!(!says(&p, report_parent), "write-only main agent: {p}");

    let replace_only = Agent::new(AgentConfig {
        allowed_tools: Some(vec!["replace".to_string()]),
        ..config()
    })
    .unwrap();
    let p = system_prompt(&replace_only);
    assert!(says(&p, edit_rule), "replace-only main agent: {p}");
    assert!(!says(&p, report_user), "replace-only main agent: {p}");
    assert!(!says(&p, report_parent), "replace-only main agent: {p}");

    // `--agent` profiles: `coder` edits, read-only `explorer` reports, and the
    // jailed `prisoner` reports.
    fn profile(name: &str) -> crate::SubagentProfile {
        crate::builtin_subagent_profiles()
            .into_iter()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("no built-in profile {name}"))
    }
    for (name, edits) in [("coder", true), ("explorer", false), ("prisoner", false)] {
        let cfg = crate::config_for_agent_profile(&config(), &profile(name)).unwrap();
        let agent = Agent::new(cfg).unwrap();
        let p = system_prompt(&agent);
        assert_eq!(says(&p, edit_rule), edits, "--agent {name}: {p}");
        assert_eq!(says(&p, report_user), !edits, "--agent {name}: {p}");
        assert!(!says(&p, report_parent), "--agent {name}: {p}");
    }

    for (label, read_only) in [("write sub-agent", false), ("read-only sub-agent", true)] {
        let sub = Agent::new(AgentConfig {
            delegated: true,
            read_only,
            ..config()
        })
        .unwrap();
        let p = system_prompt(&sub);
        assert!(says(&p, report_parent), "{label}: {p}");
        assert_eq!(
            p.matches("Do not edit `AGENTS.md`").count(),
            1,
            "{label}: report rule appears once: {p}"
        );
        assert!(!says(&p, edit_rule), "{label}: {p}");
        assert!(!says(&p, report_user), "{label}: {p}");
    }
}

/// The assembled system prompt carries the memory-save section exactly when
/// the agent holds `memory_write`.
#[test]
fn the_assembled_prompt_carries_the_memory_section_when_memory_write_is_there() {
    let dir = tempfile::tempdir().unwrap();
    let memory_dir = dir.path().join("memory");
    let with = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        memory: true,
        memory_dir: Some(memory_dir.clone()),
        ..Default::default()
    })
    .unwrap();
    let p = system_prompt(&with);
    assert!(
        with.tools().iter().any(|(name, _)| name == "memory_write"),
        "memory_write is registered"
    );
    assert!(says(&p, "Saving memory:"), "{p}");
    assert!(says(&p, "One question decides: would a new session"), "{p}");

    // A read-only agent holds `memory_view`/`memory_search` only, so the
    // memory-save section is absent even with memory enabled.
    let without = Agent::new(AgentConfig {
        cwd: dir.path().to_path_buf(),
        memory: true,
        read_only: true,
        memory_dir: Some(memory_dir),
        ..Default::default()
    })
    .unwrap();
    assert!(
        !without
            .tools()
            .iter()
            .any(|(name, _)| name == "memory_write"),
        "a read-only agent holds no memory_write"
    );
    assert!(
        !says(&system_prompt(&without), "Saving memory:"),
        "no memory_write, no memory-save section"
    );
}
