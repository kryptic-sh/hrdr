/// Hard cap on the injected workspace map, in bytes. It is per-task context a
/// sub-agent pays for on every turn of its run, so it stays a map, not an
/// inventory: two levels of directories and the workspace crates, nothing else.
/// `a, b, c … and 4 more` — a file list short enough to sit inside one sentence.
fn short_file_list(files: &[String], max: usize) -> String {
    let shown: Vec<&str> = files.iter().take(max).map(String::as_str).collect();
    let rest = files.len().saturating_sub(shown.len());
    let mut s = shown.join(", ");
    if rest > 0 {
        s.push_str(&format!(" … and {rest} more"));
    }
    s
}

pub(crate) const WORKSPACE_MAP_MAX: usize = 1500;

/// Top-level directories (2 levels, dirs only, `.gitignore`-honouring) plus, for
/// a cargo workspace, its member crate paths — the layout a freshly spawned
/// sub-agent would otherwise have to discover or, worse, invent. `None` when
/// there is nothing worth saying (an empty or non-project directory).
///
/// Capped at [`WORKSPACE_MAP_MAX`]: the member list is the part that stops
/// hallucinated crate names, so when the budget runs out it is the directory
/// lines that get elided, not the crates.
pub(crate) fn workspace_map(
    root: &std::path::Path,
    policy: &hrdr_tools::SandboxPolicy,
) -> Option<String> {
    use std::collections::{
        BTreeMap,
        BTreeSet,
    };
    // Two levels of directories. `ignore` skips dotdirs and anything
    // `.gitignore`d, so `target/`, `node_modules/` and friends stay out.
    let mut tops: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for entry in hrdr_tools::TreeWalkBuilder::new(root, policy)
        .max_depth(2)
        .build()
        .flatten()
    {
        if !entry.file_type().is_some_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        let mut parts = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_string());
        // The root itself has no components — skipped by the `else` below.
        let Some(top) = parts.next() else {
            continue;
        };
        match parts.next() {
            Some(child) => {
                tops.entry(top).or_default().insert(child);
            }
            None => {
                tops.entry(top).or_default();
            }
        }
    }

    // Cargo workspace members, glob patterns expanded to the real directories —
    // the verified spelling of every crate path in the repo.
    let members_line = workspace_members(root).map(|members| {
        format!(
            "cargo workspace members: {}\n",
            short_file_list(&members, 40)
        )
    });

    // An empty or non-project directory has nothing worth a section.
    if tops.is_empty() && members_line.is_none() {
        return None;
    }

    let mut out = String::from("Workspace layout (verified — don't guess paths):\n");
    // Reserve room for the members line and the elision note up front, so the
    // parts that matter most are never the ones cut.
    let reserved = members_line.as_ref().map_or(0, String::len) + 48;
    let budget = WORKSPACE_MAP_MAX.saturating_sub(out.len() + reserved);
    let mut used = 0usize;
    let mut elided = 0usize;
    for (top, children) in &tops {
        let kids: Vec<String> = children.iter().take(12).cloned().collect();
        let more = children.len().saturating_sub(kids.len());
        let mut line = format!("  {top}/");
        if !kids.is_empty() {
            line.push_str(&format!(" → {}", kids.join(", ")));
            if more > 0 {
                line.push_str(&format!(", … +{more}"));
            }
        }
        line.push('\n');
        if used + line.len() > budget {
            elided += 1;
            continue;
        }
        used += line.len();
        out.push_str(&line);
    }
    if elided > 0 {
        out.push_str(&format!("  … and {elided} more top-level dir(s)\n"));
    }
    if let Some(line) = members_line {
        out.push_str(&line);
    }
    // Belt and braces: the reservations above keep this from firing, but a map
    // that grew past the cap must be cut rather than shipped.
    if out.len() > WORKSPACE_MAP_MAX {
        let mut cut = WORKSPACE_MAP_MAX;
        while cut > 0 && !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str("…\n");
    }
    Some(out)
}

/// A cargo workspace's member directories, read from `root/Cargo.toml` and glob-
/// expanded (`crates/*` → the crate dirs that actually exist). `None` when there
/// is no root manifest or no `[workspace]` in it.
fn workspace_members(root: &std::path::Path) -> Option<Vec<String>> {
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).ok()?;
    // `Table`, not `Value` — a `Value`'s `FromStr` parses one value since toml 1.0,
    // so a manifest fails to parse and the sub-agent silently loses its crate paths.
    let doc: toml::Table = manifest.parse().ok()?;
    let members = doc.get("workspace")?.get("members")?.as_array()?;
    let mut out: Vec<String> = Vec::new();
    for pattern in members.iter().filter_map(|m| m.as_str()) {
        if pattern.contains('*') {
            let Ok(paths) = glob::glob(&root.join(pattern).to_string_lossy()) else {
                continue;
            };
            let mut hits: Vec<String> = paths
                .flatten()
                .filter(|p| p.join("Cargo.toml").is_file())
                .filter_map(|p| {
                    p.strip_prefix(root)
                        .ok()
                        .map(|r| r.to_string_lossy().replace('\\', "/"))
                })
                .collect();
            hits.sort();
            out.extend(hits);
        } else if root.join(pattern).join("Cargo.toml").is_file() {
            out.push(pattern.to_string());
        }
    }
    (!out.is_empty()).then_some(out)
}
