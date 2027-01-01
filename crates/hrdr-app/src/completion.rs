//! Representation-independent completion logic shared by hrdr's frontends:
//! ranking slash commands against a `/…` query, detecting an in-progress `@file`
//! mention, and ranking `@file` paths. Pure over strings + the `SLASH_COMMANDS`
//! registry — the popup/rendering is the frontend's job.

use crate::{
    SLASH_COMMANDS,
    resolve_alias,
};
use std::time::{
    SystemTime,
    UNIX_EPOCH,
};

/// Memoized `/resume` session listing for [`arg_completions`], which runs on
/// every keystroke while the argument is being typed — a full `list_sessions`
/// walk (read_dir + a stat per file + sort) per keystroke otherwise.
///
/// Keyed by the command prefix typed so far (stable while the argument itself
/// changes) and revalidated against the sessions tree's change signature, so a
/// session saved mid-typing still appears. The signature is the base dir's
/// mtime plus each per-cwd subdir's name + mtime: every session write, delete
/// and compression is an atomic rename inside a subdir, which bumps that
/// subdir's mtime (same granularity caveat as the per-file `meta_cache` in
/// `hrdr-agent::session`).
struct ResumeSessionCache {
    prefix: String,
    unix_style_paths: bool,
    signature: Vec<(String, SystemTime)>,
    sessions: Vec<crate::SessionMeta>,
}

fn resume_session_signature(store: &crate::SessionStore) -> Vec<(String, SystemTime)> {
    let base = store.root();
    let base_mtime = std::fs::metadata(base)
        .and_then(|m| m.modified())
        .unwrap_or(UNIX_EPOCH);
    let mut sig = vec![(base.display().to_string(), base_mtime)];
    if let Ok(entries) = std::fs::read_dir(base) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir()
                && let Ok(mtime) = entry.metadata().and_then(|m| m.modified())
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
            {
                sig.push((name.to_string(), mtime));
            }
        }
    }
    sig.sort();
    sig
}

/// The memo itself — module-level so tests can assert the memoization ran (a
/// cache that never hits would pass every behavior test while still re-walking
/// per keystroke).
static RESUME_SESSION_CACHE: std::sync::OnceLock<std::sync::Mutex<Option<ResumeSessionCache>>> =
    std::sync::OnceLock::new();

/// The `/resume` session rows for `prefix`, served from the memo when the
/// prefix, path style and the sessions tree are unchanged. Completion currently
/// displays only id/name, but the cached metadata also carries read diagnostics.
fn resume_sessions(
    store: &crate::SessionStore,
    prefix: &str,
    unix_style_paths: bool,
) -> Vec<crate::SessionMeta> {
    let signature = resume_session_signature(store);
    let mut guard = RESUME_SESSION_CACHE
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if let Some(cached) = guard.as_ref()
        && cached.prefix == prefix
        && cached.unix_style_paths == unix_style_paths
        && cached.signature == signature
    {
        return cached.sessions.clone();
    }
    let sessions = crate::list_sessions_in(store, unix_style_paths);
    *guard = Some(ResumeSessionCache {
        prefix: prefix.to_string(),
        unix_style_paths,
        signature,
        sessions: sessions.clone(),
    });
    sessions
}

/// Whether a registry entry is an alias row (its name resolves to a different
/// canonical command). Aliases never render in the completion list — they only
/// widen matching for their canonical entry.
fn is_alias(name: &str) -> bool {
    let n = name.trim_start_matches('/');
    resolve_alias(n) != n
}

/// Commands matching the in-progress `/…` input (empty once a space is typed).
///
/// Matches the query (the text after `/`) against the command name, its
/// aliases (e.g. `/clear` surfaces `/new`), and its description
/// (case-insensitive substring), so e.g. `/list` surfaces `/help`
/// ("list commands"). Alias rows themselves never appear in the results — the
/// canonical command is shown instead. Ranked: name-prefix, alias-prefix,
/// name-substring, alias-substring, then description-substring.
pub fn slash_completions(input: &str) -> Vec<(&'static str, &'static str)> {
    let Some(query) = input.strip_prefix('/') else {
        return Vec::new();
    };
    if query.chars().any(char::is_whitespace) {
        return Vec::new();
    }
    if query.is_empty() {
        return SLASH_COMMANDS
            .iter()
            .filter(|c| !is_alias(c.name))
            .map(|c| (c.name, c.description))
            .collect();
    }
    let q = query.to_ascii_lowercase();
    let mut scored: Vec<(u8, (&'static str, &'static str))> = Vec::new();
    for c in SLASH_COMMANDS {
        let (name, desc) = (c.name, c.description);
        if is_alias(name) {
            continue;
        }
        let nl = name.trim_start_matches('/').to_ascii_lowercase();
        let name_rank = if nl.starts_with(&q) {
            Some(0)
        } else if nl.contains(&q) {
            Some(2)
        } else {
            None
        };
        // The best rank across this command's aliases (registry rows that
        // resolve to it).
        let alias_rank = SLASH_COMMANDS
            .iter()
            .filter(|c| is_alias(c.name) && resolve_alias(c.name.trim_start_matches('/')) == nl)
            .filter_map(|c| {
                let al = c.name.trim_start_matches('/').to_ascii_lowercase();
                if al.starts_with(&q) {
                    Some(1)
                } else if al.contains(&q) {
                    Some(3)
                } else {
                    None
                }
            })
            .min();
        let desc_rank = desc.to_ascii_lowercase().contains(&q).then_some(4u8);
        let Some(rank) = [name_rank, alias_rank, desc_rank]
            .into_iter()
            .flatten()
            .min()
        else {
            continue;
        };
        scored.push((rank, (name, desc)));
    }
    scored.sort_by_key(|(r, _)| *r); // stable: preserves list order within a rank
    scored.into_iter().map(|(_, c)| c).collect()
}

/// If an `@…` file mention is being typed at the end of `input`, return the byte
/// offset of the `@` and the partial query after it. Requires the `@` to start a
/// token (preceded by start-of-input or whitespace) with no whitespace after it.
pub fn active_file_token(input: &str) -> Option<(usize, String)> {
    let at = input.rfind('@')?;
    // Must start a token.
    if at > 0 {
        let prev = input[..at].chars().next_back()?;
        if !prev.is_whitespace() {
            return None;
        }
    }
    let query = &input[at + 1..];
    if query.chars().any(char::is_whitespace) {
        return None;
    }
    Some((at, query.to_string()))
}

/// Rank file paths against an `@file` `query` and return the best (up to 8).
/// Empty query keeps input order (shortest paths first); otherwise basename
/// prefix-matches rank above anywhere-substring matches, ties broken by shorter
/// path then lexicographically. Case-insensitive.
///
/// Each entry is `(path, lowercase_path)` — the lowercase form is precomputed
/// once when [`crate::spawn_file_index`] builds the index, off the UI thread,
/// so a keystroke's ranking pass does one lowercase per *query*, not one per
/// indexed path.
pub fn rank_file_matches(files: &[(String, String)], query: &str) -> Vec<String> {
    let q = query.to_ascii_lowercase();
    let mut scored: Vec<(u8, usize, &String)> = files
        .iter()
        .filter_map(|(p, lp)| {
            if q.is_empty() {
                return Some((1u8, p.len(), p));
            }
            let base = lp.rsplit('/').next().unwrap_or(lp);
            if base.starts_with(&q) {
                Some((0, p.len(), p))
            } else if lp.contains(&q) {
                Some((1, p.len(), p))
            } else {
                None
            }
        })
        .collect();
    // Only the top 8 are ever returned, but the index can hold tens of
    // thousands of entries, so sorting all of them on every `@` keystroke is
    // O(F log F). Select the 8 smallest in O(F), then order just those — the
    // comparator is a strict total order (tier, then length, then path), so the
    // selected set matches the full sort's prefix exactly.
    let order = |a: &(u8, usize, &String), b: &(u8, usize, &String)| {
        a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(b.2))
    };
    let keep = scored.len().min(8);
    if keep < scored.len() {
        scored.select_nth_unstable_by(keep - 1, &order);
    }
    scored[..keep].sort_by(&order);
    scored
        .into_iter()
        .take(keep)
        .map(|(_, _, p)| p.clone())
        .collect()
}

/// Byte offset of the argument start, given the command text AFTER the sigil
/// (what follows `/` or `:`). The first whitespace run ends the command name;
/// the argument starts at the first non-whitespace byte after it. `None` when
/// the text has no whitespace at all (nothing typed after the command name).
pub fn command_arg_offset(rest: &str) -> Option<usize> {
    let ws = rest.find(char::is_whitespace)?;
    let after = &rest[ws..];
    Some(1 + ws + (after.len() - after.trim_start().len()))
}

/// Argument completion for a slash (`/cmd partial…`) or command
/// (`:name partial…`) input: candidates for the argument being typed, matched
/// against everything after the command name (so multi-word values like
/// session names still complete). Returns the byte offset where the argument
/// starts plus `(value, description)` rows ranked name-prefix → substring →
/// description-substring; `None` when the input has no argument yet, the
/// command takes no completable argument, nothing matches, or a space follows
/// an argument that is a row's value or description in full.
pub fn arg_completions(
    input: &str,
    commands: &[crate::Command],
    unix_style_paths: bool,
) -> Option<(usize, Vec<(String, String)>)> {
    arg_completions_in(
        &crate::SessionStore::at_default(),
        input,
        commands,
        unix_style_paths,
    )
}

/// [`arg_completions`] in `store`'s layout: `/resume` rows are listed from
/// `store`'s root.
pub fn arg_completions_in(
    store: &crate::SessionStore,
    input: &str,
    commands: &[crate::Command],
    unix_style_paths: bool,
) -> Option<(usize, Vec<(String, String)>)> {
    let (sigil, rest) = match input.chars().next()? {
        c @ ('/' | ':') => (c, &input[1..]),
        _ => return None,
    };
    // Split "cmd" from the argument: the first whitespace run ends the name.
    let ws = rest.find(char::is_whitespace)?;
    let cmd = &rest[..ws];
    let arg_start = command_arg_offset(rest)?;
    let partial = &input[arg_start..];

    let set = |vals: &[(&str, &str)]| -> Vec<(String, String)> {
        vals.iter()
            .map(|(v, d)| ((*v).to_string(), (*d).to_string()))
            .collect()
    };
    let candidates: Vec<(String, String)> = if sigil == ':' {
        // A command's frontmatter-declared argument values.
        let key = crate::command_match_key(cmd);
        commands
            .iter()
            .find(|c| crate::command_match_key(&c.name) == key)?
            .args
            .iter()
            .map(|a| (a.clone(), String::new()))
            .collect()
    } else {
        match resolve_alias(cmd).as_str() {
            "statusbar" => set(&[
                ("none", "hide the status bar"),
                ("truncate", "one line"),
                ("wrap", "as many lines as needed"),
            ]),
            "verbose" => set(&[("on", "expand every tool block"), ("off", "collapse them")]),
            "thinking" => set(&[
                ("on", "show model reasoning blocks in full"),
                ("off", "fold reasoning behind summaries"),
            ]),
            // The argument is any text, so `clear` is offered only to somebody who
            // begins to type it: a search for "ar" must stay one.
            "find" => {
                if partial.is_empty() || !"clear".starts_with(&partial.to_ascii_lowercase()) {
                    return None;
                }
                set(&[("clear", "drop the search")])
            }
            "theme" => {
                let mut rows: Vec<(String, String)> = crate::theme_choices(unix_style_paths)
                    .into_iter()
                    .map(|c| (c.name, c.source))
                    .collect();
                rows.push(("reset".to_string(), "back to the default".to_string()));
                rows
            }
            "resume" => resume_sessions(store, &input[..arg_start], unix_style_paths)
                .into_iter()
                .map(|m| (m.id, m.name))
                .collect(),
            _ => return None,
        }
    };

    // A space ends an argument that is complete, as after an accepted row: Enter
    // must not put another row in its place. In any other it may be the space
    // inside a name that is still being typed.
    let finished = partial.trim_end();
    if finished.len() < partial.len()
        && candidates
            .iter()
            .any(|(v, d)| v.eq_ignore_ascii_case(finished) || d.eq_ignore_ascii_case(finished))
    {
        return None;
    }

    let q = partial.to_ascii_lowercase();
    let mut scored: Vec<(u8, (String, String))> = candidates
        .into_iter()
        .filter_map(|(v, d)| {
            let vl = v.to_ascii_lowercase();
            let rank = if q.is_empty() || vl.starts_with(&q) {
                0
            } else if vl.contains(&q) {
                1
            } else if d.to_ascii_lowercase().contains(&q) {
                2
            } else {
                return None;
            };
            Some((rank, (v, d)))
        })
        .collect();
    if scored.is_empty() {
        return None;
    }
    scored.sort_by_key(|(r, _)| *r); // stable: keeps candidate order within a rank
    Some((arg_start, scored.into_iter().map(|(_, c)| c).collect()))
}

/// Rank sub-agent names against an `@…` `query`: name-prefix matches first,
/// then anywhere-substring, ties broken lexicographically. Case-insensitive;
/// an empty query keeps input order. The mention popup lists these above the
/// file matches (an `@name` token routes to that sub-agent when it matches —
/// see `extract_agent_mention`).
pub fn rank_agent_matches(names: &[String], query: &str) -> Vec<String> {
    let q = query.to_ascii_lowercase();
    let mut scored: Vec<(u8, &String)> = names
        .iter()
        .filter_map(|n| {
            if q.is_empty() {
                return Some((1u8, n));
            }
            let nl = n.to_ascii_lowercase();
            if nl.starts_with(&q) {
                Some((0, n))
            } else if nl.contains(&q) {
                Some((1, n))
            } else {
                None
            }
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(b.1)));
    scored.into_iter().map(|(_, n)| n.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_completions_prefix_ranks_first() {
        let names = |i: &str| {
            slash_completions(i)
                .iter()
                .map(|(n, _)| *n)
                .collect::<Vec<_>>()
        };
        assert_eq!(names("/he").first(), Some(&"/help"));
        // Name-prefix matches rank first (/compact, /cwd start with c);
        // /compact is the earliest such canonical in registry order.
        assert_eq!(names("/c").first(), Some(&"/compact"));
        assert!(names("/c").contains(&"/cwd"));
        // Description match: "/list" surfaces "/help" ("list commands").
        assert!(names("/list").contains(&"/help"));
        assert!(!names("/list").contains(&"/new"));
        // A space kills completion; non-slash input yields nothing.
        assert!(names("/help ").is_empty());
        assert!(names("hello").is_empty());
        // Bare slash returns every canonical command — alias rows are hidden.
        let canonical = SLASH_COMMANDS.iter().filter(|c| !is_alias(c.name)).count();
        assert_eq!(names("/").len(), canonical);
        assert!(canonical < SLASH_COMMANDS.len(), "aliases exist to hide");
    }

    #[test]
    fn aliases_match_but_never_render() {
        let names = |i: &str| {
            slash_completions(i)
                .iter()
                .map(|(n, _)| *n)
                .collect::<Vec<_>>()
        };
        // Typing an alias surfaces its canonical command…
        assert_eq!(names("/clear").first(), Some(&"/new"));
        assert_eq!(names("/cost").first(), Some(&"/usage"));
        assert_eq!(names("/health").first(), Some(&"/doctor"));
        // …also when another command has the alias in its name.
        assert_eq!(names("/load").first(), Some(&"/resume"));
        // …and alias rows themselves never appear anywhere in the list.
        for i in ["/", "/c", "/new", "/us", "/h"] {
            assert!(
                names(i).iter().all(|n| !is_alias(n)),
                "alias row rendered for input {i:?}: {:?}",
                names(i)
            );
        }
        // A canonical name still outranks an alias on the same prefix:
        // "/re" prefix-matches /rename, /resume, /reload (rank 0)
        // before /new via its "reset" alias (rank 1).
        let re = names("/re");
        let new_pos = re.iter().position(|n| *n == "/new");
        assert!(re.contains(&"/rename") && re.contains(&"/resume"));
        assert!(new_pos > re.iter().position(|n| *n == "/rename"));
    }

    #[test]
    fn active_file_token_detection() {
        assert_eq!(active_file_token("@"), Some((0, String::new())));
        assert_eq!(
            active_file_token("look at @src/ma"),
            Some((8, "src/ma".into()))
        );
        assert_eq!(active_file_token("me@host"), None); // not a token boundary
        assert_eq!(active_file_token("@src/main.rs and"), None); // completed
        assert_eq!(active_file_token("hello world"), None); // no @
    }

    #[test]
    fn arg_completions_complete_enum_theme_and_command_arguments() {
        let commands = vec![crate::Command {
            name: "deploy".to_string(),
            description: String::new(),
            body: "…".to_string(),
            source: "test".to_string(),
            source_path: None,
            args: vec!["staging".to_string(), "production".to_string()],
            model_invocable: true,
        }];
        let vals = |i: &str| {
            arg_completions(i, &commands, true)
                .map(|(_, rows)| rows.into_iter().map(|(v, _)| v).collect::<Vec<_>>())
                .unwrap_or_default()
        };
        // Enum arguments: prefix match, and the empty partial lists all.
        assert_eq!(vals("/statusbar tr"), vec!["truncate"]);
        // Dispatch-level alt names and registry aliases both resolve.
        assert_eq!(vals("/verbose o").len(), 2); // on, off
        assert_eq!(vals("/thinking o").len(), 2); // on, off
        // A search is free text: only the beginning of `clear` offers it, not a
        // text that occurs in it or in its description.
        for name in ["/find", "/search"] {
            assert_eq!(vals(&format!("{name} cl")), vec!["clear"]);
            for text in ["", "ar", "the", "clearly"] {
                assert!(vals(&format!("{name} {text}")).is_empty(), "{name} {text}");
            }
        }
        // Theme names come from the registry (built-ins are always there).
        assert!(vals("/theme dra").contains(&"dracula".to_string()));
        assert!(vals("/theme re").contains(&"reset".to_string()));
        // A space ends an argument that is complete, and no other: it may be
        // the one inside a value.
        let mut spaced = commands.clone();
        spaced[0].args = vec!["eu west".to_string()];
        assert!(arg_completions(":deploy eu ", &spaced, true).is_some());
        assert!(arg_completions(":deploy eu west ", &spaced, true).is_none());
        spaced[0].args.push("eu".to_string());
        assert!(arg_completions(":deploy eu ", &spaced, true).is_none());
        assert!(arg_completions(":deploy EU ", &spaced, true).is_none());
        // Command arguments come from the frontmatter `args:` list.
        assert_eq!(vals(":deploy st"), vec!["staging"]);
        assert_eq!(vals(":deploy ").len(), 2);
        // No argument yet, unknown command, or no match → nothing.
        assert!(arg_completions("/statusbar", &commands, true).is_none());
        assert!(arg_completions("/help x", &commands, true).is_none());
        assert!(arg_completions("/statusbar zz", &commands, true).is_none());
        assert!(arg_completions("hello there", &commands, true).is_none());
        // The offset points at the argument, past the whitespace run.
        let (start, _) = arg_completions("/verbose   off", &commands, true).unwrap();
        assert_eq!(&"/verbose   off"[start..], "off");
    }

    #[test]
    fn rank_agent_matches_prefix_then_substring() {
        let names: Vec<String> = ["reviewer", "planner", "code-reviewer"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            rank_agent_matches(&names, "rev"),
            vec!["reviewer".to_string(), "code-reviewer".to_string()]
        );
        assert_eq!(rank_agent_matches(&names, "").len(), 3);
        assert!(rank_agent_matches(&names, "zzz").is_empty());
        // Case-insensitive.
        assert_eq!(
            rank_agent_matches(&names, "PLAN"),
            vec!["planner".to_string()]
        );
    }

    #[test]
    fn rank_file_matches_prefers_basename_prefix() {
        let files = vec![
            ("src/main.rs".to_string(), "src/main.rs".to_string()),
            (
                "src/app/main_loop.rs".to_string(),
                "src/app/main_loop.rs".to_string(),
            ),
            (
                "docs/mainframe.md".to_string(),
                "docs/mainframe.md".to_string(),
            ),
            ("other.rs".to_string(), "other.rs".to_string()),
        ];
        let out = rank_file_matches(&files, "main");
        // Basename prefix matches come first (main.rs, main_loop.rs, mainframe.md),
        // ordered by path length; "other.rs" doesn't match at all.
        assert_eq!(out.first().map(String::as_str), Some("src/main.rs"));
        assert!(!out.iter().any(|p| p == "other.rs"));
        // Empty query keeps everything (shortest first) capped at 8.
        assert_eq!(rank_file_matches(&files, "").len(), 4);
    }

    /// Only `/` separates index entries; a `\` is part of a unix file name. So
    /// `x\b.txt` is one file whose name merely contains `b.txt`, and ranks below
    /// a real `b.txt` basename even though its path is shorter. A ranking that
    /// split on `\` too would put it first. (Equal-length candidates cannot tell
    /// those apart: `/` also sorts before `\`.)
    #[test]
    fn rank_file_matches_splits_basenames_on_slash_only() {
        let files: Vec<(String, String)> = [r"x\b.txt", "aa/b.txt"]
            .into_iter()
            .map(|p| (p.to_string(), p.to_string()))
            .collect();
        assert_eq!(rank_file_matches(&files, "b.txt"), ["aa/b.txt", r"x\b.txt"]);
    }

    /// Ranking trusts the precomputed lowercase half of each entry — the
    /// case-insensitive contract is established when the index is built
    /// (`spawn_file_index`), not per keystroke. A mixed-case path must still
    /// match a lowercase query.
    #[test]
    fn rank_file_matches_uses_the_precomputed_lowercase_form() {
        let files = vec![
            (
                "SRC/App/Notes.md".to_string(),
                "src/app/notes.md".to_string(),
            ),
            ("docs/README".to_string(), "docs/readme".to_string()),
        ];
        // Basename prefix match against the lowercased path.
        assert_eq!(
            rank_file_matches(&files, "notes")
                .first()
                .map(String::as_str),
            Some("SRC/App/Notes.md")
        );
        // Anywhere-substring match, case-insensitively.
        assert_eq!(
            rank_file_matches(&files, "README")
                .first()
                .map(String::as_str),
            Some("docs/README")
        );
    }

    /// Over an index larger than the returned cap, the top-8 selection must
    /// produce exactly the prefix the full sort would — same entries, same
    /// order. The per-keystroke path is now O(F) selection rather than a full
    /// O(F log F) sort, so this pins that the two agree.
    #[test]
    fn rank_file_matches_caps_at_eight_in_sorted_order() {
        // 12 equal-length names, all matching the empty query: the tie-break is
        // lexicographic, so the first 8 of the sorted list win.
        let files: Vec<(String, String)> = (0..12)
            .map(|i| format!("f{i:02}.txt"))
            .map(|p| (p.clone(), p.clone()))
            .collect();
        let out = rank_file_matches(&files, "");
        assert_eq!(
            out,
            (0..8).map(|i| format!("f{i:02}.txt")).collect::<Vec<_>>()
        );
    }

    // ── /resume completion memo ────────────────────────────────────────────

    /// The `/resume` argument completion runs on every keystroke; the listing
    /// is memoized per prefix and refreshed when the sessions tree changes. A
    /// cache that never hit (always re-walking) or never invalidated (serving
    /// a stale list) both fail here.
    #[test]
    fn resume_completion_memoizes_and_refreshes_on_session_change() {
        let commands = Vec::new();
        let vals = |i: &str| {
            arg_completions(i, &commands, true)
                .map(|(_, rows)| rows.into_iter().map(|(v, _)| v).collect::<Vec<_>>())
                .unwrap_or_default()
        };
        hrdr_test_support::with_test_env(|tmp| {
            let cwd = tmp.path().join("proj").to_string_lossy().to_string();
            crate::Session::new(state("First", &cwd))
                .save("first", true)
                .unwrap();
            assert_eq!(vals("/resume fir"), vec!["first"]);

            // The first walk memoized the listing…
            let memo_hit = RESUME_SESSION_CACHE
                .get()
                .and_then(|m| m.lock().ok())
                .map(|g| g.is_some())
                .unwrap_or(false);
            assert!(memo_hit, "the /resume listing was memoized");

            // …a session saved mid-typing (same prefix) is picked up by the
            // change signature, not hidden behind the memo.
            crate::Session::new(state("Second", &cwd))
                .save("second", true)
                .unwrap();
            assert_eq!(vals("/resume sec"), vec!["second"]);

            // A second call on the unchanged tree serves the memo.
            assert_eq!(vals("/resume sec"), vec!["second"]);
            assert_eq!(vals("/resume ").len(), 2);
        });
    }

    #[test]
    fn resume_completion_restyles_cached_errors_without_changing_rows() {
        hrdr_test_support::with_test_env(|tmp| {
            let cwd = tmp.path().join(r"raw\cwd").to_string_lossy().into_owned();
            let path = crate::Session::new(state(r"Raw\name", &cwd))
                .save("valid", true)
                .unwrap();
            let broken = path.parent().unwrap().join("broken.json");
            let json = r#"{"version":"C:\\reason\\unchanged"}"#;
            std::fs::write(&broken, json).unwrap();
            let reason = serde_json::from_str::<crate::Session>(json)
                .unwrap_err()
                .to_string();
            let rows = arg_completions("/resume ", &[], true).unwrap();
            for style in [true, false, true] {
                assert_eq!(arg_completions("/resume ", &[], style).unwrap(), rows);
                let metas = resume_sessions(&crate::SessionStore::at_default(), "/resume ", style);
                let bad = metas.iter().find(|m| m.id == "broken").unwrap();
                assert_eq!(
                    bad.error.as_deref(),
                    Some(
                        format!(
                            "parsing {}: {reason}",
                            hrdr_tools::display_path(&broken, style)
                        )
                        .as_str()
                    )
                );
                let good = metas.iter().find(|m| m.id == "valid").unwrap();
                assert_eq!(good.cwd, cwd);
                assert_eq!(good.name, r"Raw\name");
                assert_eq!(good.path, path);
            }
        });
    }

    fn state(name: &str, cwd: &str) -> crate::SessionState {
        crate::SessionState {
            name: name.to_string(),
            model: "local://model".parse().unwrap(),
            base_url: "http://x/v1".to_string(),
            cwd: cwd.to_string(),
            messages: vec![hrdr_agent::Message::user("hi")],
            ..Default::default()
        }
    }
}
