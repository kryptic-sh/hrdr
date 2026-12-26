# `/resume <name>` takes the text as an id first

Raised 2026-12-26.

**Open:** `resolve_session` (`crates/hrdr-agent/src/session/mod.rs`) makes an id
of the text and loads that session if there is one, before it looks at names. An
id stays when its session is renamed, so a name can lead to another session:

- `/resume api old ` with a space behind it opens the session with the id
  `api-old`, although that was renamed and another one is called "api old".
  Without the space, `Enter` fills in the right id
  (`enter_completes_a_name_that_is_the_id_of_a_renamed_session`).
- A session of another folder cannot be opened by its name if it has the same id
  as a renamed one here.

**Options:** look at names before ids, which changes what `/resume <id>` means
where a name equals another session's id; or compare the folder as well, for the
second case.
