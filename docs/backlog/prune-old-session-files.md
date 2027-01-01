# Old hrdr session files pile up on disk

2027-01-01

Owner request (2027-01-01, for the next batch): clear up the older hrdr session
files so we don't keep so many on disk.

## Survey (2027-01-01, read-only; nothing deleted)

`~/.local/share/hrdr/sessions` is **1.5 GiB** (29 project slugs, 133 sessions).
**Sub-agent transcripts are 84.8%** of it (1245.9 MiB: 533M `.json` snapshots +
689M plaintext `.jsonl` + 24M `.jsonl.zst`); session snapshots 56M, session
trails 166M. Bulk: hrdr slugs 621M, hjkl 291M, infr 283M, crcbl 155M; 5 slugs
hold 1.14G. 77 sessions are >90 days old (649M), 20 are 7-30d (184M), 36 are <7d
(611M). Retention config is at defaults (no `retention_*` keys set).

Two gaps in the retention sweep explain the pile:

1. **Legacy sub-agent transcripts with no `ts` are skipped forever.**
   `sweep_subagents_dir` (`crates/hrdr-agent/src/session/retention.rs`, the
   `let Some(last_ts) = info.last_ts else { continue; }`) cannot age a
   transcript written before `ts` existed (pre 2026-12-04): ~600 files / 434
   MiB, whose ~287 MiB of sibling `.json` snapshots go with them — ~720 MiB the
   sweep never touches.
2. **20 unnamed sessions older than 30 days still keep plaintext `.jsonl`**
   (dates 2026-07-31..08-04, 33 MiB) although the default 30-day purge and
   top-10 protection say they should go; their named neighbours got compressed.
   Unexplained from reading — needs a trace/fix, not a guess.

Must not be touched: the two live sessions (`session-5` hrdr, `session-4` infr,
open-locks), hub-registered sessions, and anything the policy below keeps.

**Decided (owner, 2027-01-01): option A** — fix the sweep, then let it run (the
recommended one). Thresholds stay at their defaults; no manual deletes.

## Decision (owner) — options

- **A (recommended): fix the sweep, then let it run.** Age a ts-less transcript
  by its sibling `.json` `updated` (or mtime) instead of skipping; also fix the
  unnamed >30d purge. Frees **~726 MiB**, reproducibly, no manual deletes.
- **B: same fix but compress** the old ts-less sub-agent files instead of
  deleting (zstd ~4x: ~720 MiB to ~175 MiB, frees ~547 MiB, keeps everything).
- **D: also purge user-named sessions**
  (`retention_purge_named_sessions = true`, 30d): deletes the 77 >30d sessions
  (649M; 424M of it named history).
- Thresholds: leave the defaults unless asked (they bound steady state once A
  lands).
