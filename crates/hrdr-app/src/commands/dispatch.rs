use std::path::Path;

use super::conversation::export_conversation;
use super::helpers::{
    RESUME_BUSY_MSG,
    busy_generic,
    busy_guard,
};
use super::host::CommandHost;
use super::model::endpoint_health_warning;
use super::types::ExpandMode;

/// The agent on screen, or a refusal when there is none behind the pane.
///
/// Every command that acts on a conversation goes through this. The agent the
/// user is looking at is the only one such a command may act on, and a pane
/// showing a run **restored** from a saved session has none
/// ([`CommandHost::agent`]) — substituting the session's own would act on a
/// different conversation, so the command refuses and says why.
fn screen_agent(host: &mut dyn CommandHost) -> Option<hrdr_agent::AgentHandle> {
    let agent = host.agent();
    if agent.is_none() {
        let notice = host.no_agent_notice();
        host.error(notice);
    }
    agent
}

/// Handle a `/…` command, independent of renderer. Returns `true` if it was a
/// recognized command (and thus shouldn't be sent to the model). Unknown input
/// returns `false` so the caller can pass it to the model or handle it locally.
pub fn dispatch(host: &mut dyn CommandHost, input: &str) -> bool {
    let Some(rest) = input.strip_prefix('/') else {
        return false;
    };
    let mut parts = rest.splitn(2, char::is_whitespace);
    // The command NAME is canonicalized (aliases resolved, case folded); the
    // argument is not touched — a path, a session name and a model id all carry
    // their own case.
    let cmd = crate::resolve_alias(parts.next().unwrap_or(""));
    let arg = parts.next().unwrap_or("").trim().to_string();
    // An arm runs only under a name the registry has, so that what runs and what
    // completion takes for a finished command cannot drift apart. Another name for
    // a command goes into `resolve_alias`.
    if !crate::is_known_command(&cmd) {
        return false;
    }
    match cmd.as_str() {
        "help" => {
            // A frontend's own keybinding tips lead, so the keys are the first
            // thing on the page and the command list follows them.
            let mut s = String::new();
            if let Some(tips) = host.help_tips() {
                s.push_str(&tips);
                s.push_str("\n\n");
            }
            s.push_str(&crate::help_body_for(|name| host.supports_command(name)));
            host.popup(s);
        }
        // `/new`, `/clear`, `/reset` — optionally naming the fresh session, so it
        // saves under that name instead of the auto-derived one (the working
        // directory's basename by default, the first user turn under `msg`).
        "new" => {
            host.clear_conversation();
            if arg.is_empty() {
                host.info("conversation cleared".to_string());
            } else {
                host.set_session_label(arg.clone());
                host.info(format!("new session '{arg}'"));
            }
        }
        "model" => {
            // Always the interactive picker (a frontend that supports it; the
            // default lists models as text). Switching provider + model by
            // name still works via the picker's fuzzy filter.
            host.begin_model_selector();
        }
        "tools" => {
            let Some(agent) = screen_agent(host) else {
                return true;
            };
            host.spawn_popup(Box::pin(async move {
                let tools = agent.lock().await.tools();
                let mut msg = format!("{} tools:", tools.len());
                for (name, desc) in tools {
                    msg.push_str(&format!("\n  {name:<12}{desc}"));
                }
                msg
            }));
        }
        "prompt" => {
            let Some(agent) = screen_agent(host) else {
                return true;
            };
            host.spawn_popup(Box::pin(async move {
                match agent.lock().await.system_prompt() {
                    Some(p) => format!("system prompt ({} chars):\n{p}", p.chars().count()),
                    None => "no system prompt is set".to_string(),
                }
            }));
        }
        "guardrails" => {
            let Some(agent) = screen_agent(host) else {
                return true;
            };
            host.spawn_popup(Box::pin(async move {
                let specs = agent.lock().await.guardrail_specs();
                let mut msg = format!(
                    "{} guardrails (blocked shell commands; add more via [[guardrails]] in config):",
                    specs.len()
                );
                for (pattern, message) in specs {
                    msg.push_str(&format!("\n  {pattern}\n    → {message}"));
                }
                msg
            }));
        }
        "status" => {
            let Some(agent) = screen_agent(host) else {
                return true;
            };
            let model = host.model();
            let base_url = hrdr_agent::display_endpoint(&host.base_url());
            let unix_style_paths = host.unix_style_paths();
            let session = match (host.session_id(), host.session_label()) {
                (Some(id), Some(name)) => format!("{id}  (name: {name})"),
                (Some(id), None) => id,
                (None, _) => "(unsaved — send a message to start one)".to_string(),
            };
            let ctx = match (host.context_usage(), host.context_window()) {
                (Some((p, _)), Some(w)) => format!("{p} / {w}"),
                (Some((p, _)), None) => p.to_string(),
                _ => "—".to_string(),
            };
            let (tokens_in, tokens_out) = host.session_tokens();
            let cost = host.session_cost();
            let cost_line = if cost > 0.0 {
                let s = crate::fmt_cost_maybe_partial(cost, host.session_cost_partial());
                format!("\ncost: {s} (est.)")
            } else {
                String::new()
            };
            let effort = host.effort().unwrap_or_else(|| "—".to_string());
            // Every mode gets the line: jail is the one a reader cannot infer from the screen.
            let sandbox = agent.sandbox_policy().mode.as_str();
            // What the cache actually DID this session, appended to whether it
            // is switched on — the two belong on one line, because "on" alone
            // says the breakpoints were sent, not that anything was served from
            // them. Absent when the endpoint publishes no figures.
            let observed = host
                .session_cache()
                .map(|(rate, read, written)| {
                    format!(
                        " · {:.0}% read ({}), {} written",
                        rate * 100.0,
                        crate::fmt_count(read),
                        crate::fmt_count(written)
                    )
                })
                .unwrap_or_default();
            host.spawn_popup(Box::pin(async move {
                // The viewed agent's own directory, read with its counts: a
                // sub-agent's pane must not show the session's cwd beside the
                // sub-agent's message count.
                let (temp, messages, cache, cwd) = {
                    let a = agent.lock().await;
                    (
                        a.temperature(),
                        a.message_count(),
                        a.prompt_cache_active(),
                        a.cwd(),
                    )
                };
                let dir = hrdr_agent::display_dir_with_style(&cwd, unix_style_paths);
                let branch = crate::git_branch(&cwd, &agent.sandbox_policy(), unix_style_paths)
                    .unwrap_or_else(|| "—".to_string());
                format!(
                    "session: {session}\nmodel: {model}\nendpoint: {base_url}\ncwd: {dir} \
                     ({branch})\nsandbox: {sandbox}\ncontext: {ctx}\ntokens: ↑{tokens_in} \
                     ↓{tokens_out}{cost_line}\ntemperature: {}\neffort: {effort}\n\
                     prompt cache: {}{observed}\nmessages: {messages}",
                    temp.map(|t| t.to_string())
                        .unwrap_or_else(|| "default".to_string()),
                    if cache { "on" } else { "off" }
                )
            }));
        }
        "export" => {
            let Some(agent) = screen_agent(host) else {
                return true;
            };
            if host.is_hub_origin() && agent.sandbox_policy().mode == hrdr_tools::SandboxMode::Jail
            {
                host.error(
                    "`/export` is not available from the remote hub in a jailed session: it \
                     writes a local file"
                        .to_string(),
                );
                return true;
            }
            let cwd = host.cwd();
            let unix_style_paths = host.unix_style_paths();
            let arg = arg.clone();
            host.spawn_line(Box::pin(async move {
                let msgs = agent.lock().await.messages_owned();
                // The serialization and the fs write are blocking work; run
                // them off the async worker.
                match tokio::task::spawn_blocking(move || {
                    export_conversation(&msgs, &cwd, &arg, unix_style_paths)
                })
                .await
                {
                    Ok(Ok((path, lines))) => {
                        format!(
                            "exported transcript to {} ({lines} lines)",
                            hrdr_tools::display_path(&path, unix_style_paths)
                        )
                    }
                    Ok(Err(e)) => format!("export failed: {e}"),
                    Err(e) => format!("export task failed: {e}"),
                }
            }));
        }
        "rename" => {
            if arg.is_empty() {
                host.error("usage: /rename <name>".to_string());
                return true;
            }
            host.set_session_label(arg.clone());
            host.autosave();
            host.info(format!("session renamed → {arg}"));
        }
        "temp" => {
            if arg.is_empty() {
                let Some(agent) = screen_agent(host) else {
                    return true;
                };
                host.spawn_line(Box::pin(async move {
                    let t = agent.lock().await.temperature();
                    format!(
                        "temperature: {}",
                        t.map(|t| t.to_string()).unwrap_or_else(|| "default".into())
                    )
                }));
            } else if matches!(arg.to_ascii_lowercase().as_str(), "default" | "reset") {
                let Some(agent) = screen_agent(host) else {
                    return true;
                };
                agent.mutate_process(|a| a.set_temperature(None));
                host.unpersist_setting("temperature");
                host.info("temperature → default".to_string());
            } else {
                match arg.parse::<f32>() {
                    Ok(t) if t.is_finite() && (0.0..=2.0).contains(&t) => {
                        let Some(agent) = screen_agent(host) else {
                            return true;
                        };
                        agent.mutate_process(move |a| a.set_temperature(Some(t)));
                        host.persist_setting(
                            "temperature",
                            hrdr_agent::ConfigValue::Float(t as f64),
                        );
                        host.info(format!("temperature → {t}"));
                    }
                    _ => host.error("usage: /temp <0-2> | default".to_string()),
                }
            }
        }
        "effort" => {
            if arg.is_empty() {
                // Always the interactive picker (a frontend that supports it;
                // the default lists the model's levels as text). It offers the
                // levels the current model actually accepts, per the models.dev
                // catalog.
                host.begin_effort_selector();
            } else {
                // `/effort <name>` applies a level directly, mirroring the
                // picker's apply-selected path: match by value or label
                // (case-insensitive), or the Default row for default/reset.
                let reference = host.model_ref();
                let choices =
                    crate::effort_choices(Some(reference.provider().as_str()), reference.model());
                let arg_lower = arg.to_ascii_lowercase();
                let choice = if matches!(arg_lower.as_str(), "default" | "reset") {
                    choices.iter().find(|c| c.value.is_none())
                } else {
                    choices.iter().find(|c| {
                        c.value
                            .as_deref()
                            .is_some_and(|v| v.eq_ignore_ascii_case(&arg))
                            || c.label.eq_ignore_ascii_case(&arg)
                    })
                };
                match choice {
                    Some(c) => {
                        match &c.value {
                            Some(v) => {
                                host.persist_setting("effort", hrdr_agent::ConfigValue::Str(v))
                            }
                            None => host.unpersist_setting("effort"),
                        }
                        host.set_effort(c.value.clone());
                        host.info(match &c.value {
                            Some(v) => format!("effort → {} ({v})", c.label),
                            None => "effort → default (the model/provider default)".to_string(),
                        });
                    }
                    None => {
                        let labels: Vec<&str> = choices.iter().map(|c| c.label.as_str()).collect();
                        host.error(format!(
                            "unknown effort '{arg}' — available: {}",
                            labels.join(", ")
                        ));
                    }
                }
            }
        }
        "cwd" => {
            // Commands act on the agent on screen, so a bare `/cwd` on a
            // sub-agent's pane reports that agent's directory. Moving one is the
            // session's move — its chrome, file index and instructions follow the
            // main agent — so it is refused there rather than half-applied.
            let viewing_sub_agent = host.viewing_sub_agent();
            let cur = if viewing_sub_agent {
                let Some(agent) = screen_agent(host) else {
                    return true;
                };
                crate::agent_cwd(&agent)
            } else {
                host.cwd()
            };
            let unix_style_paths = host.unix_style_paths();
            if arg.is_empty() {
                host.info(format!(
                    "cwd: {}",
                    hrdr_tools::display_path(&cur, unix_style_paths)
                ));
                return true;
            }
            if viewing_sub_agent {
                host.error(
                    "/cwd moves the session's working directory — switch to the main pane to \
                     move it. A sub-agent's directory is set by the task that started it."
                        .to_string(),
                );
                return true;
            }
            if host.is_busy() {
                host.error(busy_generic());
                return true;
            }
            let new = crate::resolve_under(&cur, &arg);
            if !new.is_dir() {
                host.error(format!(
                    "not a directory: {}",
                    hrdr_tools::display_path(&new, unix_style_paths)
                ));
                return true;
            }
            let new = hrdr_tools::canonical_cwd(&new).unwrap_or(new);
            // Trust is answered per directory, when hrdr opens in one, and it
            // cannot be asked again here: the TUI owns the terminal by now, and
            // the question is a security decision that must not be reduced to a
            // line of chat the model could later be talked into answering. So an
            // unanswered directory is refused rather than entered — otherwise a
            // trusted session could walk into a fresh checkout and read its
            // AGENTS.md with the tool set the *first* directory earned.
            if !hrdr_agent::trust::is_trusted_for_session(&new) {
                host.error(format!(
                    "not a trusted directory: {} — hrdr asks about a directory when it opens \
                     there, and cannot ask mid-session. Start hrdr in it to answer.",
                    hrdr_tools::display_path(&new, unix_style_paths)
                ));
                return true;
            }
            let Some(agent) = screen_agent(host) else {
                return true;
            };
            let target = new.clone();
            let display = hrdr_tools::display_path(&new, unix_style_paths);
            // Take the lock at once when it is free, so the agent has moved by
            // the time `dispatch` returns and a prompt typed right after cannot
            // take the lock first and run in the old directory. Only when
            // something else holds it, such as MCP servers still connecting
            // (a running turn is refused above by `is_busy`), does the move
            // queue as a process-scoped pending change — ordered with a later
            // resume's own cwd, never landing after it — and report once it has
            // run; `cwd_changed` stays synchronous so the chrome moves at once.
            if let Some(mut guard) = agent.try_lock() {
                guard.set_cwd(target);
                host.cwd_changed(&new);
                host.info(format!("cwd → {display}"));
            } else {
                let poster = host.line_poster();
                let report = display.clone();
                agent.mutate_cwd(target, move || {
                    poster(super::types::LineKind::System, format!("cwd → {report}"));
                });
                host.cwd_changed(&new);
            }
        }
        "verbose" => {
            // A strict on/off toggle: a bare `/verbose` flips the current
            // state, `on`/`off` set it. On expands every tool block; off
            // collapses them and hands the display back to per-block clicking.
            // The frontend owns the expansion state, so it reads it back to
            // decide which way a bare flip goes.
            let on = if arg.is_empty() {
                !host.tool_expansion_on()
            } else if let Some(b) = hrdr_agent::parse_env_bool(&arg) {
                b
            } else {
                host.error("usage: /verbose [on | off]".to_string());
                return true;
            };
            let status =
                host.set_tool_expansion(if on { ExpandMode::All } else { ExpandMode::Off });
            host.info(status);
        }
        "thinking" => {
            // A strict on/off toggle: a bare `/thinking` flips the current
            // state, `on`/`off` set it. On renders every reasoning block in
            // full; off folds them back behind their summary lines and hands
            // the display back to per-block clicking.
            let on = if arg.is_empty() {
                !host.thinking()
            } else if let Some(b) = hrdr_agent::parse_env_bool(&arg) {
                b
            } else {
                host.error("usage: /thinking [on | off]".to_string());
                return true;
            };
            let status = host.set_thinking(on);
            host.info(status);
        }

        "paste" => {
            let Some(text) = host.read_clipboard().filter(|t| !t.is_empty()) else {
                host.error("clipboard unavailable or empty".to_string());
                return true;
            };
            // A single-line path to an existing file → attach as `@path`.
            let trimmed = text.trim();
            if !trimmed.is_empty()
                && !trimmed.contains('\n')
                && crate::resolve_under(&host.cwd(), trimmed).is_file()
            {
                host.insert_input(format!("@{trimmed} "));
                host.info(format!("attached @{trimmed} from clipboard"));
            } else {
                host.insert_input(text);
            }
        }
        "compact" => {
            // A message after `/compact` steers the summary's focus. While the
            // agent is mid-turn the compaction is queued, not refused and not
            // steered: it runs after the turn ends, in order with the messages
            // around it (the agent's `InputQueue`), so the model is never
            // interrupted with it the way a steer would be.
            let instructions = (!arg.is_empty()).then(|| arg.clone());
            if host.is_busy() {
                host.queue_compaction(instructions);
            } else {
                host.start_compaction(instructions);
            }
        }
        "init" => {
            if host.is_busy() {
                host.error(busy_guard("/init"));
                return true;
            }
            host.info("/init — exploring the project to write AGENTS.md…".to_string());
            host.send_prompt(INIT_PROMPT.to_string(), false);
        }
        "grill-me" => {
            if host.is_busy() {
                host.error(busy_guard("/grill-me"));
                return true;
            }
            let notice = if arg.is_empty() {
                "/grill-me — starting design interview…".to_string()
            } else {
                format!("/grill-me — starting design interview on {arg}…")
            };
            host.info(notice);
            host.send_prompt(grill_me_prompt(&arg), false);
        }
        "goal" => {
            use hrdr_agent::{
                GoalOp,
                GoalOutcome,
            };
            // `pause`, `resume` and `clear` are reserved: never goal text. None
            // of `/goal` waits for the agent, so it all works while a turn runs.
            let reply = match arg.trim().to_ascii_lowercase().as_str() {
                "" => {
                    host.show_goal();
                    return true;
                }
                "pause" => match host.apply_goal(GoalOp::Pause) {
                    GoalOutcome::Paused(_) => "goal paused",
                    GoalOutcome::AlreadyPaused(_) => "goal already paused",
                    _ => "no goal to pause",
                },
                "resume" => match host.apply_goal(GoalOp::Resume) {
                    GoalOutcome::Resumed(_) => "goal resumed",
                    GoalOutcome::AlreadyActive(_) => "goal already active",
                    _ => "no paused goal",
                },
                "clear" => match host.apply_goal(GoalOp::Clear) {
                    GoalOutcome::Cleared(_) => "goal cleared",
                    _ => "no goal to clear",
                },
                // Anything else is the goal, set now to the text (normalized as
                // `goal_set` normalizes it), then told to the agent in one note,
                // the same way busy or idle.
                _ => match host.apply_goal(GoalOp::Set(arg.clone())) {
                    GoalOutcome::Set { goal, .. } => {
                        let notice = match host.send_goal_note(goal.content.clone()) {
                            Ok(()) => format!("goal set: {}", goal.content),
                            Err(reason) => {
                                format!("goal set; the agent was not told: {reason}")
                            }
                        };
                        host.info(notice);
                        return true;
                    }
                    _ => {
                        host.error(
                            "the goal is empty — `/goal <text>` needs some text".to_string(),
                        );
                        return true;
                    }
                },
            };
            host.info(reply.to_string());
        }
        "todo-ttl" => {
            if arg.is_empty() {
                let ttl = host.todo_ttl();
                host.info(format!(
                    "todo-ttl: {ttl} turn{}",
                    if ttl == 1 { "" } else { "s" }
                ));
                return true;
            }
            match arg.parse::<u64>() {
                Ok(n) => {
                    host.set_todo_ttl(n);
                    // Clamp to i64::MAX for TOML persistence so very large
                    // values don't wrap to negative on reload.
                    let clamped = n.min(i64::MAX as u64) as i64;
                    host.persist_setting("todo_ttl", hrdr_agent::ConfigValue::Int(clamped));
                    host.info(format!(
                        "todo-ttl → {n} turn{}",
                        if n == 1 { "" } else { "s" }
                    ));
                }
                Err(_) => {
                    host.error("usage: /todo-ttl <turns> (a whole number, e.g. 5)".to_string())
                }
            }
        }
        "theme" => {
            if arg.is_empty() {
                // No argument: open the interactive picker (a frontend that
                // supports it; the default lists the themes as text).
                host.begin_theme_selector();
                return true;
            }
            let path = (!matches!(arg.as_str(), "reset" | "default")).then(|| arg.clone());
            host.set_theme(path.clone());
            match path {
                Some(p) => {
                    host.persist_setting("theme", hrdr_agent::ConfigValue::Str(&p));
                    host.info(format!("theme → {p}"));
                }
                None => {
                    host.unpersist_setting("theme");
                    host.info("theme reset to default".to_string());
                }
            }
        }

        "statusbar" => {
            use crate::StatusBarMode;
            let mode = match arg.to_ascii_lowercase().as_str() {
                // No arg cycles truncate → wrap → none.
                "" => match host.statusbar_mode() {
                    StatusBarMode::Truncate => StatusBarMode::Wrap,
                    StatusBarMode::Wrap => StatusBarMode::None,
                    StatusBarMode::None => StatusBarMode::Truncate,
                },
                "none" | "off" | "hidden" => StatusBarMode::None,
                "truncate" | "trunc" => StatusBarMode::Truncate,
                "wrap" => StatusBarMode::Wrap,
                _ => {
                    host.error("usage: /statusbar [none | truncate | wrap]".to_string());
                    return true;
                }
            };
            host.set_statusbar_mode(mode);
            host.persist_setting(
                "statusbar",
                hrdr_agent::ConfigValue::Str(mode.as_config_str()),
            );
            host.info(
                match mode {
                    StatusBarMode::None => "status bar: hidden",
                    StatusBarMode::Truncate => "status bar: truncate",
                    StatusBarMode::Wrap => "status bar: wrap",
                }
                .to_string(),
            );
        }
        "reload" => host.reload_config(),
        "commands" => {
            if !arg.is_empty() {
                host.error("/commands takes no argument — commands run via `:name`".to_string());
                if host.is_hub_origin() {
                    return true;
                }
            }
            // Interactive picker where supported; the default host lists the
            // commands as text (see CommandHost::begin_command_selector).
            host.begin_command_selector();
        }
        "login" => {
            if !arg.is_empty() {
                host.error("/login takes no argument".to_string());
                if host.is_hub_origin() {
                    return true;
                }
            }
            host.begin_login();
        }
        "logout" => {
            if !arg.is_empty() {
                host.error("/logout takes no argument".to_string());
                if host.is_hub_origin() {
                    return true;
                }
            }
            host.begin_logout();
        }
        "resume" => {
            if arg.is_empty() {
                // No argument: open the interactive session picker (a frontend
                // that supports it; the default lists sessions as text).
                host.begin_session_selector();
                return true;
            }
            if host.is_busy() {
                host.error(RESUME_BUSY_MSG.to_string());
                return true;
            }
            let sessions = host.sessions();
            match crate::resolve_session_in(
                &sessions,
                &host.cwd().display().to_string(),
                &arg,
                host.unix_style_paths(),
            ) {
                Some((id, session)) => host.resume(id, session),
                None => host.error(format!("no session matching '{arg}' (see /resume)")),
            }
        }
        "usage" => {
            let (tokens_in, tokens_out) = host.session_tokens();
            let mut line = format!("session tokens: ↑{tokens_in} input · ↓{tokens_out} output");
            // The one figure that says whether the prompt cache is working
            // across the session, rather than on whichever call was last.
            // Omitted entirely — not shown as 0% — when the endpoint publishes
            // no cache figures at all.
            if let Some((rate, read, written)) = host.session_cache() {
                line.push_str(&format!(
                    " · prompt cache: {:.0}% read ({}), {} written",
                    rate * 100.0,
                    crate::fmt_count(read),
                    crate::fmt_count(written)
                ));
            }
            let cost = host.session_cost();
            if cost > 0.0 {
                let s = crate::fmt_cost_maybe_partial(cost, host.session_cost_partial());
                line.push_str(&format!(" · est. {s}"));
            }
            host.popup(line);
        }
        "doctor" => {
            let Some(agent) = screen_agent(host) else {
                return true;
            };
            let model = host.model();
            let base_url = hrdr_agent::display_endpoint(&host.base_url());
            let cwd = host.cwd();
            let unix_style_paths = host.unix_style_paths();
            let ctx_win = host.context_window();
            let config_path = hrdr_agent::config_file_path()
                .map(|p| hrdr_tools::display_path(&p, unix_style_paths))
                .unwrap_or_else(|| "—".to_string());
            let ctx_win_str = ctx_win.map_or_else(|| "—".to_string(), |w| w.to_string());
            let sessions = host.sessions();
            // Only pure computations here: every filesystem probe (git
            // discovery, the auth-file check) runs in the spawned task below,
            // not on the UI thread.
            host.info(format!(
                "model: {model}\nendpoint: {base_url}\ncontext window: {ctx_win_str}\n\
                 cwd: {}\nconfig: {config_path}\nprobing endpoint…",
                hrdr_agent::display_dir_with_style(&cwd, unix_style_paths),
            ));
            host.spawn_popup(Box::pin(async move {
                // `in_git_repo` walks ancestors calling `symlink_metadata` on
                // `.git` and `git_branch` reads `.git/HEAD` up the tree — both
                // belong here, off the UI thread, along with the auth-file check.
                let git_line = if hrdr_agent::in_git_repo(&cwd) {
                    let branch = crate::git_branch(&cwd, &agent.sandbox_policy(), unix_style_paths)
                        .unwrap_or_else(|| "—".to_string());
                    format!("git: on branch {branch}")
                } else {
                    "git: not a repo".to_string()
                };
                let auth_line = hrdr_agent::auth_file_path()
                    .map(|p| {
                        let exists = p.exists();
                        format!(
                            "auth: {} ({})",
                            hrdr_tools::display_path(&p, unix_style_paths),
                            if exists { "found" } else { "not found" }
                        )
                    })
                    .unwrap_or_else(|| "auth: —".to_string());
                let ep = endpoint_health_warning(agent.clone()).await;
                let mut out = match ep {
                    Some(w) => w,
                    None => "✓ endpoint healthy".to_string(),
                };
                out = format!("{git_line}\n{auth_line}\n{out}");
                out.push('\n');
                out.push_str(&lsp_status_text(&agent).await);
                // Session health: report any corrupt/unreadable files.
                let diags = crate::session_diagnostics_in(&sessions, unix_style_paths);
                if !diags.is_empty() {
                    out.push_str(&format!("\nsessions: {} corrupt file(s)", diags.len()));
                    for (path, err) in &diags {
                        out.push_str(&format!("\n  {path}: {err}"));
                    }
                } else {
                    out.push_str("\nsessions: ✓");
                }
                out
            }));
        }
        _ => return false,
    }
    true
}

/// The `/doctor` LSP block: whether post-edit diagnostics are enabled, and one
/// line per configured server with its lifecycle status.
async fn lsp_status_text(agent: &hrdr_agent::AgentHandle) -> String {
    let agent = agent.lock().await;
    let jailed = agent.sandbox_policy().mode == hrdr_tools::SandboxMode::Jail;
    match agent.lsp_statuses().await {
        // `lsp_statuses` returns `None` when the agent has no registry: `[lsp]
        // mode = "off"`, or an effective sandbox mode of `jail` (which builds no
        // registry whatever mode says) — the jail case says why it is off.
        None if jailed => "lsp: off (jail starts no language server)".to_string(),
        None => "lsp: disabled".to_string(),
        Some((mode, wait_secs, idle_secs, reports)) => {
            // This arm is a `Some` because the agent has a registry; a
            // sub-agent can still be `Some((Off, …))` because it borrows its
            // parent's registry, so `off` is folded in here.
            let mut out = match mode {
                hrdr_agent::LspMode::Auto if idle_secs == 0 => {
                    format!("lsp: auto (wait {wait_secs}s, never stops when idle)")
                }
                hrdr_agent::LspMode::Auto => {
                    format!("lsp: auto (wait {wait_secs}s, stop after {idle_secs}s idle)")
                }
                hrdr_agent::LspMode::On | hrdr_agent::LspMode::Off => {
                    format!("lsp: on (wait {wait_secs}s)")
                }
            };
            for r in reports {
                out.push_str(&format!(
                    "\n  {} (.{}): {}",
                    r.command,
                    r.extensions.join("/."),
                    r.status.label()
                ));
            }
            out
        }
    }
}

/// Launch the OS default handler for `path` (`xdg-open` on Linux/BSD, `open`
/// on macOS, `start` on Windows), detached — the child outlives the call.
///
/// `path` is an absolute URL or a filesystem path (made absolute first). The
/// handler starts in the user's home directory in every sandbox mode — the open
/// folder when the open folder is the home directory itself — and does not start
/// without a usable home directory.
pub fn open_system_handler(path: &Path) -> std::io::Result<()> {
    let program_name = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "cmd.exe"
    } else {
        "xdg-open"
    };
    let program = hrdr_tools::find_program(program_name, None).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("`{program_name}` was not found on PATH"),
        )
    })?;
    let home = hrdr_tools::program_start_dir().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("no usable home directory to start `{program_name}` from"),
        )
    })?;
    let target = absolute_target(path)?;
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        // `cmd.exe` treats `&` as a command separator regardless of the
        // caller's own argument quoting (`std::process::Command` only quotes
        // for embedded whitespace/quotes, which doesn't help here), so an
        // OAuth authorize URL's `...&state=...` query string would get
        // silently truncated at the first `&` by `start`. Caret-escape it so
        // `cmd` sees a literal character instead of an operator.
        let target = windows_escape_for_cmd_start(&target.to_string_lossy());
        cmd.args(["/C", "start", ""]).arg(target);
    }
    #[cfg(not(windows))]
    cmd.arg(&target);
    cmd.current_dir(home)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

/// A handler target is either an absolute URL, passed to the handler as it is,
/// or a filesystem path made absolute now — so it still names the same file
/// when the handler starts in the home directory instead of the open folder.
fn absolute_target(target: &Path) -> std::io::Result<std::path::PathBuf> {
    if target.is_absolute() || is_url(target) {
        return Ok(target.to_path_buf());
    }
    std::path::absolute(target)
}

/// Whether `target` spells a URL (an RFC 3986 scheme followed by `://`).
fn is_url(target: &Path) -> bool {
    target.to_str().is_some_and(|s| {
        let Some((scheme, _)) = s.split_once("://") else {
            return false;
        };
        let mut chars = scheme.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// Escape a string for use as the target argument to `cmd /C start ""` on
/// Windows. `cmd.exe` parses `&` as a command separator even inside an
/// argument that `std::process::Command` didn't feel the need to quote
/// (it only quotes for embedded whitespace/quotes) — so a URL like
/// `https://…/authorize?client_id=…&state=…` gets truncated at the first
/// `&`, silently dropping the rest of the query string (breaking OAuth
/// callbacks that carry `state`/`code` after it). `^` is `cmd`'s own escape
/// character; caret-escaping `&` makes `cmd` treat it as a literal character
/// instead of an operator. Pure string transform — kept testable off Windows.
#[cfg(any(test, target_os = "windows"))]
fn windows_escape_for_cmd_start(s: &str) -> String {
    s.replace('&', "^&")
}

/// Instruction sent to the model by `/init` to author an `AGENTS.md`.
pub const INIT_PROMPT: &str = "\
Analyze this codebase and create an AGENTS.md file at the repository root to guide \
AI coding agents working here (the open standard at https://agents.md).

Do this:
1. Explore the project with your tools — read the README(s), the build/manifest \
   files (Cargo.toml, package.json, pyproject.toml, go.mod, Makefile, etc.), CI \
   config, and skim the source layout with find/ls/grep/read to understand how \
   it's organized.
2. If an AGENTS.md (or CLAUDE.md / .cursorrules / similar) already exists, read it \
   and improve it instead of discarding useful content.
3. Write AGENTS.md (use the write tool) with concise, repo-specific sections:
   - Project overview: what it is and does.
   - Setup / build / run: the actual commands for THIS repo.
   - Testing: how to run the test suite and a single test.
   - Code style & conventions: formatting, linting, naming — inferred from config \
     and existing code.
   - Architecture / layout: key directories and how they fit together.
   - Gotchas or rules an agent must follow.

Prefer real commands, paths, and specifics over generic advice. Keep it tight. \
When finished, give a one-line summary of what you wrote.";

/// Base instruction sent to the model by `/grill-me` to run a structured
/// design interview before any implementation begins.
pub const GRILL_ME_PROMPT: &str = "\
Interview me relentlessly about every aspect of this plan or design until we reach \
a shared understanding. Walk down each branch of the design tree — decisions, scope, \
edge cases, trade-offs, and failure modes — resolving dependencies between choices \
one by one.

Follow these rules:
1. Explore the codebase first: if a question can be answered by reading existing \
   files, tests, config, or git history, look it up with your read-only tools \
   instead of asking me.
2. Ask ONE question at a time. Never batch multiple questions into a single \
   turn. The `ask` tool queues the question and returns at once: it is not \
   answered yet. Keep going — ask the next question that does not depend on the \
   answer, and treat the answer as a message that arrives later naming its \
   `question#N`. Do not wait for one and do not repeat one.
3. Offer a concise recommended answer first, prefixed with `(Recommended)`, whenever \
   there is a clear default or best option.
4. Use the `ask` tool when it is available (single-choice options; the UI adds a \
   freeform \"Chat about this\" option automatically). If `ask` is unavailable \
   (for example `ask_user = false` or a provider without `ask`), fall back to \
   asking one plain numbered question at a time in chat.
5. Do not write code, edit files, or run mutating commands during the interview.
6. Once every open branch is resolved, stop asking questions and present a clear, \
   structured summary of all agreed decisions, trade-offs, and open follow-ups.";

/// Instruction sent to the model by `/grill-me [topic]`.
pub fn grill_me_prompt(topic: &str) -> String {
    let topic = topic.trim();
    if topic.is_empty() {
        format!(
            "{GRILL_ME_PROMPT}\n\n\
             Focus on the plan or design from the current conversation. If no topic \
             has been established yet, ask me first what I want to design or decide."
        )
    } else {
        format!(
            "{GRILL_ME_PROMPT}\n\n\
             Topic to grill me on:\n\n\
             ```text\n{topic}\n```"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Session;
    use crate::commands::types::LineKind;
    use crate::commands::with_isolated_config;
    use hrdr_agent::{
        Agent,
        AgentConfig,
    };
    use std::sync::Arc;

    /// The endpoint `TestHost` reports and its agent is built against. A remote
    /// host with no credential, so `/doctor`'s probe stops at the missing-key
    /// guard and never goes on the wire. The [`AgentConfig`] default,
    /// [`hrdr_agent::DEFAULT_BASE_URL`], is a local port instead, and how long
    /// a connect to a closed one takes is the OS's business. Linux refuses at
    /// once; a Windows runner took longer than a second.
    const TEST_BASE_URL: &str = "http://test.invalid";

    /// Minimal `CommandHost` mock. Only the handful of methods the commands
    /// under test actually touch are meaningfully implemented; everything
    /// else is a harmless stub — proving (by never being hit) that these
    /// tests don't accidentally exercise more than they mean to.
    struct TestHost {
        cwd: std::path::PathBuf,
        agent: hrdr_agent::AgentHandle,
        info_log: Vec<String>,
        /// `/help`, `/status`, `/cost`, … — the data commands that popup.
        popup_log: Vec<String>,
        /// Lines posted by spawned tasks (`line_poster`), captured so async
        /// command output (export results, /doctor reports) is assertable.
        async_log: Arc<std::sync::Mutex<Vec<String>>>,
        busy: bool,
        unix_style_paths: bool,
        model: hrdr_agent::ModelRef,
        input: String,
        /// What prompts command dispatch asked the frontend to run, with visibility.
        prompts: Vec<(String, bool)>,
        /// The goals `send_goal_note` was asked to tell the agent, in order.
        goal_notes: Vec<String>,
        /// Why `send_goal_note` refuses, when a test makes it refuse.
        refuse_goal_note: Option<String>,
        /// `/compact` runs started (idle dispatch), in order.
        started_compactions: Vec<Option<String>>,
        /// `/compact` requests queued (busy dispatch), in order.
        queued_compactions: Vec<Option<String>>,
        /// Session prompt-cache figures, as `session_cache` reports them.
        cache: Option<(f64, usize, usize)>,
        /// What `/paste` reads back, when a test sets it.
        clipboard: Option<String>,
        /// Whether the agent on screen is a sub-agent (`viewing_sub_agent`).
        sub_agent: Option<hrdr_agent::AgentHandle>,
        /// Whether the pane on screen is a **restored** transcript — history with
        /// no agent behind it, the TUI's view-only row.
        view_only: bool,
        /// The goal a bare `/goal` and `/goal clear` act on.
        goal: Option<hrdr_agent::Goal>,
        resumed: Option<(String, Session)>,
        thinking: bool,
        /// Whether the command came from the remote hub (`is_hub_origin`).
        hub_origin: bool,
    }

    impl TestHost {
        fn new(cwd: std::path::PathBuf) -> Self {
            // Dispatching a command runs the real code: `/model` reads the last-used
            // store, an agent refreshes the models.dev cache. Not from the developer's
            // `$HOME` — the sandbox ctor moved it before this binary reached `main`.
            let agent = Agent::new(AgentConfig {
                cwd: cwd.clone(),
                model: "local://test-model".parse().unwrap(),
                base_url: TEST_BASE_URL.to_string(),
                ..Default::default()
            })
            .unwrap();
            Self {
                cwd,
                agent: hrdr_agent::AgentHandle::new(agent),
                info_log: Vec::new(),
                popup_log: Vec::new(),
                async_log: Arc::new(std::sync::Mutex::new(Vec::new())),
                busy: false,
                unix_style_paths: true,
                model: "local://test-model".parse().unwrap(),
                input: String::new(),
                prompts: Vec::new(),
                goal_notes: Vec::new(),
                refuse_goal_note: None,
                started_compactions: Vec::new(),
                queued_compactions: Vec::new(),
                cache: None,
                clipboard: None,
                resumed: None,
                goal: None,
                sub_agent: None,
                view_only: false,
                thinking: false,
                hub_origin: false,
            }
        }
    }

    impl CommandHost for TestHost {
        fn info(&mut self, line: String) {
            self.info_log.push(line);
        }
        fn popup(&mut self, text: String) {
            self.popup_log.push(text);
        }
        fn is_hub_origin(&self) -> bool {
            self.hub_origin
        }
        fn session_cache(&self) -> Option<(f64, usize, usize)> {
            self.cache
        }
        fn agent(&self) -> Option<hrdr_agent::AgentHandle> {
            // The agent on screen, as the TUI's host returns it. A `None` here
            // stands for the TUI's restored (view-only) pane, which this host
            // models with `sub_agent: None` and a flag below.
            if self.view_only {
                return None;
            }
            Some(self.sub_agent.clone().unwrap_or_else(|| self.agent.clone()))
        }
        fn cwd(&self) -> std::path::PathBuf {
            self.cwd.clone()
        }
        fn viewing_sub_agent(&self) -> bool {
            self.sub_agent.is_some()
        }
        fn unix_style_paths(&self) -> bool {
            self.unix_style_paths
        }
        fn sessions(&self) -> hrdr_agent::SessionStore {
            hrdr_agent::SessionStore::at_default()
        }
        fn cwd_changed(&mut self, new: &Path) {
            self.cwd = new.to_path_buf();
        }
        fn project_instructions(&self) -> hrdr_agent::ProjectInstructions {
            // This host's agent is built without a sandbox, so it is not jailed.
            hrdr_agent::ProjectInstructions::Load
        }
        fn base_url(&self) -> String {
            TEST_BASE_URL.to_string()
        }
        fn model_ref(&self) -> hrdr_agent::ModelRef {
            self.model.clone()
        }
        fn set_model_ref(&mut self, reference: hrdr_agent::ModelRef) {
            self.model = reference;
        }
        fn clear_conversation(&mut self) {}
        fn session_id(&self) -> Option<String> {
            None
        }
        fn set_session_label(&mut self, _name: String) {}
        fn autosave(&mut self) {}
        fn resume(&mut self, id: String, session: Session) {
            self.resumed = Some((id, session));
        }
        fn line_poster(&self) -> Box<dyn Fn(LineKind, String) + Send> {
            let log = self.async_log.clone();
            Box::new(move |_, line| {
                log.lock().unwrap().push(line);
            })
        }
        fn is_busy(&self) -> bool {
            self.busy
        }
        fn send_prompt(&mut self, prompt: String, show_as_user: bool) {
            self.prompts.push((prompt, show_as_user));
        }
        fn goal(&self) -> Option<hrdr_agent::Goal> {
            self.goal.clone()
        }
        fn apply_goal(&mut self, op: hrdr_agent::GoalOp) -> hrdr_agent::GoalOutcome {
            hrdr_agent::Goal::apply(&mut self.goal, op)
        }
        fn send_goal_note(&mut self, goal: String) -> Result<(), String> {
            if let Some(reason) = &self.refuse_goal_note {
                return Err(reason.clone());
            }
            self.goal_notes.push(goal);
            Ok(())
        }
        fn set_input(&mut self, text: String) {
            self.input = text;
        }
        fn prepend_input(&mut self, text: String) {
            self.input = format!("{text}{}", self.input);
        }
        fn insert_input(&mut self, text: String) {
            self.input.push_str(&text);
        }
        fn read_clipboard(&self) -> Option<String> {
            self.clipboard.clone()
        }
        fn set_tool_expansion(&mut self, _mode: ExpandMode) -> String {
            String::new()
        }
        fn thinking(&self) -> bool {
            self.thinking
        }
        fn set_thinking(&mut self, on: bool) -> String {
            self.thinking = on;
            if on {
                crate::thinking_msg::ON.to_string()
            } else {
                crate::thinking_msg::OFF.to_string()
            }
        }
        fn start_compaction(&mut self, instructions: Option<String>) {
            self.started_compactions.push(instructions);
        }
        fn queue_compaction(&mut self, instructions: Option<String>) {
            self.queued_compactions.push(instructions);
        }
    }

    #[test]
    fn config_mutation_path_style_host_forwarding() {
        with_isolated_config(async {
            let _guard = CONFIG_LOCK.lock().await;
            let path = hrdr_agent::config_file_path().unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let original = config_contents();
            std::fs::write(&path, b"\xffinvalid UTF-8").unwrap();
            let mut host = TestHost::new(std::env::temp_dir());
            for style in [true, false] {
                host.unix_style_paths = style;
                let label = hrdr_tools::display_path(&path, style);
                host.persist_setting("theme", hrdr_agent::ConfigValue::Str(r"C:\value\unchanged"));
                // An empty log means the save SUCCEEDED, so the file was valid again
                // by then — something rewrote it mid-test. Say what it held.
                let logged = host.info_log.last().unwrap_or_else(|| {
                    panic!(
                        "persist_setting succeeded on a file this test made invalid; it now holds {:?}",
                        std::fs::read_to_string(&path)
                    )
                });
                assert_eq!(
                    logged,
                    &format!("couldn't save 'theme' to config: reading config file {label}")
                );
                host.unpersist_setting("theme");
                assert_eq!(
                    host.info_log.last().unwrap(),
                    &format!("couldn't update config: reading config file {label}")
                );
                assert_eq!(std::fs::read(&path).unwrap(), b"\xffinvalid UTF-8");
            }
            std::fs::write(&path, original).unwrap();
        });
    }

    #[tokio::test]
    async fn editor_refusal_path_style_does_not_launch_a_handler() {
        for style in [true, false] {
            let mut host = TestHost::new(std::env::temp_dir());
            host.unix_style_paths = style;
            // A NUL cannot be passed as an OS argument, so no editor is launched.
            let path = host.cwd.join("nested\\file\0.md");
            host.open_editor(path.clone());
            let output = host.info_log.last().unwrap();
            let prefix = format!("couldn't open {}: ", hrdr_tools::display_path(&path, style));
            assert!(output.starts_with(&prefix), "{output:?}");
            assert!(!output.strip_prefix(&prefix).unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn resume_path_style_keeps_raw_lookup_identity() {
        hrdr_test_support::with_test_env(|dir| {
            let cwd = dir.path().join(r"lookup\raw");
            let raw = cwd.display().to_string();
            let normalized = raw.replace('\\', "/");
            assert_ne!(raw, normalized);
            let session = Session::new(crate::SessionState {
                cwd: raw.clone(),
                name: "raw identity".to_string(),
                ..Default::default()
            });
            let decoy = Session::new(crate::SessionState {
                cwd: normalized,
                name: "wrong identity".to_string(),
                ..Default::default()
            });
            let saved = session.save("path-style-lookup", true).unwrap();
            let other = decoy.save("path-style-lookup", true).unwrap();
            assert_ne!(saved, other);
            for style in [true, false] {
                let mut host = TestHost::new(cwd.clone());
                host.unix_style_paths = style;
                assert!(dispatch(&mut host, "/resume path-style-lookup"));
                let (id, loaded) = host.resumed.as_ref().expect("resolved session");
                assert_eq!(id, "path-style-lookup");
                assert_eq!(loaded.state.cwd, raw);
                assert_eq!(loaded.state.name, "raw identity");
            }
        });
    }

    #[test]
    fn cwd_path_style_preserves_targets() {
        with_isolated_config(async {
            let dir = tempfile::tempdir().unwrap();
            let here = dir.path().join("here");
            let target = dir.path().join(if cfg!(unix) {
                r"literal\name"
            } else {
                "target"
            });
            std::fs::create_dir_all(&here).unwrap();
            std::fs::create_dir_all(&target).unwrap();
            for style in [true, false] {
                let mut host = TestHost::new(here.clone());
                host.unix_style_paths = style;
                assert!(dispatch(&mut host, "/cwd"));
                assert_eq!(
                    host.info_log.last().unwrap(),
                    &format!("cwd: {}", hrdr_tools::display_path(&here, style))
                );
                let missing = here.join("missing/child");
                assert!(dispatch(&mut host, "/cwd missing/child"));
                assert_eq!(
                    host.info_log.last().unwrap(),
                    &format!(
                        "not a directory: {}",
                        hrdr_tools::display_path(&missing, style)
                    )
                );
                let untrusted = dir.path().join(format!("untrusted-{style}"));
                std::fs::create_dir(&untrusted).unwrap();
                assert!(dispatch(
                    &mut host,
                    &format!("/cwd {}", untrusted.display())
                ));
                assert!(host.info_log.last().unwrap().starts_with(&format!(
                    "not a trusted directory: {} —",
                    hrdr_tools::display_path(
                        &hrdr_tools::canonical_cwd(&untrusted).unwrap(),
                        style
                    )
                )));
                assert_eq!(host.cwd, here);
                hrdr_agent::trust::trust(&target, style).unwrap();
                assert!(dispatch(&mut host, &format!("/cwd {}", target.display())));
                let raw = hrdr_tools::canonical_cwd(&target).unwrap();
                assert_eq!(
                    host.info_log.last().unwrap(),
                    &format!("cwd → {}", hrdr_tools::display_path(&raw, style))
                );
                assert_eq!(host.cwd, raw);
                assert_eq!(host.agent.lock().await.cwd(), raw);
            }
        });
    }

    /// `/status` names the sandbox mode the viewed agent's tools run under —
    /// every mode gets the line, jail included.
    #[tokio::test]
    async fn status_line_names_the_sandbox_mode() {
        let mut host = TestHost::new(std::path::PathBuf::from("."));
        let mode = host.agent.sandbox_policy().mode.as_str();
        assert!(dispatch(&mut host, "/status"));
        settle(|| !host.async_log.lock().unwrap().is_empty()).await;
        let output = host.async_log.lock().unwrap().join("\n");
        assert!(
            output.contains(&format!("sandbox: {mode}")),
            "the mode line ({mode}):\n{output}"
        );
    }

    #[tokio::test]
    async fn status_path_style_uses_frontend_setting() {
        let cwd = std::path::PathBuf::from(
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .unwrap(),
        )
        .join(r"project\name");
        for style in [true, false] {
            let mut host = TestHost::new(cwd.clone());
            host.unix_style_paths = style;
            assert!(dispatch(&mut host, "/status"));
            settle(|| !host.async_log.lock().unwrap().is_empty()).await;
            let output = host.async_log.lock().unwrap().join("\n");
            let expected = hrdr_agent::display_dir_with_style(&cwd, style);
            assert!(expected.starts_with('~'));
            assert!(output.contains(&format!("cwd: {expected} (")), "{output}");
            assert_eq!(host.agent.lock().await.cwd(), cwd);
        }
    }

    #[tokio::test]
    async fn export_path_style_preserves_written_target() {
        for style in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut host = TestHost::new(dir.path().to_path_buf());
            host.unix_style_paths = style;
            let name = if cfg!(unix) {
                r"literal\export.md"
            } else {
                "export.md"
            };
            let target = dir.path().join(name);
            assert!(dispatch(&mut host, &format!("/export {name}")));
            settle(|| !host.async_log.lock().unwrap().is_empty()).await;
            let output = host.async_log.lock().unwrap().join("\n");
            assert!(
                output.starts_with(&format!(
                    "exported transcript to {} (",
                    hrdr_tools::display_path(&target, style)
                )),
                "{output}"
            );
            assert!(target.is_file());
        }
    }

    #[tokio::test]
    async fn export_overwrite_path_style_preserves_existing_bytes() {
        for style in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut host = TestHost::new(dir.path().to_path_buf());
            host.unix_style_paths = style;
            let name = if cfg!(unix) {
                r"literal\export.md"
            } else {
                "export.md"
            };
            let target = dir.path().join(name);
            let original = b"existing transcript\r\n\0\xff";
            std::fs::write(&target, original).unwrap();
            assert!(dispatch(&mut host, &format!("/export {name}")));
            settle(|| !host.async_log.lock().unwrap().is_empty()).await;
            assert_eq!(std::fs::read(&target).unwrap(), original);
            assert_eq!(
                *host.async_log.lock().unwrap(),
                vec![format!(
                    "export failed: refusing to overwrite existing file: {}",
                    hrdr_tools::display_path(&target, style)
                )]
            );
            if cfg!(unix) {
                assert!(!dir.path().join("literal/export.md").exists());
            }
        }
    }

    #[test]
    fn doctor_path_style_labels() {
        with_isolated_config(async {
            let dir = tempfile::tempdir().unwrap();
            for style in [true, false] {
                let mut host = TestHost::new(dir.path().to_path_buf());
                host.unix_style_paths = style;
                assert!(dispatch(&mut host, "/doctor"));
                let header = host.info_log.last().unwrap();
                assert!(
                    header.contains(&format!(
                        "cwd: {}\n",
                        hrdr_agent::display_dir_with_style(dir.path(), style)
                    )),
                    "{header}"
                );
                let config = hrdr_agent::config_file_path().unwrap();
                assert!(
                    header.contains(&format!(
                        "config: {}\n",
                        hrdr_tools::display_path(&config, style)
                    )),
                    "{header}"
                );
                settle(|| !host.async_log.lock().unwrap().is_empty()).await;
                let output = host.async_log.lock().unwrap().join("\n");
                let auth = hrdr_agent::auth_file_path().unwrap();
                assert!(
                    output.contains(&format!(
                        "auth: {} (",
                        hrdr_tools::display_path(&auth, style)
                    )),
                    "{output}"
                );
            }
        });
    }

    #[test]
    fn session_list_and_doctor_use_host_path_style() {
        hrdr_test_support::with_test_env(|tmp| {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let cwd = tmp.path().join(r"literal\session");
                let mut host = TestHost::new(cwd.clone());
                for style in [true, false] {
                    host.unix_style_paths = style;
                    host.begin_session_selector();
                    assert_eq!(
                        host.info_log.last().unwrap(),
                        &format!(
                            "no saved sessions in {}",
                            hrdr_tools::display_path(&crate::sessions_dir(), style)
                        )
                    );
                }
                let state = crate::SessionState {
                    name: "path-style".into(),
                    cwd: cwd.to_string_lossy().into_owned(),
                    messages: vec![hrdr_agent::Message::user("hi")],
                    ..Default::default()
                };
                crate::Session::new(state).save("path-style", true).unwrap();
                let path = crate::session_file_path(&cwd.to_string_lossy(), "path-style");
                let broken = path.parent().unwrap().join("broken.json");
                let json = r#"{"version":"C:\\reason\\unchanged"}"#;
                std::fs::write(&broken, json).unwrap();
                let reason = serde_json::from_str::<crate::Session>(json)
                    .unwrap_err()
                    .to_string();
                assert!(reason.contains(r"\\reason"));
                for style in [true, false, true] {
                    let error = format!(
                        "parsing {}: {reason}",
                        hrdr_tools::display_path(&broken, style)
                    );
                    assert_eq!(
                        crate::list_sessions(style)
                            .into_iter()
                            .find(|m| m.error.is_some())
                            .unwrap()
                            .error,
                        Some(error.clone())
                    );
                    host.unix_style_paths = style;
                    host.begin_session_selector();
                    assert!(
                        host.info_log
                            .last()
                            .unwrap()
                            .contains(&format!("broken — [unreadable: {error}]"))
                    );
                    assert!(host.info_log.last().unwrap().contains(&format!(
                        "path-style — path-style  [{}]",
                        hrdr_tools::display_path(&cwd, style)
                    )));
                    host.async_log.lock().unwrap().clear();
                    assert!(dispatch(&mut host, "/doctor"));
                    settle(|| !host.async_log.lock().unwrap().is_empty()).await;
                    let output = host.async_log.lock().unwrap().join("\n");
                    assert!(
                        output.contains(&format!(
                            "\n  {}: {error}",
                            hrdr_tools::display_path(&broken, style)
                        )),
                        "{output}"
                    );
                }
            });
        });
    }

    fn goal(content: &str) -> Option<hrdr_agent::Goal> {
        Some(hrdr_agent::Goal::new(content.to_string()))
    }

    /// `/goal <text>` sets the goal to the text — normalized as `goal_set`
    /// normalizes it, never reworded — and tells the agent once, the same way
    /// whether it is busy or idle.
    #[tokio::test]
    async fn goal_text_is_set_unreworded_and_the_agent_told_once_busy_or_idle() {
        for busy in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut host = TestHost::new(dir.path().to_path_buf());
            host.busy = busy;

            assert!(dispatch(&mut host, "/goal  keep releases GREEN, ok? "));

            assert_eq!(host.goal, goal("keep releases GREEN, ok?"), "busy: {busy}");
            assert_eq!(
                host.goal_notes,
                vec!["keep releases GREEN, ok?"],
                "busy: {busy}"
            );
            assert!(host.prompts.is_empty(), "no prompt: {:?}", host.prompts);
            assert_eq!(
                host.info_log.last().map(String::as_str),
                Some("goal set: keep releases GREEN, ok?")
            );
        }
    }

    /// A note the agent's queue refuses leaves the goal set, and the notice
    /// says why the agent was not told.
    #[tokio::test]
    async fn a_refused_goal_note_keeps_the_goal_and_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());
        host.refuse_goal_note = Some("the agent's queue is full".to_string());

        assert!(dispatch(&mut host, "/goal keep releases green"));

        assert_eq!(host.goal, goal("keep releases green"));
        assert_eq!(
            host.info_log.last().map(String::as_str),
            Some("goal set; the agent was not told: the agent's queue is full")
        );
    }

    /// The note's exact wording: it informs, with no instruction to the model.
    #[test]
    fn the_goal_note_says_only_that_the_user_set_the_goal() {
        assert_eq!(
            crate::goal_set_note("keep releases green"),
            "The user set the goal: keep releases green"
        );
    }

    /// Text that is empty once normalized sets nothing and sends nothing.
    #[tokio::test]
    async fn goal_text_with_nothing_left_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());

        assert!(dispatch(&mut host, "/goal \u{1b}"));

        assert_eq!(host.goal, None);
        assert!(host.goal_notes.is_empty());
        assert!(
            host.info_log
                .last()
                .is_some_and(|l| l.contains("the goal is empty")),
            "{:?}",
            host.info_log
        );
    }

    /// A bare `/goal` shows the goal in the popup, or says there is none, and
    /// never reaches the model.
    #[tokio::test]
    async fn bare_goal_shows_the_goal_or_says_there_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());

        assert!(dispatch(&mut host, "/goal"));
        assert!(host.popup_log.is_empty(), "{:?}", host.popup_log);
        assert_eq!(host.info_log.last().map(String::as_str), Some("no goal"));

        host.goal = goal("keep releases green");
        assert!(dispatch(&mut host, "/goal"));
        assert_eq!(
            host.popup_log.last().map(String::as_str),
            Some("goal — pending\n\n○ keep releases green")
        );
        assert_eq!(
            host.goal,
            goal("keep releases green"),
            "showing changes nothing"
        );
        assert!(host.prompts.is_empty(), "{:?}", host.prompts);
    }

    /// `pause`, `resume` and `clear` act on the goal with singular replies,
    /// with and without one set, and never start a turn.
    #[tokio::test]
    async fn goal_pause_resume_and_clear_act_on_the_goal() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());
        host.busy = true;
        let reply = |host: &mut TestHost, line: &str| {
            assert!(dispatch(host, line));
            host.info_log.last().cloned().unwrap_or_default()
        };

        assert_eq!(reply(&mut host, "/goal pause"), "no goal to pause");
        assert_eq!(reply(&mut host, "/goal resume"), "no paused goal");
        assert_eq!(reply(&mut host, "/goal clear"), "no goal to clear");
        assert_eq!(host.goal, None);

        host.goal = goal("keep releases green");
        assert_eq!(reply(&mut host, "/goal pause"), "goal paused");
        assert!(host.goal.as_ref().is_some_and(hrdr_agent::Goal::is_paused));
        assert_eq!(reply(&mut host, "/goal pause"), "goal already paused");
        assert_eq!(reply(&mut host, "/goal resume"), "goal resumed");
        assert!(host.goal.as_ref().is_some_and(hrdr_agent::Goal::is_active));
        assert_eq!(reply(&mut host, "/goal resume"), "goal already active");
        assert_eq!(reply(&mut host, "/goal clear"), "goal cleared");
        assert_eq!(host.goal, None);
        assert!(host.prompts.is_empty(), "{:?}", host.prompts);
    }

    /// `pause`, `resume` and `clear` are reserved, in any case: they are never
    /// goal text. Any other word, `read` included, is goal text.
    #[tokio::test]
    async fn the_reserved_words_are_not_goal_text() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());

        for word in ["pause", "resume", "clear", "PAUSE", " Clear "] {
            assert!(dispatch(&mut host, &format!("/goal {word}")));
            assert_eq!(host.goal, None, "`/goal {word}` set no goal");
        }
        assert!(host.goal_notes.is_empty());

        assert!(dispatch(&mut host, "/goal read"));
        assert_eq!(host.goal, goal("read"));
    }

    /// `/model` always opens the picker — an argument no longer switches
    /// directly (the picker's fuzzy filter covers that), so the displayed
    /// model must not change from dispatch alone.
    #[tokio::test]
    async fn model_opens_the_picker_and_ignores_arguments() {
        let mut host = TestHost::new(std::env::temp_dir());

        assert!(dispatch(&mut host, "/model other-model"));
        assert_eq!(
            host.model,
            "local://test-model".parse().unwrap(),
            "/model must not switch the model directly"
        );
        assert!(
            host.info_log
                .iter()
                .any(|l| l.contains("model selector isn't available")),
            "the default host reports the picker as unavailable: {:?}",
            host.info_log
        );
    }

    /// `/cwd` into a directory nobody has answered for is refused, and the
    /// session stays where it was.
    ///
    /// The gate that asks runs once, in `main`, before the first agent — so
    /// without this a session that answered for one directory could walk into a
    /// fresh checkout and read its `AGENTS.md` with the tool set the first
    /// directory earned.
    ///
    /// Runs under `with_isolated_config` because the trusted-folder store lives
    /// in `$XDG_DATA_HOME/hrdr`: a sibling test's env swap would otherwise move
    /// the store mid-test.
    #[test]
    fn cwd_refuses_a_directory_that_was_never_trusted() {
        with_isolated_config(async {
            let dir = tempfile::tempdir().unwrap();
            let here = dir.path().join("here");
            let elsewhere = dir.path().join("elsewhere");
            std::fs::create_dir_all(&here).unwrap();
            std::fs::create_dir_all(&elsewhere).unwrap();

            let mut host = TestHost::new(here.clone());
            assert!(dispatch(
                &mut host,
                &format!("/cwd {}", elsewhere.display())
            ));

            assert_eq!(host.cwd, here, "the session must not have moved");
            assert!(
                host.info_log
                    .iter()
                    .any(|l| l.contains("not a trusted directory")),
                "and it must say why: {:?}",
                host.info_log
            );
        });
    }

    /// A directory that *was* answered for is entered normally — the check is a
    /// gate, not a ban on `/cwd`.
    #[test]
    fn cwd_enters_a_trusted_directory() {
        with_isolated_config(async {
            let dir = tempfile::tempdir().unwrap();
            let here = dir.path().join("here");
            let target = dir.path().join("target");
            std::fs::create_dir_all(&here).unwrap();
            std::fs::create_dir_all(&target).unwrap();
            hrdr_agent::trust::trust(&target, true).expect("record the answer");

            let mut host = TestHost::new(here.clone());
            assert!(dispatch(&mut host, &format!("/cwd {}", target.display())));
            let raw = hrdr_tools::canonical_cwd(&target).unwrap();
            assert!(
            host.info_log
                .iter()
                .any(|l| l.contains(&format!("cwd → {}", hrdr_tools::display_path(&raw, true)))),
            "a trusted directory is reported at once: {:?}",
            host.info_log
        );
            assert!(
                !host.info_log.iter().any(|l| l.contains("not a trusted")),
                "and is not refused: {:?}",
                host.info_log
            );
            assert_eq!(
                host.agent.lock().await.cwd(),
                raw,
                "the agent has moved when dispatch returns"
            );
        });
    }

    /// A directory trusted for this process only (`--trust`/`--trust-always`)
    /// is entered too — `/cwd` agrees with the process's own answer.
    #[tokio::test]
    async fn cwd_enters_a_directory_trusted_for_this_process() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("here");
        let target = dir.path().join("target");
        std::fs::create_dir_all(&here).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        hrdr_agent::trust::trust_for_process(&target);

        let mut host = TestHost::new(here.clone());
        assert!(dispatch(&mut host, &format!("/cwd {}", target.display())));
        let raw = hrdr_tools::canonical_cwd(&target).unwrap();
        assert!(
            host.info_log.iter().any(|l| l.contains("cwd →")),
            "a process-trusted directory is reported at once: {:?}",
            host.info_log
        );
        assert!(
            !host.info_log.iter().any(|l| l.contains("not a trusted")),
            "a process-trusted directory is entered: {:?}",
            host.info_log
        );
        assert_eq!(
            host.agent.lock().await.cwd(),
            raw,
            "the agent has moved when dispatch returns"
        );
    }

    /// `/cwd` reports `cwd →` only after `set_cwd` has run: with the agent lock
    /// held, the chrome has moved but nothing is reported until the lock is
    /// released and the directory is changed.
    #[tokio::test]
    async fn cwd_reports_only_after_the_agent_moved() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("here");
        let target = dir.path().join("target");
        std::fs::create_dir_all(&here).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        // Process trust is enough here: the store is not the subject.
        hrdr_agent::trust::trust_for_process(&target);

        let mut host = TestHost::new(here.clone());
        let target = hrdr_tools::canonical_cwd(&target).unwrap();
        let agent = host.agent.clone();
        let guard = agent.lock().await;
        assert!(dispatch(&mut host, &format!("/cwd {}", target.display())));
        // Give the spawned task a real window to reach the lock: one that
        // reported without waiting would have posted its line by now.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(host.cwd, target, "the chrome moved at once");
        assert!(
            host.async_log.lock().unwrap().is_empty(),
            "no cwd → before the agent lock was released: {:?}",
            host.async_log.lock().unwrap()
        );
        assert!(
            !host.info_log.iter().any(|l| l.contains("cwd →")),
            "no synchronous cwd → either: {:?}",
            host.info_log
        );
        drop(guard);
        settle(|| {
            host.async_log
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("cwd →"))
        })
        .await;
        assert_eq!(host.agent.lock().await.cwd(), target);
    }

    /// `/paste` of an image path leaves the `@mention` that attaches it, however
    /// big the file is.
    ///
    /// There is no cap on this path at all — and deliberately so. The 100 KB
    /// [`crate::MAX_ATTACH_BYTES`] is a context-window guard for *inlined text*;
    /// an image's bytes never enter the text, and the ceiling that does apply to
    /// it (`max_attachment_bytes`) is enforced once, at the request gate, where
    /// the configured value is in scope. Refusing here would mean inventing a
    /// second number — and a 200 KB screenshot, which is simply what a screenshot
    /// weighs, silently refused by the wrong one.
    #[tokio::test]
    async fn paste_attaches_an_image_path_whatever_its_size() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(crate::MAX_ATTACH_BYTES * 2, 0);
        std::fs::write(root.join("big.png"), &png).unwrap();

        let mut host = TestHost::new(root.clone());
        host.clipboard = Some("big.png".to_string());
        assert!(dispatch(&mut host, "/paste"));
        assert_eq!(host.input, "@big.png ", "the mention lands in the input");
        assert!(
            host.info_log
                .iter()
                .any(|l| l.contains("attached @big.png")),
            "{:?}",
            host.info_log
        );

        // And that mention is what produces the attachment on the way out.
        let out = crate::expand_mentions_tracked(
            &hrdr_tools::SandboxPolicy::unconfined(),
            &host.input,
            &root,
            true,
        );
        assert_eq!(out.attachments().len(), 1, "over the text cap, still sent");
        assert_eq!(
            out.attachments()[0].media_type(),
            hrdr_tools::MediaType::Png
        );
    }

    /// A URL reaches the handler unchanged; a relative filesystem path is made
    /// absolute before the handler starts in the home directory, so it still
    /// names the same file.
    #[test]
    fn system_handler_target_is_left_a_url_and_made_absolute_as_a_path() {
        let url = Path::new("https://example.com/authorize?client_id=abc&state=xyz");
        assert_eq!(
            absolute_target(url).unwrap(),
            url,
            "an absolute URL is not resolved as a relative path"
        );
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file.txt");
        assert_eq!(
            absolute_target(&file).unwrap(),
            file,
            "an absolute path passes through"
        );
        let relative = Path::new("hrdr-relative-target-does-not-exist.txt");
        let made = absolute_target(relative).unwrap();
        assert!(made.is_absolute(), "{:?}", made);
        assert_eq!(made.file_name(), relative.file_name());
        assert_eq!(
            made,
            std::path::absolute(relative).unwrap(),
            "made absolute against the current directory"
        );
    }

    /// `cmd.exe` treats `&` as a command separator even when the argument
    /// itself isn't shell-quoted, so an OAuth URL's query string
    /// (`...&state=...`) would get truncated by `cmd /C start "" <url>` on
    /// Windows. Caret-escaping `&` makes `cmd` treat it as a literal
    /// character instead of an operator, so `start` receives the whole URL.
    #[test]
    fn windows_cmd_start_escapes_ampersand_in_oauth_url() {
        let url = "https://example.com/authorize?client_id=abc&state=xyz&scope=read+write";
        assert_eq!(
            windows_escape_for_cmd_start(url),
            "https://example.com/authorize?client_id=abc^&state=xyz^&scope=read+write"
        );
    }

    /// A URL/path with no `&` is passed through unchanged.
    #[test]
    fn windows_cmd_start_leaves_url_without_ampersand_untouched() {
        let url = "https://example.com/callback?code=abc123";
        assert_eq!(windows_escape_for_cmd_start(url), url);
    }

    /// `/cost` reports what the prompt cache did across the session — the
    /// figure that says whether caching is working, as opposed to a single
    /// call's fraction, which moves for reasons that have nothing to do with
    /// the cache (a compaction shrink stage rewrites the prompt; a retry warms
    /// it).
    ///
    /// And it says nothing at all when the endpoint reported nothing. A 0%
    /// there would read as "the cache stopped working", which is the one
    /// conclusion the line exists to support and would be wrong.
    #[test]
    fn cost_reports_the_sessions_prompt_cache_rate() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());

        assert!(dispatch(&mut host, "/cost"));
        let silent = host.popup_log.last().cloned().unwrap_or_default();
        assert!(silent.contains("session tokens:"), "{silent}");
        assert!(
            !silent.contains("prompt cache"),
            "an endpoint that reported nothing must not read as a rate: {silent}"
        );

        host.cache = Some((0.78, 120_000, 30_000));
        assert!(dispatch(&mut host, "/cost"));
        let measured = host.popup_log.last().cloned().unwrap_or_default();
        assert!(
            measured.contains("prompt cache: 78% read (120.0k), 30.0k written"),
            "{measured}"
        );
    }

    // ── dispatch contract ───────────────────────────────────────────────────

    /// Every command in the registry is recognized by `dispatch` — except the
    /// ones handled above it. A name that stops returning `true` here is an arm
    /// deleted, or a `return false` that slipped into a handler; a name added
    /// to `SLASH_COMMANDS` without an arm fails this test until it gets one.
    /// `tokio` because several arms post their output through spawned tasks.
    /// On a sub-agent's pane `/cwd` names that agent's directory, and moving
    /// is refused rather than moving the sub-agent while the session's chrome,
    /// file index and instructions follow the main agent.
    #[tokio::test]
    async fn cwd_on_a_sub_agent_pane_reports_it_and_refuses_to_move() {
        let main_dir = tempfile::tempdir().unwrap();
        let sub_dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(main_dir.path().to_path_buf());
        let sub = Agent::new(AgentConfig {
            cwd: sub_dir.path().to_path_buf(),
            model: "local://test-model".parse().unwrap(),
            ..Default::default()
        })
        .unwrap();
        let sub = hrdr_agent::AgentHandle::new(sub);
        host.sub_agent = Some(sub.clone());

        assert!(dispatch(&mut host, "/cwd"));
        let reported = host.info_log.last().unwrap().clone();
        assert!(
            reported.contains(&hrdr_tools::display_path(sub_dir.path(), true)),
            "{reported}"
        );

        assert!(dispatch(
            &mut host,
            &format!("/cwd {}", elsewhere.path().display())
        ));
        assert!(
            host.info_log
                .last()
                .unwrap()
                .contains("switch to the main pane"),
            "{:?}",
            host.info_log
        );
        assert_eq!(sub.lock().await.cwd(), sub_dir.path());

        // `/status` reports the same agent's directory beside its counts.
        assert!(dispatch(&mut host, "/status"));
        settle(|| !host.async_log.lock().unwrap().is_empty()).await;
        let status = host.async_log.lock().unwrap().join("\n");
        assert!(
            status.contains(&hrdr_agent::display_dir_with_style(sub_dir.path(), true)),
            "{status}"
        );
    }

    #[test]
    fn every_registered_command_is_recognized_by_dispatch() {
        with_isolated_config(async {
            let _guard = CONFIG_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let mut host = TestHost::new(dir.path().to_path_buf());

            // Handled above `dispatch`, not by it: the TUI intercepts find/next/prev,
            // the background list and the diagnostics page before falling through —
            // the registry those read belongs to the frontend, and `dispatch` has no
            // way to reach it — and `/exit` is the caller's (the frontend quits
            // rather than dispatching it). `dispatch` must NOT claim them.
            const HANDLED_ABOVE_DISPATCH: &[&str] = &[
                "/exit",
                "/find",
                "/next",
                "/prev",
                "/search",
                "/previous",
                "/background",
                "/errors",
                "/log",
                "/mode",
                "/acp",
                "/remote-control",
            ];

            for command in crate::SLASH_COMMANDS {
                let name = command.name;
                if name == "/statusbar" {
                    assert!(
                        CONFIG_LOCK.try_lock().is_err(),
                        "config-writing commands must hold CONFIG_LOCK"
                    );
                }
                if HANDLED_ABOVE_DISPATCH.contains(&name) {
                    assert!(
                        !dispatch(&mut host, name),
                        "{name} is handled above dispatch — a dispatch arm would claim it"
                    );
                } else {
                    assert!(
                        dispatch(&mut host, name),
                        "{name} must be recognized by dispatch"
                    );
                }
            }

            // Unknown input is the only other thing that returns false.
            assert!(!dispatch(&mut host, "/no-such-command"));
            assert!(!dispatch(&mut host, "not a command"));
            assert!(!dispatch(&mut host, ""));
        });
    }

    #[test]
    fn thinking_command_toggles_sets_and_rejects_bad_args() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());
        assert!(!host.thinking);

        // Bare `/thinking` toggles on.
        assert!(dispatch(&mut host, "/thinking"));
        assert!(host.thinking);
        assert_eq!(
            host.info_log.last().map(String::as_str),
            Some("thinking mode on")
        );

        // Bare `/thinking` toggles back off.
        assert!(dispatch(&mut host, "/thinking"));
        assert!(!host.thinking);
        assert_eq!(
            host.info_log.last().map(String::as_str),
            Some("thinking mode off")
        );

        // Explicit `on` / `off`.
        assert!(dispatch(&mut host, "/thinking on"));
        assert!(host.thinking);
        assert_eq!(
            host.info_log.last().map(String::as_str),
            Some("thinking mode on")
        );

        assert!(dispatch(&mut host, "/thinking off"));
        assert!(!host.thinking);
        assert_eq!(
            host.info_log.last().map(String::as_str),
            Some("thinking mode off")
        );

        // Invalid argument leaves state unchanged and reports usage.
        assert!(dispatch(&mut host, "/thinking maybe"));
        assert!(!host.thinking);
        assert_eq!(
            host.info_log.last().map(String::as_str),
            Some("usage: /thinking [on | off]")
        );
    }

    /// A command's NAME is case-insensitive; its ARGUMENT is left exactly as
    /// typed.
    ///
    /// The two halves used to disagree: `resolve_alias` folded case only to match
    /// its alias arms and returned the original spelling on fall-through, so
    /// `/RESET` arrived here as `new` and worked while `/Status` arrived as
    /// `Status` and fell out as an unknown command. Folding the argument too
    /// would be the opposite defect — a path, a session name and a model id all
    /// mean something different in lower case.
    #[tokio::test]
    async fn command_names_ignore_case_and_arguments_keep_theirs() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());

        // Canonical names (the half that did not work) and aliases (the half
        // that did), in several spellings.
        for name in ["/STATUS", "/Status", "/CWD", "/Help", "/RESET", "/Cd"] {
            assert!(dispatch(&mut host, name), "{name} must be recognized");
        }

        // The argument survives untouched: a session name …
        assert!(dispatch(&mut host, "/NEW ReleaseNotes"));
        assert!(
            host.info_log
                .last()
                .is_some_and(|l| l.contains("new session 'ReleaseNotes'")),
            "the session name must keep its case: {:?}",
            host.info_log
        );

        // … and a path, which `/cwd` echoes back when it does not exist.
        let missing = dir.path().join("MixedCase");
        assert!(dispatch(&mut host, &format!("/CWD {}", missing.display())));
        assert!(
            host.info_log
                .last()
                .is_some_and(|l| l.contains("not a directory") && l.contains("MixedCase")),
            "the path must keep its case: {:?}",
            host.info_log
        );
    }

    /// The busy guards fire — the "check that cannot fail" shape nothing else
    /// observes. `/cwd` (with an argument), `/init` and `/resume` (with an
    /// argument) are refused while a turn is running; `/compact` queues instead
    /// of starting, so the summary runs after the turn ends.
    #[test]
    fn busy_guards_fire_while_a_turn_is_running() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("here");
        std::fs::create_dir_all(&here).unwrap();
        let mut host = TestHost::new(here.clone());
        host.busy = true;

        // /cwd is refused: the cwd does not move, and it says why.
        assert!(dispatch(&mut host, &format!("/cwd {}", here.display())));
        assert_eq!(host.cwd, here, "a busy session must not /cwd");
        assert!(
            host.info_log.iter().any(|l| l.contains("busy")),
            "the refusal names it: {:?}",
            host.info_log
        );

        // /init is refused.
        assert!(dispatch(&mut host, "/init"));
        assert!(
            host.info_log
                .iter()
                .any(|l| l.contains("can't /init while a turn is running")),
            "{:?}",
            host.info_log
        );

        // /resume with an argument is refused.
        assert!(dispatch(&mut host, "/resume some-session"));
        assert!(
            host.info_log
                .iter()
                .any(|l| l.contains("interrupt it before /resume")),
            "{:?}",
            host.info_log
        );

        // /compact is queued, not started.
        assert!(dispatch(&mut host, "/compact"));
        assert!(
            host.started_compactions.is_empty(),
            "a busy session must not start a compaction"
        );
        assert_eq!(
            host.queued_compactions.len(),
            1,
            "a busy /compact is queued for after the turn"
        );
    }

    #[test]
    fn grill_me_without_topic_sends_hidden_interview_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());

        assert!(dispatch(&mut host, "/grill-me"));
        assert_eq!(host.info_log.len(), 1);
        assert!(
            host.info_log[0].contains("/grill-me") && host.info_log[0].contains("design interview"),
            "{:?}",
            host.info_log
        );
        assert_eq!(host.prompts.len(), 1);
        let (prompt, show_as_user) = &host.prompts[0];
        assert!(!show_as_user, "/grill-me prompt must be hidden like /init");
        assert!(prompt.contains(GRILL_ME_PROMPT), "{prompt}");
        assert!(prompt.contains("current conversation"), "{prompt}");
        assert!(!prompt.contains("Topic to grill me on:"), "{prompt}");
    }

    #[test]
    fn grill_me_with_topic_embeds_topic_in_prompt_and_notice() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());

        assert!(dispatch(&mut host, "/grill-me   vim mode keybindings  "));
        assert_eq!(host.info_log.len(), 1);
        assert!(
            host.info_log[0].contains("/grill-me")
                && host.info_log[0].contains("vim mode keybindings"),
            "{:?}",
            host.info_log
        );
        assert_eq!(host.prompts.len(), 1);
        let (prompt, show_as_user) = &host.prompts[0];
        assert!(!show_as_user, "/grill-me prompt must be hidden like /init");
        assert!(prompt.contains(GRILL_ME_PROMPT), "{prompt}");
        assert!(prompt.contains("Topic to grill me on:"), "{prompt}");
        assert!(prompt.contains("vim mode keybindings"), "{prompt}");
    }

    #[test]
    fn grill_me_with_whitespace_only_topic_takes_no_topic_path() {
        assert_eq!(grill_me_prompt("  \t "), grill_me_prompt(""));

        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());

        assert!(dispatch(&mut host, "/grill-me   "));
        assert_eq!(
            host.info_log,
            vec!["/grill-me — starting design interview…"]
        );
        assert_eq!(host.prompts.len(), 1);
        let (prompt, show_as_user) = &host.prompts[0];
        assert!(!show_as_user, "/grill-me prompt must be hidden like /init");
        assert_eq!(prompt, &grill_me_prompt(""));
    }

    #[test]
    fn grill_me_while_busy_refuses_without_sending_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());
        host.busy = true;

        assert!(dispatch(&mut host, "/grill-me auth redesign"));
        assert!(
            host.prompts.is_empty(),
            "a busy session must not send the /grill-me prompt"
        );
        assert!(
            host.info_log
                .iter()
                .any(|l| l.contains("can't /grill-me while a turn is running")),
            "{:?}",
            host.info_log
        );
    }

    // ── /temp, /export, /effort, /doctor, /login, /commands ──────────────────

    /// Serializes the config-mutating dispatch tests against each other, and lets
    /// `every_registered_command_is_recognized_by_dispatch` assert its command
    /// walk holds it. Each test also runs under `with_isolated_config`, so its
    /// `config.toml` is private to it.
    static CONFIG_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

    /// The isolated config file `persist_setting` writes, as text ("" when
    /// nothing has been written yet).
    fn config_contents() -> String {
        let path = hrdr_agent::config_file_path().expect("the sandbox ctor set HOME");
        std::fs::read_to_string(path).unwrap_or_default()
    }

    /// How long [`settle`] waits for its condition before failing the test.
    /// Generous on purpose: it only bounds a hang, and a slow CI runner must
    /// not turn into a failure.
    const SETTLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
    /// How often [`settle`] re-checks its condition.
    const SETTLE_POLL: std::time::Duration = std::time::Duration::from_millis(10);

    /// Yield until `cond` holds, letting spawned-task effects (agent
    /// mutations, posted lines, file writes) land before asserting. Panics,
    /// naming the caller, when it still does not hold after
    /// [`SETTLE_TIMEOUT`]: returning quietly would leave the next assertion
    /// to fail on an empty value with nothing saying the wait ran out.
    #[track_caller]
    fn settle(cond: impl Fn() -> bool) -> impl std::future::Future<Output = ()> {
        let caller = std::panic::Location::caller();
        async move {
            let deadline = tokio::time::Instant::now() + SETTLE_TIMEOUT;
            while !cond() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "settle at {caller}: condition still false after {SETTLE_TIMEOUT:?}"
                );
                tokio::time::sleep(SETTLE_POLL).await;
            }
        }
    }

    /// Seed the host's agent with a user/assistant exchange so the export
    /// formats have something to render.
    async fn seed_messages(host: &TestHost) {
        let mut a = host.agent.lock().await;
        a.set_messages(vec![
            hrdr_agent::Message::user("hello"),
            hrdr_agent::Message::assistant("hi there"),
        ]);
    }

    /// `/temp` accepts only finite values in `0.0..=2.0`. A NaN, an infinity,
    /// an out-of-range number, or a parse error is refused with the usage line
    /// — and nothing lands in the agent or the config file.
    #[test]
    fn temp_rejects_invalid_values_without_persisting() {
        with_isolated_config(async {
            let _guard = CONFIG_LOCK.lock().await;
            hrdr_agent::remove_setting("temperature", false).expect("clean slate");
            for bad in ["nan", "inf", "5", "-1", "1e40"] {
                let dir = tempfile::tempdir().unwrap();
                let mut host = TestHost::new(dir.path().to_path_buf());
                assert!(dispatch(&mut host, &format!("/temp {bad}")), "{bad}");
                assert!(
                    host.info_log
                        .iter()
                        .any(|l| l.contains("usage: /temp <0-2> | default")),
                    "/temp {bad}: {:?}",
                    host.info_log
                );
                assert_eq!(
                    host.agent.lock().await.temperature(),
                    None,
                    "/temp {bad} must not set the temperature"
                );
            }
            assert!(
                !config_contents().contains("temperature"),
                "no temperature key may land in the config: {:?}",
                config_contents()
            );
        });
    }

    /// `/temp 0.7` applies the value to the agent (in the spawned task — yield
    /// first) and persists it to the config file.
    #[test]
    fn temp_valid_value_persists_and_applies() {
        with_isolated_config(async {
            let _guard = CONFIG_LOCK.lock().await;
            hrdr_agent::remove_setting("temperature", false).expect("clean slate");
            let dir = tempfile::tempdir().unwrap();
            let mut host = TestHost::new(dir.path().to_path_buf());

            assert!(dispatch(&mut host, "/temp 0.7"));
            settle(|| {
                host.agent
                    .try_lock()
                    .is_some_and(|a| a.temperature() == Some(0.7))
            })
            .await;
            assert_eq!(host.agent.lock().await.temperature(), Some(0.7));
            // `persist_setting` stores `t as f64` for an `f32` input, so the value
            // on disk is the widened f32 representation, not the decimal literal.
            let cfg = toml::from_str::<toml::Value>(&config_contents()).expect("valid TOML");
            assert_eq!(
                cfg.get("temperature").and_then(|v| v.as_float()),
                Some(0.7f32 as f64),
                "{:?}",
                config_contents()
            );
            hrdr_agent::remove_setting("temperature", false).expect("cleanup");
        });
    }

    /// `/temp default` clears a set value: the agent goes back to `None` and
    /// the `temperature` key leaves the config file.
    #[test]
    fn temp_default_clears_the_override() {
        with_isolated_config(async {
            let _guard = CONFIG_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let mut host = TestHost::new(dir.path().to_path_buf());

            // Set a value first so the clear has something to undo.
            assert!(dispatch(&mut host, "/temp 0.5"));
            settle(|| {
                host.agent
                    .try_lock()
                    .is_some_and(|a| a.temperature() == Some(0.5))
            })
            .await;

            assert!(dispatch(&mut host, "/temp default"));
            settle(|| {
                host.agent
                    .try_lock()
                    .is_some_and(|a| a.temperature().is_none())
            })
            .await;
            assert!(
                !config_contents().contains("temperature"),
                "the key must be removed: {:?}",
                config_contents()
            );
        });
    }

    /// A file named `*.json` is exported as JSON even without the flag.
    #[tokio::test]
    async fn export_writes_json_when_the_file_is_named_json() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());
        seed_messages(&host).await;

        assert!(dispatch(&mut host, "/export out.json"));
        settle(|| !host.async_log.lock().unwrap().is_empty()).await;
        let text = std::fs::read_to_string(dir.path().join("out.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert!(v.is_array(), "expected a JSON array, got: {text}");
    }

    /// A plain name is exported as Markdown.
    #[tokio::test]
    async fn export_writes_markdown_without_the_flag() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());
        seed_messages(&host).await;

        assert!(dispatch(&mut host, "/export out.md"));
        settle(|| !host.async_log.lock().unwrap().is_empty()).await;
        let text = std::fs::read_to_string(dir.path().join("out.md")).unwrap();
        assert!(
            text.starts_with("## User"),
            "expected markdown, got: {text}"
        );
    }

    /// `--json` forces JSON even for a file with no extension.
    #[tokio::test]
    async fn export_flag_forces_json_even_without_an_extension() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());
        seed_messages(&host).await;

        assert!(dispatch(&mut host, "/export --json out"));
        settle(|| !host.async_log.lock().unwrap().is_empty()).await;
        let text = std::fs::read_to_string(dir.path().join("out")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert!(v.is_array(), "expected a JSON array, got: {text}");
    }

    /// An existing file is refused, never overwritten, and the error names it.
    #[tokio::test]
    async fn export_refuses_to_overwrite_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());
        seed_messages(&host).await;
        std::fs::write(dir.path().join("out.md"), "original").unwrap();

        assert!(dispatch(&mut host, "/export out.md"));
        settle(|| !host.async_log.lock().unwrap().is_empty()).await;
        assert!(
            host.async_log
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("refusing to overwrite existing file")),
            "{:?}",
            host.async_log.lock().unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("out.md")).unwrap(),
            "original",
            "the existing file must be left untouched"
        );
    }

    /// A second filename is refused with the usage line, and nothing is
    /// written.
    #[tokio::test]
    async fn export_rejects_extra_tokens_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());
        seed_messages(&host).await;

        assert!(dispatch(&mut host, "/export a.md b.md"));
        settle(|| !host.async_log.lock().unwrap().is_empty()).await;
        assert!(
            host.async_log
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("usage: /export [--json] <file>")),
            "{:?}",
            host.async_log.lock().unwrap()
        );
        assert!(!dir.path().join("a.md").exists(), "nothing may be written");
    }

    /// A hub-origin `/export` is refused in a jailed session and writes no file,
    /// while the local user's `/export` still works there and a hub-origin
    /// `/export` with a non-jailed agent proceeds.
    #[tokio::test]
    async fn hub_export_is_refused_in_a_jailed_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());
        let jailed = Agent::new(AgentConfig {
            cwd: dir.path().to_path_buf(),
            model: "local://test-model".parse().unwrap(),
            base_url: TEST_BASE_URL.to_string(),
            sandbox: hrdr_tools::SandboxMode::Jail,
            session_sandbox: hrdr_tools::SandboxMode::Jail,
            read_only: true,
            ..Default::default()
        })
        .unwrap();
        host.agent = hrdr_agent::AgentHandle::new(jailed);
        host.hub_origin = true;
        seed_messages(&host).await;

        assert!(dispatch(&mut host, "/export out.md"));
        assert!(
            host.info_log
                .iter()
                .any(|l| l.contains("/export") && l.contains("not available from the remote hub")),
            "{:?}",
            host.info_log
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            host.async_log.lock().unwrap().is_empty(),
            "no export task may run: {:?}",
            host.async_log.lock().unwrap()
        );
        assert!(
            !dir.path().join("out.md").exists(),
            "nothing may be written"
        );

        host.hub_origin = false;
        assert!(dispatch(&mut host, "/export local.md"));
        settle(|| !host.async_log.lock().unwrap().is_empty()).await;
        assert!(
            dir.path().join("local.md").exists(),
            "the local user's /export still writes in a jailed session"
        );

        let unjailed = Agent::new(AgentConfig {
            cwd: dir.path().to_path_buf(),
            model: "local://test-model".parse().unwrap(),
            base_url: TEST_BASE_URL.to_string(),
            sandbox: hrdr_tools::SandboxMode::Write,
            session_sandbox: hrdr_tools::SandboxMode::Write,
            ..Default::default()
        })
        .unwrap();
        host.agent = hrdr_agent::AgentHandle::new(unjailed);
        host.hub_origin = true;
        seed_messages(&host).await;

        assert!(dispatch(&mut host, "/export hub.md"));
        settle(|| {
            host.async_log
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("hub.md"))
        })
        .await;
        assert!(
            dir.path().join("hub.md").exists(),
            "a hub-origin /export with a non-jailed agent proceeds: {:?}",
            host.async_log.lock().unwrap()
        );
    }

    /// `/effort high` applies the level by value (the picker's own match rule)
    /// and persists it as the config default.
    #[test]
    fn effort_applies_a_valid_value() {
        with_isolated_config(async {
            let _guard = CONFIG_LOCK.lock().await;
            hrdr_agent::remove_setting("effort", false).expect("clean slate");
            let dir = tempfile::tempdir().unwrap();
            let mut host = TestHost::new(dir.path().to_path_buf());

            assert!(dispatch(&mut host, "/effort high"));
            assert!(
                host.info_log
                    .iter()
                    .any(|l| l.contains("effort → High (high)")),
                "{:?}",
                host.info_log
            );
            assert!(
                config_contents().contains("effort = \"high\""),
                "{:?}",
                config_contents()
            );
            hrdr_agent::remove_setting("effort", false).expect("cleanup");
        });
    }

    /// `/effort default` clears the override: the `effort` key leaves the
    /// config file.
    #[test]
    fn effort_default_clears_the_override() {
        with_isolated_config(async {
            let _guard = CONFIG_LOCK.lock().await;
            hrdr_agent::remove_setting("effort", false).expect("clean slate");
            let dir = tempfile::tempdir().unwrap();
            let mut host = TestHost::new(dir.path().to_path_buf());

            assert!(dispatch(&mut host, "/effort default"));
            assert!(
                host.info_log
                    .iter()
                    .any(|l| l.contains("effort → default (the model/provider default)")),
                "{:?}",
                host.info_log
            );
            assert!(
                !config_contents().contains("effort"),
                "{:?}",
                config_contents()
            );
        });
    }

    /// An unknown level is refused with a list of what IS available (the
    /// FALLBACK ladder for the local test model), and nothing is persisted.
    #[test]
    fn effort_unknown_value_lists_the_available_levels() {
        with_isolated_config(async {
            let _guard = CONFIG_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let mut host = TestHost::new(dir.path().to_path_buf());

            assert!(dispatch(&mut host, "/effort zzz"));
            assert!(
                host.info_log
                    .iter()
                    .any(|l| l.contains("unknown effort 'zzz'")),
                "{:?}",
                host.info_log
            );
            assert!(
                host.info_log
                    .iter()
                    .any(|l| l.contains("available: Default, High, Medium, Low, Minimal")),
                "{:?}",
                host.info_log
            );
            assert!(
                !config_contents().contains("effort"),
                "{:?}",
                config_contents()
            );
        });
    }

    /// `/doctor` keeps the filesystem probes (git, auth file) off the UI
    /// thread: the synchronous header is pure, and the spawned report carries
    /// the git/auth lines.
    #[tokio::test]
    async fn doctor_reports_not_a_repo_from_the_spawned_task() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());

        assert!(dispatch(&mut host, "/doctor"));
        // The synchronous header must not do the git walk itself.
        assert!(
            host.info_log
                .iter()
                .any(|l| l.contains("probing endpoint…")),
            "{:?}",
            host.info_log
        );
        assert!(
            !host.info_log.iter().any(|l| l.contains("branch:")),
            "the branch belongs to the spawned report, not the header: {:?}",
            host.info_log
        );
        settle(|| !host.async_log.lock().unwrap().is_empty()).await;
        let joined = host.async_log.lock().unwrap().join("\n");
        assert!(joined.contains("git: not a repo"), "{joined}");
        assert!(joined.contains("auth:"), "{joined}");
        // The probe stopped at the missing-key guard: nothing went on the wire.
        assert!(
            joined.contains("no API key configured for local"),
            "{joined}"
        );
    }

    /// Inside a real git repo the spawned report names the branch.
    #[tokio::test]
    async fn doctor_reports_the_branch_inside_a_git_repo() {
        let dir = tempfile::tempdir().unwrap();
        let out = std::process::Command::new("git")
            .args(["init"])
            .current_dir(dir.path())
            .output()
            .expect("git must be available to run this test");
        assert!(out.status.success(), "{out:?}");
        let mut host = TestHost::new(dir.path().to_path_buf());

        assert!(dispatch(&mut host, "/doctor"));
        settle(|| !host.async_log.lock().unwrap().is_empty()).await;
        let joined = host.async_log.lock().unwrap().join("\n");
        assert!(joined.contains("git: on branch"), "{joined}");
    }

    /// `/doctor` says the LSP layer is off because of jail when the effective
    /// mode is `jail`, even with `mode = "on"` configured.
    #[tokio::test]
    async fn doctor_says_lsp_is_off_because_of_jail() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());
        let jailed = Agent::new(AgentConfig {
            cwd: dir.path().to_path_buf(),
            model: "local://test-model".parse().unwrap(),
            base_url: TEST_BASE_URL.to_string(),
            sandbox: hrdr_tools::SandboxMode::Jail,
            session_sandbox: hrdr_tools::SandboxMode::Jail,
            read_only: true,
            lsp: hrdr_agent::LspMode::On,
            ..Default::default()
        })
        .unwrap();
        host.agent = hrdr_agent::AgentHandle::new(jailed);

        assert!(dispatch(&mut host, "/doctor"));
        settle(|| !host.async_log.lock().unwrap().is_empty()).await;
        let joined = host.async_log.lock().unwrap().join("\n");
        assert!(
            joined.contains("lsp: off (jail starts no language server)"),
            "{joined}"
        );
        assert!(!joined.contains("lsp: disabled"), "{joined}");
    }

    /// `/login <arg>` says the argument is unused but still opens the wizard.
    #[tokio::test]
    async fn login_with_an_argument_still_opens_the_wizard() {
        let mut host = TestHost::new(std::env::temp_dir());
        assert!(dispatch(&mut host, "/login foo"));
        assert!(
            host.info_log
                .iter()
                .any(|l| l.contains("/login takes no argument")),
            "{:?}",
            host.info_log
        );
        // The wizard still opened (the default host reports it unavailable).
        assert!(
            host.info_log
                .iter()
                .any(|l| l.contains("/login isn't available")),
            "{:?}",
            host.info_log
        );
    }

    /// `/commands <arg>` says the argument is unused but still opens the picker.
    #[tokio::test]
    async fn commands_with_an_argument_still_opens_the_picker() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());
        assert!(dispatch(&mut host, "/commands foo"));
        assert!(
            host.info_log
                .iter()
                .any(|l| l.contains("/commands takes no argument")),
            "{:?}",
            host.info_log
        );
        // The picker still opened (the default host lists the commands as text).
        assert!(
            host.info_log
                .iter()
                .any(|l| l.contains("commands and skills (invoke with :name")),
            "{:?}",
            host.info_log
        );
    }

    /// `/compact` with an idle agent starts a compaction, carrying the message
    /// after the command as the summary-steering instructions.
    #[tokio::test]
    async fn compact_idle_starts_with_instructions() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());
        assert!(dispatch(&mut host, "/compact keep the file paths"));
        assert_eq!(
            host.started_compactions,
            vec![Some("keep the file paths".to_string())]
        );
        assert!(host.queued_compactions.is_empty());
        assert!(
            host.info_log.is_empty(),
            "no busy refusal when idle: {:?}",
            host.info_log
        );
    }

    /// `/compact` while the agent is mid-turn is QUEUED, not refused and not
    /// started — it runs after the turn ends, so it never reaches the model
    /// like a steer.
    #[tokio::test]
    async fn compact_while_busy_is_queued_not_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());
        host.busy = true;
        assert!(dispatch(&mut host, "/compact drop the build details"));
        assert_eq!(
            host.queued_compactions,
            vec![Some("drop the build details".to_string())]
        );
        assert!(host.started_compactions.is_empty());
        assert!(
            host.info_log.iter().all(|l| !l.contains("busy")),
            "no busy-guard refusal — the request queues: {:?}",
            host.info_log
        );
    }

    /// A bare `/compact` with no message carries `None` instructions either way.
    #[tokio::test]
    async fn compact_without_a_message_carries_none() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = TestHost::new(dir.path().to_path_buf());
        assert!(dispatch(&mut host, "/compact"));
        assert_eq!(host.started_compactions, vec![None]);
        assert!(host.queued_compactions.is_empty());
    }
}
