use super::*;

/// Why `agent` could not take a slot: the working tree already has its writer,
/// or the configured cap for this capability is reached.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SlotRefusal {
    /// Another write-capable sub-agent holds this working tree.
    TreeBusy { tree: PathBuf },
    /// `live` runs of the capability are already up against `cap`.
    Cap { live: usize, cap: usize },
}

/// The tree a slot is counted under: its root, whether that root is a git
/// working tree, and the resolved cwd the key was built from — which decides
/// when two roots count as the same tree (see [`SlotTree::collides_with`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlotTree {
    pub(super) root: PathBuf,
    git: bool,
    resolved_cwd: PathBuf,
}

impl SlotTree {
    /// Whether these two trees count as one for a writer.
    ///
    /// Two git trees collide when their roots are equal, or when one root lies
    /// inside the other and the deeper root contains the other run's cwd —
    /// which is what a `.git` appearing or going away while a writer runs
    /// produces. That rule is why a linked worktree inside its main checkout is
    /// let in beside a writer whose cwd is the main checkout: a worktree is a
    /// tree of its own by design, and its deeper root does not contain the
    /// main run's cwd. The rule is a keying rule, not a claim about which
    /// files a writer can reach: a plain tree on either side collides by
    /// containment instead, either root inside the other, compared by path
    /// components (`Path::starts_with`), so `/a/b` never meets `/a/bc`.
    fn collides_with(&self, other: &SlotTree) -> bool {
        if self.git && other.git {
            if self.root == other.root {
                return true;
            }
            let (deeper, other_cwd) = if self.root.starts_with(&other.root) {
                (&self.root, &other.resolved_cwd)
            } else if other.root.starts_with(&self.root) {
                (&other.root, &self.resolved_cwd)
            } else {
                return false;
            };
            return other_cwd.starts_with(deeper);
        }
        self.root == other.root
            || self.root.starts_with(&other.root)
            || other.root.starts_with(&self.root)
    }

    /// Whether a run keyed by `self` works in the tree `parent` is counted
    /// against — the condition behind the spawn acknowledgement's wording, so
    /// "your working directory" is said of a shared TREE rather than of folder
    /// equality. The same root counts, and so does a run's folder outside git
    /// below the parent's root: outside git the root is the folder itself. A
    /// git root below the parent — a nested repository — is a tree of its own
    /// and does not count, so its edits are named for the folder they land in.
    pub(super) fn shares_parent_tree(&self, parent: &SlotTree) -> bool {
        self.root == parent.root || (!self.git && self.root.starts_with(&parent.root))
    }
}

/// The key for a resolved cwd: the git working tree holding it (a linked
/// worktree is its own tree), or the cwd itself outside git. The input is
/// canonical — every caller passes a resolved cwd — so the key is canonical
/// too.
pub(crate) fn slot_tree(resolved_cwd: &std::path::Path) -> SlotTree {
    let resolved_cwd = resolved_cwd.to_path_buf();
    match hrdr_tools::sandbox::git_tree_root_resolved(&resolved_cwd) {
        Some(root) => SlotTree {
            root,
            git: true,
            resolved_cwd,
        },
        None => SlotTree {
            root: resolved_cwd.clone(),
            git: false,
            resolved_cwd,
        },
    }
}

/// Live sub-agent slots: a total count per capability, and writers also counted
/// per working tree. Acquired before a `task` spawns and released when the run
/// settles, so the caps bound *concurrent* sub-agents rather than how many a
/// turn may issue in total. A write slot needs, where a cap is configured, the
/// total below it, and its tree free of writers; a reader only the cap.
#[derive(Debug, Default)]
pub(crate) struct SubagentSlots {
    state: std::sync::Mutex<SlotState>,
    /// One shared notifier: a slot's drop wakes every waiter, since waiters
    /// wait for different trees and only they know which tree is theirs.
    notify: tokio::sync::Notify,
}

#[derive(Debug, Default)]
struct SlotState {
    read_only: usize,
    /// The trees whose writer is running; a tree never has two, so the length
    /// is the number of writers.
    write_trees: Vec<SlotTree>,
}

impl SubagentSlots {
    /// Take a slot of `write`'s capability in `tree`, or say which of the two
    /// checks refused it. The mutex matters: several `task` calls in one turn
    /// run concurrently, so a check-then-store without the lock would let them
    /// all pass a cap of 1.
    pub(crate) fn acquire(
        self: &Arc<Self>,
        write: bool,
        cap: Option<usize>,
        tree: &SlotTree,
    ) -> Result<SubagentSlot, SlotRefusal> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // The cap first: with the default cap of one writer, a tree refusal
        // would advise a worktree that the cap would refuse next. The tree is
        // checked only where another writer would be admitted.
        if let Some(cap) = cap {
            let live = if write {
                state.write_trees.len()
            } else {
                state.read_only
            };
            if live >= cap {
                return Err(SlotRefusal::Cap { live, cap });
            }
        }
        if write
            && let Some(held) = state
                .write_trees
                .iter()
                .find(|held| held.collides_with(tree))
        {
            return Err(SlotRefusal::TreeBusy {
                tree: held.root.clone(),
            });
        }
        if write {
            state.write_trees.push(tree.clone());
        } else {
            state.read_only += 1;
        }
        Ok(SubagentSlot {
            slots: Arc::clone(self),
            write,
            tree: tree.clone(),
        })
    }

    /// Live slots of `write`'s capability, across every tree.
    #[cfg(test)]
    pub(crate) fn live(&self, write: bool) -> usize {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if write {
            state.write_trees.len()
        } else {
            state.read_only
        }
    }
}

/// A held sub-agent slot; releases on drop, so a panicking or aborted sub-agent
/// can't leak one.
#[derive(Debug)]
pub(crate) struct SubagentSlot {
    slots: Arc<SubagentSlots>,
    write: bool,
    /// The tree this slot holds — the key the run counts against, passed to
    /// its worker so the run never computes a second spelling of it.
    pub(super) tree: SlotTree,
}

impl Drop for SubagentSlot {
    fn drop(&mut self) {
        {
            let mut state = self
                .slots
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.write {
                // Exactly one entry: remove at its position rather than every
                // equal one, so a drop releases the slot it took.
                if let Some(pos) = state.write_trees.iter().position(|held| held == &self.tree) {
                    state.write_trees.remove(pos);
                }
            } else {
                state.read_only = state.read_only.saturating_sub(1);
            }
        }
        // The state lock is released before waking: a woken waiter only needs
        // the notifier, not this thread's bookkeeping.
        self.slots.notify.notify_waiters();
    }
}

/// Wait for a slot of `write`'s capability in `tree`, then take it.
///
/// A spawned run is handed a slot by its caller, but a retained run's steered
/// continuation starts while other runs may already hold its tree (or, with a
/// cap configured, the whole pool). It must wait for one rather than run
/// uncounted: a resumed writer running beside a newly spawned one in the same
/// tree is exactly what one writer per tree exists to prevent.
///
/// The wait is **unbounded by design**: every holder is a turn, and every turn
/// ends (or is aborted, releasing its slot on drop), so the tree frees itself.
/// There is no deadline to derive — timing a continuation out would drop the
/// prompt the parent already had accepted rather than run it.
///
/// `None` only when `cap` is `Some(0)`, which admits nothing at all — waiting
/// there would hang the run on a prompt that can never start.
pub(super) async fn acquire_waiting(
    slots: &Arc<SubagentSlots>,
    write: bool,
    cap: Option<usize>,
    tree: &SlotTree,
) -> Option<SubagentSlot> {
    if cap == Some(0) {
        return None;
    }
    loop {
        // Enabled BEFORE the state is checked: notify_waiters wakes only
        // waiters already registered, so a drop falling between the check and
        // the wait would otherwise be lost.
        let notified = slots.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        match slots.acquire(write, cap, tree) {
            Ok(slot) => return Some(slot),
            Err(_) => notified.await,
        }
    }
}
