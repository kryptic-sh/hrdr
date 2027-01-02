//! Letting a finished run's agent go from memory, and building it again from
//! its state file when something needs it.

use super::reload::RunParent;
use super::snapshot::RunSnapshot;
use super::*;
use std::panic::{
    AssertUnwindSafe,
    catch_unwind,
};
use std::sync::atomic::{
    AtomicBool,
    Ordering,
};
use std::sync::{
    PoisonError,
    TryLockError,
};
use std::time::Duration;

/// The first wait before another attempt at unloading a run that had to stay,
/// and the longest one.
const UNLOAD_RETRY_DELAY: Duration = Duration::from_millis(100);
const UNLOAD_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);

/// What a run that can be unloaded is loaded again from. Held by its registry
/// entry.
pub struct Residency {
    parent: RunParent,
    record: crate::PersistedSubagentRun,
    /// The directory `record` resolves its files under.
    session_dir: PathBuf,
    snapshot: RunSnapshot,
    /// Held by whoever is loading or unloading the run, so each happens once.
    /// What it guards is what only the unloaded agent held.
    gate: Mutex<Kept>,
    /// An unload is already being attempted in the background.
    watched: AtomicBool,
    /// Why the last load failed.
    failed: Mutex<Option<String>>,
}

impl Residency {
    /// The residency of a run spawned or restored under `parent`, whose agent
    /// runs in `sandbox`. `None` for a run with no state file, which therefore
    /// stays in memory.
    pub(super) fn new(
        mut parent: RunParent,
        mut record: crate::PersistedSubagentRun,
        transcript_dir: Option<&ChildTranscriptDir>,
        snapshot: RunSnapshot,
        sandbox: hrdr_tools::SandboxMode,
        read_only: bool,
    ) -> Option<Arc<Self>> {
        let (Some(dir), Some(_)) = (transcript_dir, &snapshot.path) else {
            tracing::info!(
                "{}: kept in memory: it has no state file to be loaded from",
                snapshot.name
            );
            return None;
        };
        let depth = dir
            .relative()
            .resolve(std::path::Path::new(""))
            .components()
            .count();
        let session_dir = dir.dir().ancestors().nth(depth)?.to_path_buf();
        // The run comes back as it is now, whatever chose its mode.
        record.sandbox = sandbox;
        record.read_only = read_only || sandbox == hrdr_tools::SandboxMode::Jail;
        parent.cfg.sandbox = sandbox;
        parent.cfg.session_sandbox = sandbox;
        parent.cfg.sandbox_flag = None;
        parent.cfg.read_only = record.read_only;
        Some(Arc::new(Self {
            parent,
            record,
            session_dir,
            snapshot,
            gate: Default::default(),
            watched: Default::default(),
            failed: Default::default(),
        }))
    }

    /// Read the state file, refusing one that would not bring the run back
    /// whole.
    fn read(&self) -> std::result::Result<crate::Session, String> {
        let path = self
            .snapshot
            .path
            .as_deref()
            .ok_or_else(|| "it has no state file".to_string())?;
        let saved = crate::Session::load_path(path, self.snapshot.unix_style_paths)
            .map_err(|e| format!("its state file does not load: {e:#}"))?;
        if !saved.state.attachment_losses.is_empty() {
            let lost: Vec<String> = saved
                .state
                .attachment_losses
                .iter()
                .map(ToString::to_string)
                .collect();
            return Err(format!("attachments are lost: {}", lost.join("; ")));
        }
        Ok(saved)
    }

    fn build(
        &self,
        live: &AgentRegistry,
        key: u64,
        kept: &Kept,
    ) -> std::result::Result<Agent, String> {
        let saved = self.read()?;
        let from = Reload::SameProcess {
            jail_dirs: kept.jail_dirs.clone(),
        };
        let mut agent = self
            .parent
            .rebuild(&self.record, &saved, &self.session_dir, from)?
            .ready(&saved, live.clone(), key);
        // The entry's counter goes on, so events stay in one sequence.
        if let Some(stamp) = live.stamp_source(key) {
            agent.stamp = stamp;
        }
        kept.apply(&mut agent);
        Ok(agent)
    }
}

/// What an agent holds that its state file does not.
#[derive(Default)]
struct Kept {
    jail_dirs: Option<JailDirs>,
    announced_notices: HashSet<String>,
    pending_notices: Vec<String>,
    responses_lite: bool,
    input_modalities: Option<Vec<String>>,
    ultra_effort_override: Option<String>,
    acp_mode: Option<String>,
}

impl Kept {
    fn of(agent: &Agent) -> Self {
        Self {
            jail_dirs: JailDirs::of(agent),
            announced_notices: agent.announced_notices.clone(),
            pending_notices: agent.pending_notices.clone(),
            responses_lite: agent.client.responses_lite(),
            input_modalities: agent.client.input_modalities().map(<[String]>::to_vec),
            ultra_effort_override: agent.client.ultra_effort_override().map(str::to_string),
            acp_mode: agent
                .acp_modes()
                .and_then(|modes| modes.current_mode_id)
                .or_else(|| agent.pending_acp_mode.clone()),
        }
    }

    fn apply(&self, agent: &mut Agent) {
        agent.announced_notices = self.announced_notices.clone();
        agent.pending_notices = self.pending_notices.clone();
        agent.client.set_responses_lite(self.responses_lite);
        agent
            .client
            .set_input_modalities(self.input_modalities.clone());
        agent
            .client
            .set_ultra_effort_override(self.ultra_effort_override.clone());
        agent.pending_acp_mode = self.acp_mode.clone();
    }
}

impl Agent {
    /// Why this finished agent cannot be dropped yet.
    fn stays_loaded(&self) -> Option<&'static str> {
        let commands = self
            .ctx
            .background_tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|t| (!t.done && !t.cancelled) || hrdr_tools::report_is_owed(t));
        if commands {
            Some("its own background commands are running or undelivered")
        } else if self.acp_session.as_ref().is_some_and(|s| !s.reopenable) {
            Some("its ACP server can neither resume nor load a session")
        } else {
            None
        }
    }
}

/// What an attempt at unloading found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unload {
    /// Nothing is left to unload.
    Done,
    /// The agent stays for now, for this reason.
    Kept(String),
}

impl AgentRegistry {
    /// Keep the background unloader off entry `key`, so that a test unloads
    /// it by hand. Waits out one already at work.
    #[cfg(test)]
    pub(crate) async fn hold_unloading(&self, key: u64) {
        let residency = self
            .with(|v| v.iter().find(|e| e.key == key)?.residency.clone())
            .expect("the run can be unloaded");
        while residency.watched.swap(true, Ordering::AcqRel) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The agent of entry `key`, when it is in memory. Loads nothing.
    pub fn loaded_handle(&self, key: u64) -> Option<AgentHandle> {
        self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .and_then(|e| e.agent.loaded().cloned())
        })
    }

    /// Why the last attempt to load entry `key` failed.
    pub fn load_error(&self, key: u64) -> Option<String> {
        let residency = self.with(|v| v.iter().find(|e| e.key == key)?.residency.clone())?;
        residency
            .failed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The agent of entry `key`, built again from its state file when it was
    /// unloaded. Blocks while it does. Of several callers at once, one builds
    /// and the others get the same agent.
    ///
    /// The agent is unloaded again once nothing holds the handle, so a caller
    /// keeps it only for as long as it works on it.
    ///
    /// # Errors
    ///
    /// The entry is gone or has nothing to be loaded from, or the load failed;
    /// the entry and its file stay, and a later call tries again.
    pub fn load(&self, key: u64) -> std::result::Result<AgentHandle, String> {
        let found = self.with(|v| {
            v.iter()
                .find(|e| e.key == key)
                .map(|e| (e.agent.loaded().cloned(), e.residency.clone()))
        });
        let residency = match found {
            None => return Err("that run was released".to_string()),
            Some((Some(agent), _)) => return Ok(agent),
            Some((None, None)) => return Err("it has no agent to load".to_string()),
            Some((None, Some(residency))) => residency,
        };
        let kept = residency
            .gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Another caller may have loaded it while this one waited.
        if let Some(agent) = self.loaded_handle(key) {
            return Ok(agent);
        }
        self.update(key, |e| e.agent = AgentState::Loading);
        let built = catch_unwind(AssertUnwindSafe(|| residency.build(self, key, &kept)))
            .unwrap_or_else(|payload| Err(crate::registry::panic_message(&*payload)));
        let loaded = built.map(|agent| {
            let agent = AgentHandle::new(agent);
            if let Some(mut guard) = agent.try_lock() {
                guard.attach_live(self.clone(), key);
            }
            self.update(key, |e| e.agent = AgentState::Loaded(agent.clone()));
            agent
        });
        if let Err(reason) = &loaded {
            tracing::warn!(
                "{}: could not be loaded again: {reason}",
                residency.snapshot.name
            );
            self.update(key, |e| e.agent = AgentState::Unloaded);
        }
        *residency
            .failed
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = loaded.as_ref().err().cloned();
        drop(kept);
        if loaded.is_ok() {
            self.unload_when_idle(key);
        }
        loaded
    }

    /// Unload the agent of entry `key` as soon as it is idle, trying again for
    /// as long as it has a reason to stay. Returns at once.
    pub(crate) fn unload_when_idle(&self, key: u64) {
        let Some(residency) = self.with(|v| v.iter().find(|e| e.key == key)?.residency.clone())
        else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if residency.watched.swap(true, Ordering::AcqRel) {
            return;
        }
        let live = self.clone();
        runtime.spawn(async move {
            let mut delay = UNLOAD_RETRY_DELAY;
            let mut last = String::new();
            loop {
                let attempt = live.clone();
                match tokio::task::spawn_blocking(move || attempt.try_unload(key)).await {
                    Ok(Unload::Kept(reason)) => {
                        if reason != last {
                            tracing::info!("{}: kept in memory: {reason}", residency.snapshot.name);
                            last = reason;
                        }
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(UNLOAD_RETRY_MAX_DELAY);
                    }
                    Ok(Unload::Done) => {
                        residency.watched.store(false, Ordering::Release);
                        // A load between the attempt and the line above saw a
                        // watcher and started none.
                        if live.loaded_handle(key).is_none()
                            || residency.watched.swap(true, Ordering::AcqRel)
                        {
                            return;
                        }
                    }
                    // The save panicked: trying again would panic again.
                    Err(e) => {
                        tracing::warn!(
                            "{}: kept in memory: saving it failed: {e}",
                            residency.snapshot.name
                        );
                        return;
                    }
                }
            }
        });
    }

    /// Save the agent of entry `key` and drop it, if it is idle. Blocks on the
    /// state file.
    pub(crate) fn try_unload(&self, key: u64) -> Unload {
        self.try_unload_with(key, || {})
    }

    /// [`Self::try_unload`], running `before_commit` between the save and the
    /// drop, where a test puts what can arrive in that gap.
    pub(crate) fn try_unload_with(&self, key: u64, before_commit: impl FnOnce()) -> Unload {
        let found = self.with(|v| {
            let e = v.iter().find(|e| e.key == key)?;
            Some((
                e.residency.clone()?,
                e.agent.loaded()?.clone(),
                e.usage.clone(),
            ))
        });
        let Some((residency, handle, usage)) = found else {
            return Unload::Done;
        };
        let mut kept = match residency.gate.try_lock() {
            Ok(kept) => kept,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return Unload::Kept("it is being loaded".to_string());
            }
        };
        let idle = |e: &AgentEntry| -> std::result::Result<(), &'static str> {
            if e.running || e.compacting {
                Err("a turn is running on it")
            // A run with no wait left has nothing to read its queue.
            } else if !e.mailbox.is_empty() && e.retention.linger.is_some() {
                Err("a message is waiting for it")
            } else {
                Ok(())
            }
        };
        let busy = self.with(|v| v.iter().find(|e| e.key == key).map(idle));
        if let Some(Err(reason)) = busy {
            return Unload::Kept(reason.to_string());
        }
        // Held from here to the drop, so what is saved is what is dropped.
        let Some(agent) = handle.try_lock() else {
            return Unload::Kept("its agent is in use".to_string());
        };
        if let Some(reason) = agent.stays_loaded() {
            return Unload::Kept(reason.to_string());
        }
        let carried = Kept::of(&agent);
        let snapshot = &residency.snapshot;
        if let Err(e) = snapshot.save(snapshot.writes.ticket(), agent.run_state(), usage) {
            return Unload::Kept(format!("its state could not be saved: {e:#}"));
        }
        if let Err(reason) = residency.read() {
            return Unload::Kept(reason);
        }
        before_commit();
        // Checked again and marked in one step under the registry's lock: a
        // message that lands after this finds the run unloaded and loads it.
        let dropped = self.with(|v| -> std::result::Result<_, &'static str> {
            let Some(e) = v.iter_mut().find(|e| e.key == key) else {
                return Ok(None);
            };
            idle(e)?;
            let Some(held) = e.agent.loaded() else {
                return Ok(None);
            };
            // The entry's handle and this function's. Any other is someone who
            // could change the agent after it was saved.
            if held.holders() > 2 || held.has_pending() {
                return Err("its agent is held elsewhere");
            }
            Ok(Some(std::mem::replace(&mut e.agent, AgentState::Unloaded)))
        });
        drop(agent);
        match dropped {
            Ok(dropped) => {
                *kept = carried;
                // Outside the registry's lock: this drops the agent.
                drop(dropped);
                drop(handle);
                crate::trim::request();
                Unload::Done
            }
            Err(reason) => Unload::Kept(reason.to_string()),
        }
    }
}
