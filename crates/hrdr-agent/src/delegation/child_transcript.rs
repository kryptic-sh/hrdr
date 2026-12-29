//! Run ids and transcript files of sub-agent runs.

use super::*;

/// The shared, lazily-resolved sub-agent transcript directory cell (see
/// [`AgentConfig::child_transcript_dir`]).
pub(crate) type ChildDirCell = Option<std::sync::Arc<std::sync::Mutex<Option<std::path::PathBuf>>>>;

/// A transcript file id: `NNN-<slug>`, where `slug` is the sanitized label.
/// `seq` is the run's id from the session's counter.
pub(crate) fn child_transcript_id(seq: u64, label: &str) -> String {
    let slug = crate::paths::flatten_slug(label);
    let slug: String = if slug.is_empty() {
        "task".to_string()
    } else {
        slug.chars().take(32).collect()
    };
    format!("{seq:03}-{slug}")
}

/// Read the resolved transcript dir from the shared cell, if the feature is on
/// and a session id has been assigned.
pub(crate) fn resolve_child_dir(cell: &ChildDirCell) -> Option<std::path::PathBuf> {
    cell.as_ref()?.lock().ok()?.clone()
}

/// How many ids to try before giving up on a transcript (best-effort — a run
/// must never fail because we could not name its log).
const SUBAGENT_ID_ATTEMPTS: u64 = 10_000;

/// Mint a new run's id from the session's counter, returning its
/// `NNN-<slug>` [`SubagentId`] and, when `dir` is present and writable, an open
/// transcript with that stem. The id is minted even without a transcript dir,
/// so every sub-agent run has a durable identity unique within the session.
/// `None` for the transcript is best-effort: a run must never fail because we
/// could not name its log.
///
/// The counter is first seeded past the ids already on disk: a resume seeds it
/// from the session file, but a dir can hold runs the file never recorded (a
/// crash before the save). [`TranscriptLog::create`] is exclusive, so a taken
/// number (a concurrent spawn, or a file the seed could not see) is skipped by
/// minting the next id rather than appending a new run onto an old run's log.
pub(crate) fn mint_subagent_run(
    ids: &hrdr_tools::SessionIds,
    dir: Option<&std::path::Path>,
    label: &str,
) -> (
    u64,
    crate::SubagentId,
    Option<transcript_log::TranscriptLog>,
) {
    let Some(dir) = dir else {
        let id = ids.next();
        let stem = crate::SubagentId::new(child_transcript_id(id, label));
        return (id, stem, None);
    };
    ids.seed_above(highest_subagent_seq(dir));
    for _ in 0..SUBAGENT_ID_ATTEMPTS {
        let id = ids.next();
        let stem = crate::SubagentId::new(child_transcript_id(id, label));
        match transcript_log::TranscriptLog::create(dir, stem.as_str()) {
            Ok(t) => return (id, stem, Some(t)),
            // Taken by a previous run (or a concurrent spawn): try the next id.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            // Anything else (unwritable dir, …) is not going to fix itself.
            Err(_) => return (id, stem, None),
        }
    }
    let id = ids.next();
    let stem = crate::SubagentId::new(child_transcript_id(id, label));
    (id, stem, None)
}

/// The highest `NNN-` prefix in `dir`: `0` for a missing, empty, or unnumbered
/// one (ids start at 1, so `0` is below every real one).
fn highest_subagent_seq(dir: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            let (prefix, _) = name.split_once('-')?;
            prefix.parse::<u64>().ok()
        })
        .max()
        .unwrap_or(0)
}
