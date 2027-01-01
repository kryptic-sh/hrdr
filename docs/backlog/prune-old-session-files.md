# Old hrdr session files pile up on disk

2027-01-01

Owner request (2027-01-01, for the next batch): clear up the older hrdr session
files so we don't keep so many on disk.

State on this machine (checked 2027-01-01, from the earlier real-file probe):
883 `*.json` files and their `.jsonl` trails under
`~/.local/share/hrdr/sessions/`, across project slugs (hrdr, infr, pikr, hjkl,
tmxr, …): four session files carry 249 legacy sub-agent runs, and
`subagent_runs` directories hold hundreds of per-run `.json`/`.jsonl` pairs.

hrdr already has a retention sweep (`docs/sessions.md`, the `retention_*` config
keys, `crates/hrdr-agent/src/session/retention.rs`): idle sessions are
compressed to `.jsonl.zst`/`.json.zst` and then purged. The pile suggests either
the retention window is loose/off here, or the stored sub-agent transcripts and
jsonl trails are outside what it sweeps.

## What it would take

- Survey first (read-only): per slug, how many sessions, sizes, ages, which are
  compressed, which are sub-agent transcripts; report what dominates.
- Decide the policy with the owner before deleting anything: what to keep (the
  active/recent sessions per project), whether to compress older ones instead,
  and whether the retention config should be tightened so it does not pile up
  again (sweep on startup?).
- Then prune deliberately: no blind `rm`; keep the running sessions' files, the
  hub's live sessions and anything the hub/remote nodes still reference.
- If the sweep misses sub-agent transcripts or older jsonl trails, fix the sweep
  so the cleanup is policy, not a one-off.
