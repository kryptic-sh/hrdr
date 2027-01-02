# Merging an old session folder can drop an older session of the same name

2027-01-02

**Open:** session ids are unique only within one folder
(`unique_session_id_in`). When an old folder is merged with a second old one, or
into a new one that already exists (`merge_dir_into` and `merge_legacy_folders`
in `crates/hrdr-agent/src/paths.rs`), two different sessions can share a file
name. The newer file wins and the source is deleted. `.json` and `.jsonl` are
compared separately, so the pair that is left can come from two sessions.

It takes an old folder beside a second old one or an existing new one, which a
build of `main` between releases can leave behind. An upgrade from a release
normally renames a single folder and loses nothing.

**What it takes:** move a clashing session, both files together, under a free
id, or leave that source folder in place and report it. Test with two folders
that each hold a different `first.json`.
