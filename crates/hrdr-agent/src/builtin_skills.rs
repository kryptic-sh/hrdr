//! Built-in skill bundles: embedded in the binary and extracted under the user
//! config skills directory so ordinary skill discovery loads them.
//!
//! Source files live in `src/templates/skills/<bundle>/`; `build.rs` embeds
//! every file of every bundle in [`BUILTIN_SKILL_FILES`]. [`extract_builtin_skills`]
//! writes them to `$XDG_CONFIG_HOME/hrdr/skills/.builtin/<bundle>/` with
//! owner-only permissions on Unix (0700 directories, 0600 files through
//! [`crate::write_atomic`]; Windows inherits the per-user profile ACL as every
//! other hrdr state file does — see [`hrdr_llm::owner_only_options`]).
//!
//! A `.fingerprint` marker records the SHA-256 of the embedded file set and each
//! extracted file's last embedded digest. When the fingerprint is unchanged,
//! extraction rewrites nothing except a file someone deleted (it is restored,
//! while every existing file keeps whatever local edits it has). When the
//! binary's bundle changes, the embedded copy is written; a file whose bytes
//! differ from the last embedded digest is a local edit and is left in place
//! rather than silently overwritten.
//!
//! **A missing or corrupt marker is conservative.** With no recorded digest to
//! compare against, every existing file that differs from the embedded copy is
//! treated as a user edit and kept — so after someone deletes or corrupts
//! `.fingerprint`, a later binary update leaves those differing files stale
//! rather than overwriting them. A file byte-identical to the embedded copy
//! still records its digest afresh, and deleting the file restores it from the
//! binary.
//!
//! Required-tool metadata is embedded with the binary, keyed by bundle name
//! ([`REQUIRED_TOOLS`]) — never read from the user-editable extracted
//! `SKILL.md`. Editing the extracted copy therefore cannot remove the tool gate
//! that hides a built-in skill from an agent whose tool set lacks the tools it
//! names.

use std::collections::BTreeMap;
use std::path::{
    Component,
    Path,
    PathBuf,
};

use anyhow::{
    Context,
    Result,
    anyhow,
    bail,
};
use serde::{
    Deserialize,
    Serialize,
};

use crate::skill_name::is_valid_skill_name;

include!(concat!(env!("OUT_DIR"), "/builtin_skills.rs"));

/// Directory under the user config skills dir holding extracted built-ins.
pub(crate) const EXTRACTED_DIRNAME: &str = ".builtin";

/// Marker file holding the fingerprint and per-file embedded digests.
const MARKER_FILENAME: &str = ".fingerprint";

/// Required tools for each built-in skill bundle, keyed by bundle name. The
/// gate is embedded metadata, never read from the extracted `SKILL.md`.
const REQUIRED_TOOLS: &[(&str, &[&str])] = &[(
    "nurture",
    &[
        "nurture_arm",
        "nurture_poll",
        "nurture_status",
        "nurture_ack",
    ],
)];

/// The tools `skill_name` requires, empty when it has no built-in tool
/// requirement. Keyed by bundle name, case-insensitively.
pub(crate) fn required_tools(skill_name: &str) -> &'static [&'static str] {
    REQUIRED_TOOLS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(skill_name))
        .map_or(&[], |(_, tools)| *tools)
}

/// Whether every tool `skill_name` requires is reported by `has_tool`.
pub(crate) fn required_tools_available(skill_name: &str, has_tool: impl Fn(&str) -> bool) -> bool {
    required_tools(skill_name).iter().all(|tool| has_tool(tool))
}

/// Whether `name` is one of hrdr's built-in skill bundles.
pub(crate) fn is_builtin_skill(name: &str) -> bool {
    BUILTIN_SKILL_FILES
        .iter()
        .any(|(bundle, _, _)| bundle.eq_ignore_ascii_case(name))
}

/// The extracted root under hrdr's config directory:
/// `$XDG_CONFIG_HOME/hrdr/skills/.builtin`.
pub(crate) fn extracted_root() -> Option<PathBuf> {
    Some(crate::config_dir()?.join("skills").join(EXTRACTED_DIRNAME))
}

/// Extract every embedded built-in skill bundle into the user config skills
/// directory. Called once at hrdr startup before any skill discovery; safe to
/// call again (an unchanged fingerprint leaves existing files untouched).
pub fn extract_builtin_skills() -> Result<()> {
    let root = extracted_root()
        .ok_or_else(|| anyhow!("cannot locate hrdr's config directory for built-in skills"))?;
    extract_builtin_skills_to(&root)
        .with_context(|| format!("extracting built-in skills to {}", root.display()))
}

/// [`extract_builtin_skills`] into an explicit `.builtin` root (tests use this
/// with a private temp directory).
pub(crate) fn extract_builtin_skills_to(root: &Path) -> Result<()> {
    extract_to(root, BUILTIN_SKILL_FILES)
}

/// What `.fingerprint` holds: the embedded file-set digest and, per extracted
/// file, the digest of the embedded bytes it came from.
#[derive(Debug, Default, Serialize, Deserialize)]
struct ExtractionMarker {
    fingerprint: String,
    #[serde(default)]
    files: BTreeMap<String, String>,
}

/// Digest of the embedded bundle set: every bundle name, relative path, byte
/// length and bytes, in table order. Stable across runs and machines.
fn fingerprint(files: &[(&str, &str, &[u8])]) -> String {
    let mut bytes = Vec::new();
    for (bundle, relative, content) in files {
        bytes.extend_from_slice(bundle.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(relative.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&(content.len() as u64).to_le_bytes());
        bytes.extend_from_slice(content);
    }
    hrdr_llm::sha256_hex(&bytes)
}

/// Turn a `/`-separated relative path from the embedded table into a path under
/// `root`, refusing anything that could escape it.
fn safe_relative_path(relative: &str) -> Option<PathBuf> {
    if relative.is_empty() || relative.contains('\\') {
        return None;
    }
    let path = Path::new(relative);
    if path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// The extraction target for one embedded file, validating both path parts. The
/// bundle name must be a valid skill name ([`crate::skill_name`]): no
/// separators, dots or traversal for the path to resolve.
fn target_path(root: &Path, bundle: &str, relative: &str) -> Result<PathBuf> {
    if !is_valid_skill_name(bundle) {
        bail!("invalid built-in skill bundle name `{bundle}`");
    }
    let relative = safe_relative_path(relative)
        .ok_or_else(|| anyhow!("invalid built-in skill file path `{relative}`"))?;
    Ok(root.join(bundle).join(relative))
}

/// Write `bytes` to `target` owner-only, creating every missing directory from
/// `root` down to its parent owner-only on Unix first. `create_dir_owner_only`
/// tightens only the directory it is given, so each level is created and
/// tightened in turn — `create_dir_all` would leave an intermediate directory
/// at the process umask. `write_atomic` sets the file itself to 0600 on Unix
/// from creation.
fn write_file(root: &Path, target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| anyhow!("built-in skill path {} has no parent", target.display()))?;
    let relative_parent = parent.strip_prefix(root).with_context(|| {
        format!(
            "built-in skill path {} is outside the extraction root {}",
            target.display(),
            root.display()
        )
    })?;
    let mut dir = root.to_path_buf();
    crate::auth::create_dir_owner_only(&dir)?;
    for component in relative_parent.components() {
        let Component::Normal(part) = component else {
            bail!(
                "built-in skill path {} is outside the extraction root {}",
                target.display(),
                root.display()
            );
        };
        dir.push(part);
        crate::auth::create_dir_owner_only(&dir)?;
    }
    crate::write_atomic(target, bytes)?;
    Ok(())
}

/// Whether an existing file is a local edit rather than the copy a previous
/// extraction wrote. `recorded` is the digest the marker stored for the file's
/// last embedded version; an empty or missing digest means there is no known
/// unedited copy to compare against, so the file is treated as user-owned.
fn is_local_edit(existing: &[u8], recorded: Option<&str>) -> bool {
    match recorded {
        Some(recorded) if !recorded.is_empty() => recorded != hrdr_llm::sha256_hex(existing),
        _ => true,
    }
}

fn extract_to(root: &Path, files: &[(&str, &str, &[u8])]) -> Result<()> {
    let expected = fingerprint(files);
    let marker_path = root.join(MARKER_FILENAME);
    let marker = std::fs::read_to_string(&marker_path)
        .ok()
        .and_then(|text| serde_json::from_str::<ExtractionMarker>(&text).ok());
    let unchanged_binary = marker
        .as_ref()
        .is_some_and(|marker| marker.fingerprint == expected);

    if unchanged_binary {
        // The binary's copy did not change: leave every existing file exactly as
        // it is (local edits included), restoring only one that went missing.
        for (bundle, relative, content) in files {
            let target = target_path(root, bundle, relative)?;
            if !target.exists() {
                write_file(root, &target, content)?;
            }
        }
        return Ok(());
    }

    let mut next_files = BTreeMap::new();
    for (bundle, relative, content) in files {
        let key = format!("{bundle}/{relative}");
        let target = target_path(root, bundle, relative)?;
        let embedded_hash = hrdr_llm::sha256_hex(content);
        match std::fs::read(&target).ok() {
            Some(existing) if existing == *content => {
                next_files.insert(key, embedded_hash);
            }
            Some(existing) => {
                let recorded = marker
                    .as_ref()
                    .and_then(|marker| marker.files.get(&key))
                    .map(String::as_str);
                if is_local_edit(&existing, recorded) {
                    // Keep the user's edit and remember the old embedded digest
                    // (or the empty sentinel) so a later bundle update still sees
                    // it as edited rather than overwriting it.
                    next_files.insert(key, recorded.unwrap_or_default().to_string());
                } else {
                    write_file(root, &target, content)?;
                    next_files.insert(key, embedded_hash);
                }
            }
            None => {
                write_file(root, &target, content)?;
                next_files.insert(key, embedded_hash);
            }
        }
    }
    let marker = ExtractionMarker {
        fingerprint: expected,
        files: next_files,
    };
    let marker_bytes = serde_json::to_vec_pretty(&marker)?;
    write_file(root, &marker_path, &marker_bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    }

    fn marker(root: &Path) -> ExtractionMarker {
        serde_json::from_str(
            &std::fs::read_to_string(root.join(MARKER_FILENAME)).expect("marker written"),
        )
        .expect("marker is valid JSON")
    }

    const V1: &[(&str, &str, &[u8])] = &[
        (
            "alpha",
            "SKILL.md",
            b"---\nname: alpha\ndescription: v1\n---\nv1 body\n",
        ),
        ("alpha", "references/guide.md", b"v1 guide\n"),
    ];

    /// First extraction writes every file owner-only and records a marker with
    /// the embedded file-set fingerprint and per-file digests; a second call
    /// with the same bundle restores nothing and preserves a local edit.
    #[test]
    fn extraction_is_idempotent_and_keeps_local_edits() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("skills").join(EXTRACTED_DIRNAME);

        extract_to(&root, V1).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("alpha/SKILL.md")).unwrap(),
            std::str::from_utf8(V1[0].2).unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(root.join("alpha/references/guide.md")).unwrap(),
            "v1 guide\n"
        );
        let first_marker = marker(&root);
        assert_eq!(first_marker.fingerprint, fingerprint(V1));
        assert_eq!(
            first_marker.files.get("alpha/SKILL.md").map(String::as_str),
            Some(hrdr_llm::sha256_hex(V1[0].2).as_str())
        );
        assert_eq!(
            first_marker
                .files
                .get("alpha/references/guide.md")
                .map(String::as_str),
            Some(hrdr_llm::sha256_hex(V1[1].2).as_str())
        );

        // A local edit survives an unchanged extraction; so does the marker.
        std::fs::write(root.join("alpha/SKILL.md"), "LOCAL EDIT\n").unwrap();
        extract_to(&root, V1).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("alpha/SKILL.md")).unwrap(),
            "LOCAL EDIT\n"
        );
        assert_eq!(marker(&root).fingerprint, fingerprint(V1));

        // A deleted built-in file is restored; the local edit stays.
        std::fs::remove_file(root.join("alpha/references/guide.md")).unwrap();
        extract_to(&root, V1).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("alpha/references/guide.md")).unwrap(),
            "v1 guide\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("alpha/SKILL.md")).unwrap(),
            "LOCAL EDIT\n"
        );
    }

    /// A changed embedded bundle updates untouched files and writes new ones,
    /// but leaves a locally edited file alone across later updates too.
    #[test]
    fn a_changed_bundle_updates_files_and_preserves_local_edits() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(EXTRACTED_DIRNAME);
        extract_to(&root, V1).unwrap();
        std::fs::write(root.join("alpha/SKILL.md"), "MY LOCAL SKILL\n").unwrap();

        const V2: &[(&str, &str, &[u8])] = &[
            (
                "alpha",
                "SKILL.md",
                b"---\nname: alpha\ndescription: v2\n---\nv2 body\n",
            ),
            ("alpha", "references/guide.md", b"v2 guide\n"),
            ("alpha", "references/new.md", b"new reference\n"),
        ];
        extract_to(&root, V2).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("alpha/SKILL.md")).unwrap(),
            "MY LOCAL SKILL\n",
            "a local edit is not overwritten by a bundle update"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("alpha/references/guide.md")).unwrap(),
            "v2 guide\n",
            "an unedited file follows the binary's copy"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("alpha/references/new.md")).unwrap(),
            "new reference\n"
        );
        assert_eq!(marker(&root).fingerprint, fingerprint(V2));

        const V3: &[(&str, &str, &[u8])] = &[
            (
                "alpha",
                "SKILL.md",
                b"---\nname: alpha\ndescription: v3\n---\nv3 body\n",
            ),
            ("alpha", "references/guide.md", b"v3 guide\n"),
        ];
        extract_to(&root, V3).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("alpha/SKILL.md")).unwrap(),
            "MY LOCAL SKILL\n",
            "the edit is still recognised as local on a later update"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("alpha/references/guide.md")).unwrap(),
            "v3 guide\n"
        );
    }

    /// Extracted directories are owner-only on Unix (0700, files 0600), including
    /// a nested `references/` directory and the marker file.
    #[cfg(unix)]
    #[test]
    fn extraction_writes_owner_only_modes_on_unix() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(EXTRACTED_DIRNAME);
        extract_to(&root, V1).unwrap();

        assert_eq!(mode(&root), 0o700, "extracted root is owner-only");
        assert_eq!(mode(&root.join("alpha")), 0o700, "bundle dir is owner-only");
        assert_eq!(
            mode(&root.join("alpha/references")),
            0o700,
            "nested references dir is owner-only"
        );
        assert_eq!(
            mode(&root.join("alpha/SKILL.md")),
            0o600,
            "SKILL.md is owner-only"
        );
        assert_eq!(
            mode(&root.join("alpha/references/guide.md")),
            0o600,
            "reference file is owner-only"
        );
        assert_eq!(
            mode(&root.join(MARKER_FILENAME)),
            0o600,
            "marker file is owner-only"
        );
    }

    /// Every directory on the way to a nested embedded file is owner-only on
    /// Unix, including an intermediate directory with no file directly in it
    /// (which `create_dir_all` would otherwise leave at the process umask).
    /// Windows has no directory mode here: it inherits the per-user profile
    /// ACL like every other hrdr state file does.
    #[cfg(unix)]
    #[test]
    fn every_created_directory_on_a_nested_path_is_owner_only_on_unix() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(EXTRACTED_DIRNAME);
        const NESTED: &[(&str, &str, &[u8])] = &[("deep", "one/two/three.md", b"nested\n")];
        extract_to(&root, NESTED).unwrap();

        assert_eq!(mode(&root), 0o700, "extracted root is owner-only");
        assert_eq!(
            mode(&root.join("deep")),
            0o700,
            "bundle dir holding no direct file is owner-only"
        );
        assert_eq!(
            mode(&root.join("deep/one")),
            0o700,
            "intermediate dir is owner-only"
        );
        assert_eq!(
            mode(&root.join("deep/one/two")),
            0o700,
            "nested parent dir is owner-only"
        );
        assert_eq!(
            mode(&root.join("deep/one/two/three.md")),
            0o600,
            "nested file is owner-only"
        );
    }

    /// A path that could escape the extraction root or name a separator is
    /// refused, and nothing is written through it.
    #[test]
    fn extraction_refuses_unsafe_bundle_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(EXTRACTED_DIRNAME);
        for (bundle, relative) in [
            ("alpha", "../escape.md"),
            ("alpha", "/absolute.md"),
            ("alpha", "references\\escape.md"),
            ("../alpha", "SKILL.md"),
        ] {
            let files: &[(&str, &str, &[u8])] = &[(bundle, relative, b"bad")];
            let err = extract_to(&root, files).unwrap_err();
            let shown = format!("{err:#}");
            assert!(shown.contains("invalid built-in skill"), "{shown}");
        }
        assert!(!temp.path().join("escape.md").exists());
        assert!(!root.join("../escape.md").exists());
    }

    /// The shipped `nurture` bundle extracts with its `SKILL.md` and every
    /// reference file, parses as a valid skill, and carries the required-tool
    /// metadata keyed by its bundle name.
    #[test]
    fn the_shipped_nurture_bundle_extracts_completely_and_parses() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(EXTRACTED_DIRNAME);
        extract_builtin_skills_to(&root).unwrap();

        let skill_dir = root.join("nurture");
        let text = std::fs::read_to_string(skill_dir.join("SKILL.md")).unwrap();
        let skill = crate::skills::parse_skill_file(&text, "nurture", ".builtin", &skill_dir)
            .expect("the built-in SKILL.md is valid");
        assert_eq!(skill.name, "nurture");
        assert!(
            skill.description.to_lowercase().contains("watch"),
            "the description says when the skill applies: {}",
            skill.description
        );
        for reference in [
            "issue.md",
            "pr.md",
            "repo.md",
            "org.md",
            "events.md",
            "respond.md",
        ] {
            let path = skill_dir.join("references").join(reference);
            let body = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("missing reference {}: {e}", path.display()));
            assert!(!body.trim().is_empty(), "{} is empty", path.display());
            assert!(
                skill.body.contains(&format!("references/{reference}")),
                "SKILL.md points at references/{reference}"
            );
        }
        assert_eq!(
            required_tools("nurture"),
            &[
                "nurture_arm",
                "nurture_poll",
                "nurture_status",
                "nurture_ack"
            ]
        );
        assert!(is_builtin_skill("nurture"));
        assert!(!is_builtin_skill("not-a-built-in"));
    }
}
