//! The durable records of the session's delegated runs, which of them this
//! process spawned, and the rows restored from a saved session.

use std::sync::Arc;

use super::{
    AgentEntry,
    AgentRegistry,
    AgentState,
    RestoredRun,
    event_log,
};
use crate::Mailbox;

impl AgentRegistry {
    /// Register a run restored from a saved session as a **view-only** row.
    ///
    /// It is an [`AgentEntry`] like any other — same key space, same pane, same
    /// chrome — with three differences, each of which exists because nothing about
    /// it is live:
    ///
    /// * `agent` is `None`. No `Agent` is built for it: that would mean choosing a
    ///   tool set, and the default one is the full write-capable set the run may
    ///   never have had. Slice 2 rebuilds it from `record`'s recorded scope or not
    ///   at all — until then the row cannot be steered
    ///   ([`Self::send_prompt`] refuses an entry that is not running, and
    ///   [`Self::start_turn`] finds no agent).
    /// * `bg_id` is `None`. The row has no worker and no background row, so no
    ///   `task#N` may address it: tools that take an id would find an entry they
    ///   cannot act on. Its old `spawn_bg_id` stays on `record`, where only the
    ///   view-only refusal reads it. The durable id is the transcript's dir +
    ///   stem, which `record` carries.
    /// * `running: false`, `done: true`, `delivered: true` — it is history, not
    ///   work owed to anyone. `delivered: false` would make a main agent that never
    ///   asked for this run owe it a completion.
    ///
    /// `history` is the transcript its saved state folded to (a gone one carries the
    /// line that says so — see [`RestoredRun::history`]); `usage` its saved token
    /// counters, so the pane it opens shows what the run actually spent.
    ///
    /// **`None` when the run is already here, live.** A session adopted away and
    /// back keeps the registry entries of the runs this process spawned (they are
    /// not work from a previous process, and killing them would stop real work),
    /// while the adopted session file still carries their pointers — so registering
    /// the pointer would show the same run twice: once live and once restored.
    /// `(transcript_dir, transcript_stem)` is the run's durable identity
    /// (the key [`Self::record_subagent_run`] dedups on), so a live entry holding
    /// it means this record names a run already on screen, and the live row is
    /// the better one.
    pub fn register_restored_run(
        &self,
        record: crate::PersistedSubagentRun,
        history: Vec<crate::Entry>,
        usage: crate::AgentUsage,
        session_dir: &std::path::Path,
    ) -> Option<u64> {
        self.register_restored_run_with_reason(record, history, usage, None, session_dir)
    }

    /// Like [`Self::register_restored_run`], recording `rebuild_error` when a
    /// live rebuild failed closed so `session_message` and the TUI pane can explain
    /// why the run stayed view-only.
    pub fn register_restored_run_with_reason(
        &self,
        record: crate::PersistedSubagentRun,
        history: Vec<crate::Entry>,
        usage: crate::AgentUsage,
        rebuild_error: Option<String>,
        session_dir: &std::path::Path,
    ) -> Option<u64> {
        let already_live = self.with(|v| {
            v.iter().any(|e| {
                !e.is_view_only()
                    && e.transcript_dir
                        .as_ref()
                        .map(crate::ChildTranscriptDir::relative)
                        == Some(&record.transcript_dir)
                    && e.transcript_stem
                        .as_ref()
                        .is_some_and(|s| s.as_str() == record.transcript_stem)
            })
        });
        if already_live {
            return None;
        }
        let transcript_dir =
            crate::ChildTranscriptDir::resolve(session_dir, record.transcript_dir.clone());
        let key = self.next_id();
        self.register(AgentEntry {
            key,
            bg_id: None,
            tool_id: None,
            label: record.label.clone(),
            profile: record.profile.clone(),
            model: record.model.model().to_string(),
            provider: Some(record.model.provider().to_string()),
            base_url: record.base_url.clone(),
            // Reasoning effort is a limit, not scope, and is deliberately not part
            // of the persisted record.
            effort: None,
            // Auto-compaction is the live agent's own policy, published by the
            // agent itself once it attaches — there is none here to publish it.
            auto_compact: true,
            compaction_reserved: 0,
            auto_compact_at: None,
            sandbox: record.sandbox,
            todos: Default::default(),
            goal: Default::default(),
            background_tasks: Default::default(),
            usage,
            events: event_log(),
            stamp: Arc::new(crate::StampSource::new()),
            reasoning_open: false,
            pending_notices: Vec::new(),
            turn: crate::TurnStats::default(),
            agent: AgentState::ViewOnly,
            mailbox: Mailbox::new(),
            running: false,
            compacting: false,
            done: true,
            delivered: true,
            // The pane the user opens pins it; nothing else does.
            pinned: false,
            // Nothing more will be appended to this run's transcript from here:
            // the row is a view of what was already written.
            transcript: None,
            // The durable identity, kept for the same dedup on a later adopt.
            transcript_dir: Some(transcript_dir),
            transcript_stem: Some(crate::SubagentId::new(record.transcript_stem.clone())),
            restored: Some(Arc::new(RestoredRun {
                record,
                history,
                rebuild_error,
            })),
            // History, not a finished run: nothing here waits for a prompt, and
            // the row is never pruned until the next adopt.
            retention: Default::default(),
            peer_access: false,
            residency: None,
        });
        Some(key)
    }

    /// Whether `key` names a **view-only** run restored from a saved session — a
    /// row a frontend can read and cannot drive.
    ///
    /// Callers use this to refuse a conversation-scoped action rather than run it
    /// against an agent that is not the one on screen: [`Self::handle`] already
    /// answers `None` for such a key, and a frontend that substitutes its session
    /// agent for that `None` would act on the wrong conversation.
    pub fn restored(&self, key: u64) -> bool {
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .is_some_and(AgentEntry::is_view_only)
        })
    }

    /// Why view-only restored entry `key` could not be rebuilt into a live agent,
    /// if a rebuild failed closed.
    pub fn restored_rebuild_error(&self, key: u64) -> Option<String> {
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key && e.is_view_only())
                .and_then(|e| e.restored.as_ref()?.rebuild_error.clone())
        })
    }

    /// Drop every view-only row restored from a session other than the current one.
    ///
    /// Run pointers are per-session, so the rows of the session just left are not
    /// the adopted one's — and a row that outlived its session would show one
    /// conversation's runs beside another's.
    pub fn clear_restored(&self) {
        self.with(|v| v.retain(|e| !e.is_view_only()));
    }

    /// Drop every **live rebuilt** restored entry (`restored.is_some() &&
    /// agent.is_some()`) whose durable `(transcript_dir, transcript_stem)` is
    /// not in `keep`, stopping their own background work and returning their
    /// `bg_id`s so the caller can abort their worker handles and remove their
    /// `BackgroundTask` rows.
    ///
    /// Preserves entries that belong to `keep` (idempotent adopt of the same
    /// session) and never touches freshly spawned runs (`restored.is_none()`).
    pub fn retain_live_restored(&self, keep: &[crate::PersistedSubagentRun]) -> Vec<u64> {
        let mut removed = Vec::new();
        self.with(|v| {
            let mut i = 0;
            while i < v.len() {
                let stale = v[i].restored.is_some()
                    && !v[i].is_view_only()
                    && !keep.iter().any(|r| {
                        v[i].transcript_dir
                            .as_ref()
                            .map(crate::ChildTranscriptDir::relative)
                            == Some(&r.transcript_dir)
                            && v[i]
                                .transcript_stem
                                .as_ref()
                                .is_some_and(|s| s.as_str() == r.transcript_stem)
                    });
                if stale {
                    removed.push(v.remove(i));
                } else {
                    i += 1;
                }
            }
        });
        let mut bg_ids = Vec::new();
        let mut turns = self.turns.lock().unwrap_or_else(|p| p.into_inner());
        for mut entry in removed {
            if let Some(id) = entry.bg_id {
                bg_ids.push(id);
            }
            if let Some(linger) = entry.retention.linger.take() {
                linger.notify_one();
            }
            turns.remove(&entry.key);
            // Its commands are in its own list, which goes unlisted with it.
            if let Some(agent) = entry.agent.loaded() {
                agent.retire_background_work();
            }
            drop(entry);
        }
        bg_ids
    }

    /// Take back a run whose spawn outlived the conversation that asked for it:
    /// its entry, its turn number and, `identity` being its transcript's dir and
    /// stem, its durable pointer. Each goes whether or not a stop already took
    /// the others.
    pub(crate) fn discard_spawned_run(
        &self,
        bg_id: u64,
        identity: Option<&(crate::SessionRelativePath, String)>,
    ) {
        self.with(|v| v.retain(|e| e.bg_id != Some(bg_id)));
        // A spawned run's registry key is its id.
        self.turns
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&bg_id);
        let Some(identity) = identity else {
            return;
        };
        for set in [&self.spawned_runs, &self.recorded_runs] {
            set.lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(identity);
        }
        self.runs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|r| !(r.transcript_dir == identity.0 && r.transcript_stem == identity.1));
    }

    /// Drop the pointers recorded since the run list was last replaced: a
    /// conversation clear's, whose runs are gone with it. A list adopted since
    /// stays whole.
    pub(crate) fn discard_recorded_runs(&self) {
        let recorded =
            std::mem::take(&mut *self.recorded_runs.lock().unwrap_or_else(|p| p.into_inner()));
        self.runs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|r| !recorded.contains(&(r.transcript_dir.clone(), r.transcript_stem.clone())));
    }

    /// Record the durable pointer of a run this process spawned.
    ///
    /// Keyed by `(transcript_dir, transcript_stem)`, the run's identity on disk:
    /// the stem on its own is not unique, because every session's runs live in
    /// a dir of its own. The pair is also remembered as spawned here, which is
    /// what lets [`Self::finish_subagent_run`] stamp it.
    pub fn record_subagent_run(&self, run: crate::PersistedSubagentRun) {
        for set in [&self.spawned_runs, &self.recorded_runs] {
            set.lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert((run.transcript_dir.clone(), run.transcript_stem.clone()));
        }
        let mut runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
        match runs.iter_mut().find(|r| Self::same_run(r, &run)) {
            Some(slot) => *slot = run,
            None => runs.push(run),
        }
    }

    /// Replace the whole run list — what adopting a session does, so the
    /// pointers of the session just left are dropped rather than merged into the
    /// adopted one's file.
    pub fn set_subagent_runs(&self, runs: Vec<crate::PersistedSubagentRun>) {
        self.recorded_runs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        *self.runs.lock().unwrap_or_else(|p| p.into_inner()) = runs;
    }

    /// Drop every recorded run — `/clear` starts a new session, whose sub-agent
    /// dir is new and holds none of the old session's runs.
    pub fn clear_subagent_runs(&self) {
        self.set_subagent_runs(Vec::new());
    }

    /// Whether two records name the same run: the durable location, never a
    /// per-process id.
    fn same_run(a: &crate::PersistedSubagentRun, b: &crate::PersistedSubagentRun) -> bool {
        a.transcript_dir == b.transcript_dir && a.transcript_stem == b.transcript_stem
    }

    /// Stamp a run finished, so what is persisted says when. A run that already
    /// has a time is left alone: a cancel, a release and a settle can race here,
    /// and the first answer is the true one.
    ///
    /// Only a run this process spawned ([`Self::record_subagent_run`]) is ever
    /// stamped. A record adopted from an earlier process ended there — or died
    /// with it — and nothing that happens to an id in this process says when.
    pub fn finish_subagent_run(&self, spawn_bg_id: u64, at: std::time::SystemTime) {
        self.with_spawned_run(spawn_bg_id, |run| {
            run.finished_at.get_or_insert(at);
        });
    }

    /// Clear a run's finish time: a prompt reopened it after it settled, so it
    /// is running again and its record must say so until the next settle
    /// stamps it ([`Self::continue_or_finish`]). Only a run this process
    /// spawned, as for [`Self::finish_subagent_run`].
    pub(super) fn reopen_subagent_run(&self, spawn_bg_id: u64) {
        self.with_spawned_run(spawn_bg_id, |run| run.finished_at = None);
    }

    /// Mark a run released, so a resumed session skips it instead of restoring
    /// it as a row. Stamps `finished_at` when it has none, exactly as
    /// [`Self::finish_subagent_run`] does, since the release aborts the worker
    /// whose end-of-run stamp never lands.
    ///
    /// With `identity` the durable `(transcript_dir, transcript_stem)` names
    /// the record, which also covers a run restored from an earlier process and
    /// released again; without it only a run this process spawned is matched by
    /// `spawn_bg_id`, as for [`Self::finish_subagent_run`].
    pub fn mark_subagent_released(
        &self,
        spawn_bg_id: u64,
        identity: Option<&(crate::SessionRelativePath, String)>,
        at: std::time::SystemTime,
    ) {
        let spawned = self.spawned_runs.lock().unwrap_or_else(|p| p.into_inner());
        let mut runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
        let Some(run) = runs.iter_mut().find(|r| match identity {
            Some((dir, stem)) => &r.transcript_dir == dir && r.transcript_stem == *stem,
            None => {
                r.spawn_bg_id == spawn_bg_id
                    && spawned.contains(&(r.transcript_dir.clone(), r.transcript_stem.clone()))
            }
        }) else {
            return;
        };
        run.finished_at.get_or_insert(at);
        run.released = true;
    }

    /// Apply `f` to the record of run `spawn_bg_id`, if this process spawned it.
    fn with_spawned_run(&self, spawn_bg_id: u64, f: impl FnOnce(&mut crate::PersistedSubagentRun)) {
        let spawned = self.spawned_runs.lock().unwrap_or_else(|p| p.into_inner());
        let mut runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(run) = runs.iter_mut().find(|r| {
            r.spawn_bg_id == spawn_bg_id
                && spawned.contains(&(r.transcript_dir.clone(), r.transcript_stem.clone()))
        }) {
            f(run);
        }
    }

    /// Every run recorded this process, in spawn order — the list a session
    /// save folds in beside its live background tasks.
    pub fn subagent_runs(&self) -> Vec<crate::PersistedSubagentRun> {
        self.runs.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}
