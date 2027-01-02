//! The detached sub-agent run: spawning it, and the retained worker task that
//! drives and settles it.

use super::*;
use hrdr_transcript::ERROR_NOTICE_MARKER;

/// A reply text that makes a run panic, for the tests of what a panic leaves.
#[cfg(test)]
pub(crate) const PANIC_FOR_TEST: &str = "panic-for-test";

/// Close out one stretch of a delegated run: write the agent's model-facing
/// snapshot, then the transcript's terminal frames (`Error` when the turn failed,
/// then `End`).
///
/// Every exit of the delegation loop takes it — a settle, a failed turn, and a run
/// whose registry entry was released underneath it (`TurnEnd::Gone`) — so no exit
/// can leave a transcript open or a snapshot unwritten.
async fn close_run_stretch(
    (live, live_key): (&AgentRegistry, u64),
    sub: &AgentHandle,
    snapshot: &RunSnapshot,
    usage: AgentUsage,
    transcript: Option<&Arc<Mutex<transcript_log::TranscriptLog>>>,
    turn: &anyhow::Result<()>,
    bytes: usize,
) {
    // Written from the agent's then settled history: the closing assistant text
    // lands AFTER the last `History` event, so only the settled agent's final
    // messages hold it — the method the session agent's autosave uses.
    if snapshot.path.is_some() {
        // The generation is taken with the agent still held, so generations
        // run in the order the states were read.
        let (state, ticket, mark) = {
            let agent = sub.lock().await;
            let mark = Mark::of(sub, &agent, &usage);
            (agent.run_state(), snapshot.writes.ticket(), mark)
        };
        // Off the runtime's threads: a large state takes a while to serialize
        // and sync to disk.
        let writer = snapshot.clone();
        let saved = tokio::task::spawn_blocking(move || writer.save(ticket, state, usage))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|saved| saved);
        if saved.is_ok() {
            snapshot.writes.wrote(ticket, mark);
        }
        if let Err(e) = saved {
            let notice = format!("this run's state could not be saved: {e:#}");
            // Logged as well: a run released under its turn has no entry left
            // to carry the notice.
            tracing::warn!("{}: {notice}", snapshot.name);
            live.record(live_key, AgentEvent::Notice(notice));
        }
    }
    if let Some(ts) = transcript
        && let Ok(mut t) = ts.lock()
    {
        // The transcript is the durable full record — its byte count is the whole
        // prose stream of this stretch, not the (possibly narrower) report
        // delivered to the parent.
        if let Err(e) = turn {
            t.write_framing(&transcript_log::Record::Error {
                msg: format!("{e:#}"),
                ts: hrdr_tools::unix_now(),
            });
        }
        t.write_framing(&transcript_log::Record::End {
            status: if turn.is_ok() {
                transcript_log::EndStatus::Ok
            } else {
                transcript_log::EndStatus::Failed
            },
            bytes,
            ts: hrdr_tools::unix_now(),
        });
    }
}

/// Wait for a prompt to settled run `key` and get its agent, loading it again
/// if it was unloaded. `None` when the run was released while waiting.
///
/// A load that fails keeps the prompt queued, tells the parent why, and is tried
/// again at the next prompt.
async fn next_prompt(
    live: &AgentRegistry,
    key: u64,
    notify: &tokio::sync::Notify,
    reg: &Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    id: u64,
    read_only: bool,
) -> Option<AgentHandle> {
    loop {
        if !live.await_steer(key, notify).await {
            return None;
        }
        // Take the wake of the prompts already queued, so that after a failed
        // load only a newer one wakes the wait below.
        let _ = notify.notified().now_or_never();
        let loader = live.clone();
        let loaded = tokio::task::spawn_blocking(move || loader.load(key))
            .await
            .map_err(|e| e.to_string())
            .and_then(|loaded| loaded);
        match loaded {
            Ok(agent) => return Some(agent),
            Err(reason) => {
                live.record_live_notice(
                    key,
                    &format!("{ERROR_NOTICE_MARKER}this run could not be loaded: {reason}"),
                );
                publish_background_report(
                    reg,
                    id,
                    format!(
                        "(background task could not be loaded again: {reason}. Your message is \
                         still queued: send another to try again.)"
                    ),
                    read_only,
                );
                notify.notified().await;
            }
        }
    }
}

/// What an `agent` call gets when its conversation is gone.
pub(super) const SPAWN_REFUSED: &str =
    "not started: the conversation this call belongs to was cleared, or its agent replaced";

#[allow(clippy::too_many_arguments)]
pub(super) async fn spawn_background(
    parent_cwd: PathBuf,
    cfg: AgentConfig,
    relative_cwd: SessionRelativePath,
    prompt: String,
    attachments: Vec<hrdr_llm::media::Attachment>,
    label: String,
    profile: Option<String>,
    tool_id: Option<String>,
    slot: SubagentSlot,
    slots: Arc<SubagentSlots>,
    cap: Option<usize>,
    registry: &Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    handles: &BgHandles,
    cost_total: Arc<std::sync::Mutex<f64>>,
    cost_partial: Arc<std::sync::atomic::AtomicBool>,
    lsp: Option<Arc<hrdr_tools::LspRegistry>>,
    transcript_dir: ChildDirCell,
    live: AgentRegistry,
    builtin_prisoner: bool,
    gate: hrdr_tools::BackgroundGate,
    same_tree: bool,
) -> Result<String> {
    // The `agent` call of a conversation cleared or an agent replaced starts no
    // sub-agent.
    if gate.is_closed() {
        anyhow::bail!(SPAWN_REFUSED);
    }
    let tool_id_for_live = tool_id.clone();
    let label_for_live = label.clone();
    let model_for_live = cfg.model.model().to_string();
    let provider_for_live = Some(cfg.model.provider().to_string());
    let base_url_for_live = cfg.base_url.clone();
    // A task starts from zero. The context window is NOT seeded here — the agent
    // publishes its own the moment it attaches below, exactly as the session's
    // agent does.
    let usage_for_live = AgentUsage::default();
    // Read before `cfg` is moved into `Agent::new`, for the acknowledgement's
    // closing line about where this sub-agent's edits will land: the folder it
    // names when the run does not share the parent's tree.
    let cfg_read_only = cfg.read_only;
    let ack_cwd = (!same_tree).then(|| hrdr_tools::display_path(&cfg.cwd, cfg.unix_style_paths));
    // The capability this run counts against — the same one its own slot was
    // taken for, and the one a steered continuation re-takes below.
    let write_capable = !cfg_read_only;
    // The scope this run was spawned with, captured for its persisted pointer
    // (below) before `cfg` is moved: a resumed session rebuilds the run from
    // what it was actually given, never from a default. Canonical, including
    // when `cwd` was left out and came from the parent as given, so a restore
    // can tell the recorded folder from a link swapped into its place.
    let cfg_allowed_tools = cfg.allowed_tools.clone();
    // The record's folder: the resolved cwd in its plain spelling, or — a
    // spawn that set no resolved cwd — `canonicalize_nearest` put through
    // `plain_spelling` as well, so both spellings match: on Windows
    // `canonicalize_nearest` gives the `\\?\` form while the resolved cwd
    // is the plain one a process reports.
    let cfg_cwd = cfg
        .resolved_cwd
        .as_deref()
        .map(hrdr_tools::plain_spelling)
        .unwrap_or_else(|| hrdr_tools::plain_spelling(&hrdr_tools::canonicalize_nearest(&cfg.cwd)));
    // The tree this run counts its slot against: the slot's own key, taken
    // when the caller resolved the cwd — so a steered continuation re-takes
    // its slot by exactly the key the spawn used.
    let tree = slot.tree.clone();
    // The confinement this run will actually have, decided the same way
    // `Agent::new` decides it — from the config here, not read back off the built
    // agent. A `try_lock` on that agent can fail, and its fallback is the
    // unconfined default: a record that fails open describes a scope the run
    // never had.
    let cfg_sandbox = crate::config::effective_sandbox(cfg.sandbox, cfg.read_only);
    // What the run's record and snapshot take from `cfg`, captured before it
    // is moved into `Agent::new` below.
    let cfg_model = cfg.model.clone();
    let cfg_base_url = cfg.base_url.clone();
    let unix_style_paths = cfg.unix_style_paths;
    // What loading the run again derives its config from.
    let reload_cfg = cfg.clone();
    // Build and register synchronously so `session_message` can address the id as soon as
    // `task` returns; registration inside the spawned future races the caller.
    // Construction is synchronous fs/config work (profile resolution, commands
    // discovery, gate detection), so it runs on the blocking pool rather than
    // occupying a tokio worker. The parent waits for the ack either way — the
    // registration below still happens before the id is returned.
    let mut sub = tokio::task::spawn_blocking(move || Agent::new(cfg)).await??;
    // Again: building it takes a while. Nothing is minted or written yet.
    if gate.is_closed() {
        anyhow::bail!(SPAWN_REFUSED);
    }
    let parent_cost_total = Arc::clone(&cost_total);
    let parent_cost_partial = Arc::clone(&cost_partial);
    let parent_lsp = lsp.clone();
    sub.cost_total = cost_total;
    sub.cost_partial = cost_partial;
    // A jailed sub-agent (prisoner) must not inherit the parent's language
    // servers: its effective mode is jail, so it gets none.
    if cfg_sandbox != hrdr_tools::SandboxMode::Jail {
        sub.ctx.lsp = lsp;
    }
    // Mint the run's id and open its durable transcript under the same number,
    // so `task#N`, the registry key and the `NNN-` file are one id. The
    // transcript is opened before anything is registered so a clone can ride on
    // the live-registry entry (from where `record` writes every event — the
    // delegated run AND any later steered turn) and its path can go onto the
    // background-task row as a `task_output` fallback. `None` when it could not
    // be opened (no session dir yet, or an unwritable one) — best-effort, like
    // every transcript write.
    let child_dir = resolve_child_dir(&transcript_dir);
    let (id, transcript_stem, transcript) = mint_subagent_run(
        &live.ids(),
        child_dir.as_ref().map(ChildTranscriptDir::dir),
        &label,
    );
    let transcript: Option<Arc<Mutex<transcript_log::TranscriptLog>>> =
        transcript.map(|t| Arc::new(Mutex::new(t)));
    let header = format!("↳ task#{id} ({model_for_live}): {label}");
    // The run's registry key is its id: one number for the pane and the model.
    let live_key = id;
    // A batch of sub-agents spawned in one tick takes rising stagger slots so
    // their first requests to a limited provider do not go out together; a
    // provider with no limit returns zero and this run starts at once.
    let stagger = sub.client.provider_gate().spawn_stagger();
    register_subagent_peer_tools(&mut sub, live.clone(), live_key);
    let mailbox = Mailbox::new();
    let sub = AgentHandle::new(sub);
    let transcript_path = transcript
        .as_ref()
        .and_then(|ts| ts.lock().ok().map(|g| g.path().to_path_buf()));
    // What takes the run back if a stop lands before it is published.
    let discarded = sub.clone();
    // The durable identity is the id minted above, always present for a
    // sub-agent run even when there is no transcript directory.
    live.register(AgentEntry {
        key: live_key,
        bg_id: Some(id),
        tool_id: tool_id_for_live,
        label: label_for_live,
        profile: profile.clone(),
        model: model_for_live.clone(),
        provider: provider_for_live,
        base_url: base_url_for_live,
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        // The sub-agent's own confinement — a jailed delegation is confined,
        // and the badge must say so rather than mirror the parent's mode.
        sandbox: cfg_sandbox,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: usage_for_live,
        events: registry::event_log(),
        stamp: sub.stamp_source(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: TurnStats::default(),
        agent: AgentState::Loaded(sub.clone()),
        mailbox: Arc::clone(&mailbox),
        running: true,
        compacting: false,
        done: false,
        delivered: false,
        pinned: false,
        // Every event `record`ed against this agent is appended here — its
        // delegated run below, and any steered turn driven later via
        // `send_prompt`, which also goes through `record`. The framing
        // (`Start`/`End`/`Error`) is written directly, from this scope.
        transcript: transcript.clone(),
        // The run's durable identity, so a saved pointer for this same run is not
        // restored beside it after an adopt.
        transcript_dir: child_dir.clone(),
        transcript_stem: Some(transcript_stem.clone()),
        // A spawned run is live, not restored.
        restored: None,
        retention: Default::default(),
        peer_access: false,
        residency: None,
    });
    let reload_parent = super::reload::RunParent {
        cfg: reload_cfg,
        resolved_cwd: parent_cwd.clone(),
        cwd: parent_cwd,
        cost_total: Arc::clone(&parent_cost_total),
        cost_partial: Arc::clone(&parent_cost_partial),
        lsp: parent_lsp,
    };
    // Now that its entry exists, let the agent publish into it: the model,
    // provider, endpoint, effort and context window it is *actually* on, from the
    // agent itself. Attaching before registering published into nothing (a
    // `update` on an absent key is a no-op), which is why this path used to
    // pre-compute a window for the entry by hand.
    //
    // Nothing else holds the lock yet — the run task below is not spawned — so the
    // `try_lock` cannot fail; it is used only because this function is sync.
    if let Some(mut g) = sub.try_lock() {
        g.attach_live(live.clone(), live_key);
    }
    // The agent's `SessionState` snapshot lives next to its `.jsonl` crash-trail:
    // the sibling `<stem>.json`. No transcript dir (best-effort, same rule the
    // jsonl uses) means no snapshot. This is the resumable/revivable artifact; the
    // jsonl stays as the fine-grained record.
    let snapshot = RunSnapshot {
        path: transcript_path.as_ref().map(|p| p.with_extension("json")),
        // The label names the snapshot's session (auto-derived, never user-named).
        name: label.clone(),
        profile: profile.clone(),
        cwd: cfg_cwd.display().to_string(),
        unix_style_paths,
        writes: Default::default(),
    };
    // Record the durable pointer for this run, so a save carries it and a resume
    // can find the transcript again. The dir + stem is the run's identity across
    // processes; a run with no transcript has no pointer to record, and the
    // background-task row (whose notice still covers it) is all that describes it.
    if let Some(dir) = child_dir.as_ref()
        && transcript_path.is_some()
    {
        let record = crate::PersistedSubagentRun {
            spawn_bg_id: id,
            label: label.clone(),
            profile: profile.clone(),
            transcript_dir: dir.relative().clone(),
            transcript_stem: transcript_stem.to_string(),
            model: cfg_model,
            base_url: cfg_base_url,
            cwd: relative_cwd,
            read_only: cfg_read_only,
            allowed_tools: cfg_allowed_tools,
            sandbox: cfg_sandbox,
            builtin_prisoner: Some(builtin_prisoner),
            unix_style_paths,
            finished_at: None,
            released: false,
            legacy_paths: crate::LegacyRunPaths::default(),
        };
        live.record_subagent_run(record.clone());
        let residency = Residency::new(
            reload_parent,
            record,
            Some(dir),
            snapshot.clone(),
            cfg_sandbox,
            cfg_read_only,
        );
        live.update(live_key, |e| e.residency = residency);
    }
    // The run's opening message, whole: the brief plus whatever images or PDFs
    // the delegating agent attached to it, labelled so the sub-agent can tell
    // which file each one is. Built once here so the transcript's `Start` frame
    // records the same text the model is actually handed.
    let opening = crate::Steer::plain(prompt).with_labelled_attachments(attachments);
    // The `Start` frame is written synchronously here, BEFORE the run task is
    // spawned, so it precedes every event `record` appends for the run.
    if let Some(ts) = &transcript
        && let Ok(mut t) = ts.lock()
    {
        t.write_framing(&transcript_log::Record::Start {
            model: model_for_live.clone(),
            label: label.clone(),
            prompt: opening.sent.clone(),
            ts: hrdr_tools::unix_now(),
            attachments: Vec::new(),
        });
    }
    let identity = child_dir
        .as_ref()
        .map(|dir| (dir.relative().clone(), transcript_stem.to_string()));
    let take_back = || {
        // The stop may have read the sub-agents' lists before this one's was
        // among them.
        discarded.retire_background_work();
        live.discard_spawned_run(id, identity.as_ref());
        // Best-effort: nothing lists a file left behind.
        if let Some(path) = &transcript_path {
            let _ = std::fs::remove_file(path);
        }
    };
    let Some(publication) = register_background_task(
        registry,
        handles,
        &gate,
        hrdr_tools::BackgroundTask {
            id,
            kind: hrdr_tools::BackgroundKind::Task,
            tool_id,
            label: label.clone(),
            log: header,
            done: false,
            result: None,
            delivered: false,
            cancelled: false,
            ..Default::default()
        },
    ) else {
        // Closed before its file goes, as Windows asks.
        drop(transcript);
        take_back();
        anyhow::bail!(SPAWN_REFUSED);
    };
    let ts_outer = transcript.clone();
    let reg_done = registry.clone();
    let live_done = live.clone();
    let handle = spawn_retained_worker(
        &tokio::runtime::Handle::current(),
        id,
        live_key,
        mailbox,
        snapshot,
        transcript,
        ts_outer,
        cfg_read_only,
        write_capable,
        slots,
        cap,
        tree,
        registry.clone(),
        reg_done,
        live.clone(),
        live_done,
        WorkerStart::Fresh {
            slot,
            opening,
            stagger,
        },
    );
    publication.publish(id, handle);
    // A stop that landed since the row went in: the gate moves before a stop
    // drains the handles, so this run is either drained or seen here.
    if gate.is_closed() {
        for (_, worker) in lock_task_handles(handles, id).extract_if(.., |(i, _)| *i == id) {
            worker.abort();
        }
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|t| t.id != id);
        take_back();
        anyhow::bail!(SPAWN_REFUSED);
    }
    // True for both cases: a run that shares the parent's tree says so in the
    // second person; any other tree is named, because "your working directory"
    // would be false there — its edits land in that folder: committed there,
    // merged back only when it is a worktree of this repository.
    let isolation = if cfg_read_only {
        String::new()
    } else if let Some(folder) = &ack_cwd {
        format!(
            " It is write-capable and works in {folder} — its edits land there, not in your \
             tree: review them with `git diff` in that folder, then commit them there, and merge \
             them if it is a worktree of your repository."
        )
    } else {
        " It is write-capable and works in YOUR working directory — its edits land in your \
         tree directly, so there is nothing to merge; review them with `git diff` when it \
         reports back."
            .to_string()
    };
    Ok(format!(
        "Started background task #{id} ({label}) — it runs concurrently in the background. \
         You will be woken automatically when it finishes; do not continue working until its \
         result is reviewed. End your turn once you have spawned everything you mean to run \
         in parallel.{isolation}"
    ))
}

pub(super) enum WorkerStart {
    /// A freshly spawned run: already holds a concurrency slot and runs its
    /// opening brief first.
    Fresh {
        slot: SubagentSlot,
        opening: crate::Steer,
        /// The fan-out stagger this spawn took from its provider's gate:
        /// slept before the first request, so a batch spawned in one tick does
        /// not hit a limited provider together. Zero for a provider with no
        /// limit.
        stagger: std::time::Duration,
    },
    /// A restored run: already settled, starts lingering on `notify` until a
    /// steer arrives (at which point it acquires a slot and reopens).
    Restored { notify: Arc<tokio::sync::Notify> },
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_retained_worker(
    rt_handle: &tokio::runtime::Handle,
    id: u64,
    live_key: u64,
    mailbox: Arc<Mailbox>,
    snapshot: RunSnapshot,
    ts_inner: Option<Arc<Mutex<transcript_log::TranscriptLog>>>,
    ts_outer: Option<Arc<Mutex<transcript_log::TranscriptLog>>>,
    cfg_read_only: bool,
    write_capable: bool,
    slots: Arc<SubagentSlots>,
    cap: Option<usize>,
    tree: SlotTree,
    reg: Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    reg_done: Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    live: AgentRegistry,
    live_done: AgentRegistry,
    start: WorkerStart,
) -> tokio::task::JoinHandle<()> {
    let is_fresh = matches!(start, WorkerStart::Fresh { .. });
    // The inner task does the actual work; the outer task is the panic guard:
    // it always sets `done = true` + a result, even on panic.
    rt_handle.spawn(async move {
        // The cap slot is released at the first settle, not when this task ends:
        // a retained run is idle (its agent waiting for a prompt), so holding the
        // slot would keep a finished sub-agent counted as concurrent work for the
        // whole window and lock a cap-limited kind out of new spawns. A steered
        // continuation re-takes one before its turn starts — it is a live run
        // again, and it must not run beside a newly spawned one. On abort the
        // future is dropped and the slot with it.
        let mut slot: Option<SubagentSlot> = None;
        // Single task with catch_unwind so a panic sets done=true and writes a
        // terminal End event rather than crashing and leaving the registry entry
        // live forever. On abort the whole future is dropped — the slot and
        // RunGuard are released, and no stale result reaches the registry or
        // live-subagent store.
        let result = AssertUnwindSafe(async move {
            let mut out = String::new();
            // The contiguous assistant text since the last tool call — reset on
            // every `ToolStart`, appended on every `Text`. At the end of the run
            // this is the sub-agent's final report (its system prompt already
            // tells it that's the hand-off), as opposed to `out`, which is the
            // whole prose stream across every turn including interim narration
            // between tool calls. Only the report belongs in the parent's
            // context; `out` (and the durable transcript) still exist so a
            // run that ends mid-tool-call with no closing text has a fallback.
            let mut final_segment = String::new();
            // Whether a stretch's report has reached the row. An error the loop
            // itself publishes must not be reported again by the fail-once arm
            // below; one raised before the loop ever published (a refused opening
            // is the case) is.
            let mut published = false;
            let result: anyhow::Result<()> = async {
                let (mut run_guard, mut sub) = match start {
                    WorkerStart::Fresh {
                        slot: initial_slot,
                        opening,
                        stagger,
                    } => {
                        slot = Some(initial_slot);
                        // Hand the task to the agent as the turn's opening: enqueue it onto
                        // the very queue `run` drains. `run` pops it, emits `Steered`, and
                        // pushes it into history — so its record opens with the question and
                        // not just the answer, exactly as a steered follow-up turn does.
                        let generation = live.begin_turn(live_key);
                        // Refused only when the brief's own text is past the mailbox's
                        // byte bound (attachments are not counted) or when there is no
                        // live entry to send to. Failing the run says so; an opener-less
                        // turn would answer a question nobody received.
                        if live.enqueue(live_key, crate::Envelope::user(opening))
                            != crate::messaging::SendStatus::Accepted
                        {
                            return Err(anyhow::anyhow!(
                                "the task brief is too large for the sub-agent's message queue"
                            ));
                        }
                        // Only this fresh spawn's first request waits — a
                        // steered continuation is not part of a fan-out.
                        if !stagger.is_zero() {
                            tokio::time::sleep(stagger).await;
                        }
                        let sub = live.load(live_key).map_err(anyhow::Error::msg)?;
                        (RunGuard::new(live.clone(), live_key, generation), sub)
                    }
                    WorkerStart::Restored { notify } => {
                        let Some(sub) =
                            next_prompt(&live, live_key, &notify, &reg, id, cfg_read_only).await
                        else {
                            return Ok(());
                        };
                        let Some(fresh) = acquire_waiting(&slots, write_capable, cap, &tree).await
                        else {
                            return Ok(());
                        };
                        slot = Some(fresh);
                        if !live.reopen_retained(live_key) {
                            drop(slot.take());
                            return Ok(());
                        }
                        if let Ok(mut v) = reg.lock()
                            && let Some(t) = v.iter_mut().find(|t| t.id == id)
                        {
                            t.done = false;
                            t.finished_at = None;
                        }
                        let generation = live.begin_turn(live_key);
                        (RunGuard::new(live.clone(), live_key, generation), sub)
                    }
                };
                let usage_live = live.clone();
                loop {
                    // Locked for the turn, released between turns — so a retained
                    // run is not holding its `Agent` while it waits for a prompt.
                    let turn = {
                        let mut sub = sub.lock().await;
                        sub.run(Arc::clone(&mailbox), |ev| {
                            // Its run is recorded on its own entry — what it did and what it
                            // spent. This is the *only* way a background sub-agent's work
                            // reaches a frontend: its `task` call returned the instant it was
                            // spawned, so there is no live tool call left to stream through.
                            // `record` also appends the event to this agent's durable
                            // transcript (it holds the writer), so the jsonl is written
                            // exactly once, in order, here — and equally for a steered turn,
                            // which drives `record` through `send_prompt` instead. The
                            // `Start`/`End`/`Error` framing stays written directly, from the
                            // spawn scope, around this run.
                            let ev = usage_live.record(live_key, ev);
                            let chunk = match ev.event() {
                                AgentEvent::Text(t) => {
                                    #[cfg(test)]
                                    assert!(t != PANIC_FOR_TEST, "a test asked for a panic");
                                    out.push_str(t);
                                    final_segment.push_str(t);
                                    Some(t.clone())
                                }
                                AgentEvent::ToolStart { name, .. } => {
                                    // A new tool call starts a fresh segment — whatever
                                    // text preceded it was narration, not the report.
                                    final_segment.clear();
                                    Some(format!("\n· {name}"))
                                }
                                _ => None,
                            };
                            if let Some(c) = chunk
                                && let Ok(mut v) = reg.lock()
                                && let Some(t) = v.iter_mut().find(|t| t.id == id)
                            {
                                t.log.push_str(&c);
                            }
                        })
                        .await
                    };
                    // A steer that landed while the turn ran keeps the run going: the
                    // next `run` drains it as its opening, and the report is still owed
                    // once, at the settle — not per turn. Decided atomically under the
                    // entry lock, so a concurrent steer is never lost.
                    // Read before the settle decides anything: the entry is the only
                    // place this run's spend lives, and `close_run_stretch` below
                    // must not be handed a zero because the settle — `Gone`, or a
                    // concurrent prune — took the entry between the two.
                    let usage = live.usage(live_key).unwrap_or_default();
                    if let Err(error) = &turn {
                        // The run failed (e.g. the cost cap stopped it): put the
                        // error on the live entry the way `start_turn` does for the
                        // main turn, so the pane shows why instead of going quiet.
                        // Live only: `close_run_stretch` writes the durable
                        // `Record::Error` that replay folds into the same notice.
                        usage_live.record_live_notice(
                            live_key,
                            &format!("{ERROR_NOTICE_MARKER}{error:#}"),
                        );
                    }
                    let retained = match &turn {
                        Ok(()) => match live.continue_or_finish(live_key) {
                            TurnEnd::Continue => {
                                run_guard.begin_next_turn();
                                continue;
                            }
                            TurnEnd::Retained(notify) => Some(notify),
                            // The entry was released under the run. There is nobody
                            // left to hand this stretch to, but the transcript and
                            // snapshot still close like every other exit.
                            TurnEnd::Gone => {
                                close_run_stretch(
                                    (&usage_live, live_key),
                                    &sub,
                                    &snapshot,
                                    usage,
                                    ts_inner.as_ref(),
                                    &turn,
                                    out.len(),
                                )
                                .await;
                                // No settle of its own will ever stamp this row: the
                                // entry it was addressable through is gone, so the
                                // row has to be published here or it would sit at
                                // `done = false, result = None` for the rest of the
                                // session — never delivered, never pruned, and
                                // counted as running by every reader of the row.
                                publish_background_report(
                                    &reg,
                                    id,
                                    settled_report_text(&out, &final_segment),
                                    cfg_read_only,
                                );
                                break;
                            }
                        },
                        // A failed turn ends the run: there is no context left worth
                        // handing more work to.
                        Err(_) => None,
                    };
                    close_run_stretch(
                        (&usage_live, live_key),
                        &sub,
                        &snapshot,
                        usage,
                        ts_inner.as_ref(),
                        &turn,
                        out.len(),
                    )
                    .await;
                    publish_background_report(
                        &reg,
                        id,
                        match &turn {
                            Ok(()) => settled_report_text(&out, &final_segment),
                            Err(e) => format!("(background task failed: {e})"),
                        },
                        cfg_read_only,
                    );
                    published = true;
                    out.clear();
                    final_segment.clear();
                    // The report is out and the agent is idle now, so it stops
                    // counting against the concurrency cap.
                    drop(slot.take());
                    // A failed turn ends the run: there is no context left worth
                    // handing more work to. Its report is already published.
                    turn?;
                    let Some(notify) = retained else {
                        break;
                    };
                    // The report is the parent's already. The run is still
                    // addressable, and its agent goes from memory until a prompt
                    // needs it.
                    drop(sub);
                    live.unload_when_idle(live_key);
                    let Some(loaded) =
                        next_prompt(&live, live_key, &notify, &reg, id, cfg_read_only).await
                    else {
                        break;
                    };
                    sub = loaded;
                    // The prompt is queued, so the run goes live again — but the
                    // slot it released at the settle is somebody else's now: its
                    // tree may be held, or its kind at the cap. Wait for one
                    // instead of running uncounted: a resumed writer beside a
                    // newly spawned one in the same tree is the collision the
                    // tree rule and the cap exist to rule out. Outside the
                    // registry lock, so a waiting continuation never blocks a
                    // reader.
                    let Some(fresh) = acquire_waiting(&slots, write_capable, cap, &tree).await
                    else {
                        break;
                    };
                    slot = Some(fresh);
                    // A prompt arrived: this stretch is a fresh delivery, so the
                    // agent goes back to running and is owed a new report once the
                    // turn settles (the one already published stays owed until then).
                    if !live.reopen_retained(live_key) {
                        // The entry left while the slot was being waited for, so
                        // there is no turn to count it against: hand it back.
                        drop(slot.take());
                        break;
                    }
                    if let Ok(mut v) = reg.lock()
                        && let Some(t) = v.iter_mut().find(|t| t.id == id)
                    {
                        // Only `done`/`finished_at` are cleared: the report already
                        // published is still owed until the parent drains it, and a
                        // steer must never erase an answer nobody has read yet.
                        // `cancelled` needs no reset — a cancelled run's worker is
                        // aborted, so no continuation can reopen its row.
                        t.done = false;
                        t.finished_at = None;
                    }
                    run_guard.begin_next_turn();
                }
                Ok(())
            }
            .await;
            (result, published)
        })
        .catch_unwind()
        .await;
        // A run that stops without a settlement of its own — a panic, or an error
        // raised before the loop could publish a stretch (a refused opening is
        // one) — is reported here, from the task that saw it. A panic also closes
        // the transcript, because nothing else will.
        let abort = match result {
            Ok((Ok(()), _)) => None,
            // The loop publishes a stretch before it propagates that stretch's
            // error, so this arm is a run that never got as far as its loop: it
            // still owes the parent a report and the transcript a terminal frame.
            Ok((Err(error), false)) => {
                // Live only: the durable transcript carries the same error as
                // `Record::Error` below, so replay shows it once.
                live_done.record_live_notice(live_key, &format!("{ERROR_NOTICE_MARKER}{error:#}"));
                if let Some(ts) = &ts_outer
                    && let Ok(mut t) = ts.lock()
                {
                    // The same pair `close_run_stretch` writes: the reason first,
                    // so the durable transcript says why the run failed — replay
                    // folds it back into a notice — and the terminal frame after.
                    t.write_framing(&transcript_log::Record::Error {
                        msg: format!("{error:#}"),
                        ts: hrdr_tools::unix_now(),
                    });
                    t.write_framing(&transcript_log::Record::End {
                        status: transcript_log::EndStatus::Failed,
                        bytes: 0,
                        ts: hrdr_tools::unix_now(),
                    });
                }
                Some(format!("(background task failed: {error})"))
            }
            // Already published and closed by `close_run_stretch`: reporting it
            // again would hand the parent the same failure twice.
            Ok((Err(_), true)) => None,
            Err(panic_err) => {
                let msg = panic_err
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| panic_err.downcast_ref::<String>().map(|s| s.as_str()))
                    .unwrap_or("(unknown panic)");
                // The crash unwound this agent's run wherever it was, which
                // includes between a tool call's `ToolStart` and its `ToolEnd` —
                // leaving that call open in its pane and in its jsonl, spinning
                // for a tool that is never coming back. A turn on this same
                // agent settles that in `AgentRegistry::start_turn`; a delegated run
                // has its own guard, so it settles it here, through the same
                // `record` its events travelled, and before the terminal `End`
                // record below so the transcript closes in order.
                for ev in live_done.open_tool_ends(live_key, &format!("turn crashed: {msg}")) {
                    live_done.record(live_key, &ev);
                }
                live_done.record(
                    live_key,
                    AgentEvent::Notice(format!("{ERROR_NOTICE_MARKER}turn crashed: {msg}")),
                );
                if let Some(ts) = &ts_outer
                    && let Ok(mut t) = ts.lock()
                {
                    t.write_framing(&transcript_log::Record::End {
                        status: transcript_log::EndStatus::Panicked,
                        bytes: 0,
                        ts: hrdr_tools::unix_now(),
                    });
                }
                Some(format!("(background task panicked: {msg})"))
            }
        };
        if let Some(text) = abort {
            publish_background_report(&reg_done, id, text, cfg_read_only);
        }
        // The sub-agent is idle now: RunGuard's drop inside catch_unwind already set
        // that for every run that reached its loop, and the update below settles the
        // one that never did (a refused opening). Its report for the last stretch is owed
        // to the main agent until `drain_background` folds it in, and after that
        // the entry stays in the session — so the
        // finish time is stamped here even when the run ended on an error, which
        // has no retained settle of its own.
        let ended = std::time::SystemTime::now();
        live_done.update(live_key, |e| {
            e.running = false;
            e.done = true;
            e.peer_access = false;
            e.retention.linger = None;
            e.retention.finished_at.get_or_insert(ended);
        });
        // The pointer this run was recorded under: stamp the end so the
        // persisted record says when, and a retention window has a reference
        // even after the entry above is pruned. A run that settled and lingered
        // was stamped at that settle (`AgentRegistry::continue_or_finish`), which
        // this leaves alone; this is for the runs that ended without one — an
        // error, a panic, an entry released under the turn.
        if is_fresh {
            live_done.finish_subagent_run(id, ended);
        }
        // A run that failed or panicked takes no more prompts, and its agent
        // goes like any other's. The save that does it is guarded, so a history
        // that panics it again stays in memory.
        live_done.unload_when_idle(live_key);
    })
}
