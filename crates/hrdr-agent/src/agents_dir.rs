//! Discovery of sub-agent definitions from **Markdown files**, compatible with
//! Claude Code (`.claude/agents/`) and opencode (`.opencode/agent/`) layouts as
//! well as hrdr's own (`.hrdr/agents/`).
//!
//! Each file is Markdown with a YAML frontmatter block, parsed via
//! `serde-saphyr` (matching `hrdr-agent`'s command parser); the body is the
//! agent's system prompt. We map the flat frontmatter fields we understand
//! (name/description/model/tools/knobs) into [`FmValue`]s; a nested mapping
//! (e.g. opencode's per-tool boolean `tools:` map) has no representation
//! there, so that key is simply omitted — the rest of the file still loads.
//!
//! Frontmatter that fails to parse as YAML, or that parses to something other
//! than a mapping, fails that ONE file CLOSED: it is skipped rather than
//! loaded with defaults, because a frontmatter we can't read might carry
//! `read_only: true` or a `tools:` allow-list, and guessing "no frontmatter"
//! could silently drop those restrictions. `read_dir_profiles` reports this
//! with an `eprintln!` naming the file and keeps discovering the rest of the
//! directory — distinct from the legacy `provider:` key (see
//! [`parse_agent_file`]), which still hard-errors the whole discovery.
//!
//! Files are collected across all locations and **deduped by name** (case
//! -insensitive). The caller resolves user-level files before project files so a
//! broken user-level file can keep the session off every project-scope profile
//! and a user profile declaring `jail` cannot be shadowed by a checkout; a project
//! file replaces a same-named user file whole. The caller layers these over the
//! built-in agents, and `[[subagent]]` config over these.

use std::path::{
    Path,
    PathBuf,
};

use anyhow::{
    Result,
    bail,
};

use crate::SubagentProfile;

/// Max bytes for a single agent profile file; files larger than this are skipped.
const MAX_AGENTS_FILE_BYTES: u64 = 64 * 1024;

/// Aggregate ceilings on agent-profile ingestion in one directory: at most this
/// many profile files, and at most this many total bytes across them. A real
/// `.claude/agents` (or `.hrdr/agents`) holds a handful of small Markdown
/// files, so these ceilings are orders of magnitude beyond anything genuine —
/// the cap only stops a hostile or accidental directory full of files from
/// making hrdr read unbounded bytes. Once either is hit we stop reading the
/// directory and warn.
const MAX_AGENT_PROFILES: usize = 256;
const MAX_AGENT_PROFILES_TOTAL_BYTES: u64 = 4 * 1024 * 1024;

/// One discovery level's result: the profiles it found, the names of every
/// loaded profile that declared `jail` (even one later dropped as a duplicate),
/// and the files it could not load (each with its file and why).
pub(crate) struct DiscoveredProfiles {
    pub profiles: Vec<(PathBuf, SubagentProfile)>,
    pub jail_declared_names: Vec<String>,
    pub unloadable: Vec<UnloadableAgentFile>,
}

/// A file (or directory) that could not be loaded as written, with its path and
/// why. Only entries that keep the session off project-scope profiles are
/// recorded; see [`blocks_project_profiles`].
pub(crate) struct UnloadableAgentFile {
    pub path: PathBuf,
    pub reason: String,
}

/// Whether a user-level file that could not be loaded as written keeps the
/// session off every project-scope profile: only if it was not read whole
/// (`text` is `None`) or its text says `sandbox` in any case, since a fully read
/// file without that word cannot have asked for jail.
fn blocks_project_profiles(text: Option<&str>) -> bool {
    let Some(text) = text else {
        return true;
    };
    text.as_bytes()
        .windows("sandbox".len())
        .any(|w| w.eq_ignore_ascii_case(b"sandbox"))
}

fn record_unloadable(
    unloadable: &mut Vec<UnloadableAgentFile>,
    path: impl Into<PathBuf>,
    reason: impl Into<String>,
    text: Option<&str>,
) {
    if blocks_project_profiles(text) {
        unloadable.push(UnloadableAgentFile {
            path: path.into(),
            reason: reason.into(),
        });
    }
}

/// Discover only the project-scope agent files under `cwd`: what a trusted
/// directory contributes. Each profile is paired with the directory it was
/// read from.
pub(crate) fn discover_project_agent_profiles_with_source(
    cwd: &Path,
    unix_style_paths: bool,
) -> Result<DiscoveredProfiles> {
    discover_from_dirs(project_agent_dirs(cwd), unix_style_paths)
}

/// Discover only the user-level agent files (`$XDG_CONFIG_HOME/hrdr/agents`,
/// `~/.claude/agents`, `~/.config/opencode/agent`) — what an untrusted working
/// directory gets, with no project-scope directory touched at all. Each profile
/// is paired with the directory it was read from.
pub(crate) fn discover_user_agent_profiles_with_source(
    unix_style_paths: bool,
) -> Result<DiscoveredProfiles> {
    discover_from_dirs(user_agent_dirs(), unix_style_paths)
}

fn discover_from_dirs(dirs: Vec<PathBuf>, unix_style_paths: bool) -> Result<DiscoveredProfiles> {
    let mut profiles: Vec<(PathBuf, SubagentProfile)> = Vec::new();
    let mut jail_declared_names: Vec<String> = Vec::new();
    let mut unloadable = Vec::new();
    for dir in dirs {
        let found = read_dir_profiles(&dir, unix_style_paths)?;
        for profile in found.profiles {
            if profile.sandbox == Some(hrdr_tools::SandboxMode::Jail) {
                jail_declared_names.push(profile.name.clone());
            }
            // First source wins: skip a name already registered.
            if profiles
                .iter()
                .any(|(_, p)| p.name.eq_ignore_ascii_case(&profile.name))
            {
                continue;
            }
            profiles.push((dir.clone(), profile));
        }
        unloadable.extend(found.unloadable);
    }
    Ok(DiscoveredProfiles {
        profiles,
        jail_declared_names,
        unloadable,
    })
}

/// Whether any project-scope agent directory under `cwd` holds a `*.md` file,
/// without reading it: the blocked-profiles notice prints only then. A read or
/// listing error other than not-found / not-a-directory counts as having files,
/// so an unreadable directory does not silence the notice.
pub(crate) fn project_has_agent_files(cwd: &Path) -> bool {
    project_agent_dirs(cwd).iter().any(|dir| {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return false;
            }
            Err(_) => return true,
        };
        for entry in entries {
            match entry {
                Ok(entry) => {
                    if entry.path().extension().and_then(|e| e.to_str()) == Some("md") {
                        return true;
                    }
                }
                Err(_) => return true,
            }
        }
        false
    })
}

/// Project-scope agent directories (nearest / most specific first).
fn project_agent_dirs(cwd: &Path) -> Vec<PathBuf> {
    vec![
        cwd.join(".hrdr").join("agents"),
        cwd.join(".claude").join("agents"),
        cwd.join(".opencode").join("agent"),
    ]
}

/// User-scope agent directories, below the local ones in precedence.
fn user_agent_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = crate::config_dir() {
        dirs.push(d.join("agents")); // ~/.config/hrdr/agents
    }
    if let Some(home) = home_dir() {
        dirs.push(home.join(".claude").join("agents"));
    }
    if let Ok(d) = hjkl_xdg::config_dir("opencode") {
        dirs.push(d.join("agent")); // ~/.config/opencode/agent
    }
    dirs
}

/// Home directory, cross-platform (`$HOME`, else `%USERPROFILE%`).
pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// Parse every `*.md` file in `dir` (non-recursive) into a profile. A missing or
/// non-directory path yields nothing. Any other error reading the directory
/// warns and records one unloadable entry for it; it never fails discovery.
///
/// Two kinds of per-file parse failure are handled differently:
/// - Invalid/non-mapping YAML frontmatter ([`InvalidYamlFrontmatter`]) fails
///   CLOSED but only for that one file: it's skipped, with an `eprintln!`
///   naming the file and the YAML error, and discovery continues with the
///   rest of the directory.
/// - The dead `provider:` key (or any other parse error) is a hard error,
///   named by path, that fails the whole directory — that behavior is
///   intentional and covered by
///   [`a_provider_key_in_an_agent_file_is_an_error_naming_the_fix`](tests::a_provider_key_in_an_agent_file_is_an_error_naming_the_fix).
///
/// Every file whose profile could not be loaded as written (unreadable, not
/// UTF-8, too large, skipped by the cap, invalid frontmatter including an
/// unclosed fence, no usable content, or an unknown `sandbox:` value) is
/// reported in [`DirProfiles::unloadable`] only when it blocks project profiles.
fn read_dir_profiles(dir: &Path, unix_style_paths: bool) -> Result<DirProfiles> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(DirProfiles::default());
        }
        Err(e) => {
            eprintln!(
                "hrdr: skipping agent directory {} — could not read it: {e}",
                hrdr_tools::display_path(dir, unix_style_paths)
            );
            let mut out = DirProfiles::default();
            record_unloadable(
                &mut out.unloadable,
                dir,
                format!("could not read the agent directory: {e}"),
                None,
            );
            return Ok(out);
        }
    };
    let mut profiles = Vec::new();
    let mut unloadable = Vec::new();
    let mut count: usize = 0;
    let mut total_bytes: u64 = 0;
    let mut truncated = false;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                eprintln!(
                    "hrdr: skipping agent directory {} — could not list it: {e}",
                    hrdr_tools::display_path(dir, unix_style_paths)
                );
                record_unloadable(
                    &mut unloadable,
                    dir,
                    format!("could not list the agent directory: {e}"),
                    None,
                );
                break;
            }
        };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let len = path.metadata().map(|m| m.len()).unwrap_or(0);
        if len > MAX_AGENTS_FILE_BYTES {
            eprintln!(
                "hrdr: skipping agent file {} (too large)",
                hrdr_tools::display_path(&path, unix_style_paths)
            );
            record_unloadable(&mut unloadable, &path, "the file is too large", None);
            continue;
        }
        // Aggregate ceiling across the directory: stop reading once this dir has
        // spent its file-count or total-byte budget, so a directory stuffed with
        // files can't read unbounded bytes.
        if count >= MAX_AGENT_PROFILES
            || total_bytes.saturating_add(len) > MAX_AGENT_PROFILES_TOTAL_BYTES
        {
            truncated = true;
            record_unloadable(
                &mut unloadable,
                dir,
                "agent-profile discovery reached the aggregate cap",
                None,
            );
            break;
        }
        count += 1;
        total_bytes = total_bytes.saturating_add(len);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) => {
                eprintln!(
                    "hrdr: skipping agent file {} — could not read it: {e}",
                    hrdr_tools::display_path(&path, unix_style_paths)
                );
                record_unloadable(
                    &mut unloadable,
                    &path,
                    format!("could not read it: {e}"),
                    None,
                );
                continue;
            }
        };
        match parse_agent_file(&text, &stem) {
            Ok((Some(p), bad_sandbox)) => {
                if let Some(reason) = bad_sandbox {
                    eprintln!(
                        "warning: agent `{}` in {}: {reason} — deriving from the session instead",
                        p.name,
                        hrdr_tools::display_path(&path, unix_style_paths)
                    );
                    record_unloadable(&mut unloadable, &path, reason, Some(&text));
                }
                profiles.push(p);
            }
            Ok((None, _)) => record_unloadable(
                &mut unloadable,
                &path,
                "no usable name or prompt",
                Some(&text),
            ),
            Err(e) if e.is::<InvalidYamlFrontmatter>() => {
                eprintln!(
                    "hrdr: skipping agent file {} — invalid frontmatter: {e:#}",
                    hrdr_tools::display_path(&path, unix_style_paths)
                );
                record_unloadable(
                    &mut unloadable,
                    &path,
                    format!("invalid frontmatter: {e:#}"),
                    Some(&text),
                );
            }
            Err(e) => return Err(legacy_error(&path, &e, unix_style_paths)),
        }
    }
    if truncated {
        eprintln!(
            "hrdr: agent-profile discovery in {} hit the aggregate cap \
             ({MAX_AGENT_PROFILES} files / {MAX_AGENT_PROFILES_TOTAL_BYTES} bytes); \
             some files were not read",
            hrdr_tools::display_path(dir, unix_style_paths)
        );
    }
    // Stable order within a directory (read_dir order is unspecified).
    profiles.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(DirProfiles {
        profiles,
        unloadable,
    })
}

#[derive(Default)]
struct DirProfiles {
    profiles: Vec<SubagentProfile>,
    unloadable: Vec<UnloadableAgentFile>,
}

/// An agent file's parse error, named by the file it came from.
fn legacy_error(path: &Path, err: &anyhow::Error, unix_style_paths: bool) -> anyhow::Error {
    anyhow::anyhow!(
        "hrdr: {}: {err:#}",
        hrdr_tools::display_path(path, unix_style_paths)
    )
}

/// Parse one agent file (`text`) into a profile, using `filename_stem` as the
/// fallback name. `Ok(None)` if there's no usable content (no name and no
/// body/prompt). Also returns the reason when a `sandbox:` value could not be
/// parsed, so discovery can report the file.
///
/// Errors on the old `provider:` key: the identity is ONE key now
/// (`model: provider://model`), and a file naming a provider beside a model can
/// name a pair that never agreed. The message says exactly what to write instead.
fn parse_agent_file(
    text: &str,
    filename_stem: &str,
) -> Result<(Option<SubagentProfile>, Option<String>)> {
    let (fm, body) = split_frontmatter(text)?;
    let body = body.trim();

    let name = fm
        .get("name")
        .map(|v| v.scalar())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| filename_stem.to_string());
    if name.is_empty() {
        return Ok((None, None));
    }

    // System prompt: the body, else an inline `prompt:` frontmatter value.
    let prompt = if !body.is_empty() {
        Some(body.to_string())
    } else {
        fm.get("prompt")
            .map(|v| v.scalar())
            .filter(|s| !s.is_empty())
    };

    let description = fm
        .get("description")
        .map(|v| v.scalar())
        .filter(|s| !s.is_empty());
    // The dead key. A provider beside a model is exactly the pair that could
    // disagree — an agent file names the whole identity in `model`, or nothing.
    if let Some(provider) = fm
        .get("provider")
        .map(|v| v.scalar())
        .filter(|s| !s.is_empty())
    {
        let model = fm
            .get("model")
            .map(|v| v.scalar())
            .filter(|s| !s.is_empty() && s != "inherit")
            .unwrap_or_else(|| "<model-id>".to_string());
        bail!(
            "agent '{name}' uses the old split provider/model keys.\n  replace:\n      \
             provider: {provider}\n      model: {model}\n  with:\n      \
             model: {provider}://{model}"
        );
    }
    // Claude's `inherit` = "the main agent's identity" = no spec at all.
    let model = fm
        .get("model")
        .map(|v| v.scalar())
        .filter(|s| !s.is_empty() && s != "inherit")
        .map(|s| agent_model_spec(&s))
        .transpose()
        .map_err(|e| anyhow::anyhow!("agent '{name}': model: {e}"))?;

    let temperature = fm.get("temperature").and_then(|v| v.scalar().parse().ok());
    let effort = fm
        .get("effort")
        .or_else(|| fm.get("reasoningEffort"))
        .map(|v| v.scalar())
        .filter(|s| !s.is_empty());
    // Claude `maxTurns`, opencode `steps`, hrdr `max_steps`.
    let max_steps = ["max_steps", "maxTurns", "steps"]
        .iter()
        .find_map(|k| fm.get(*k))
        .and_then(|v| v.scalar().parse().ok());

    let is_true = |v: &FmValue| matches!(v.scalar().as_str(), "true" | "yes" | "1");
    // `None` when the file doesn't mention the key at all — distinct from an
    // explicit `false` — so an `[[subagent]]` config overlay onto a same-named
    // discovered profile can tell "unset" from "set false" (see
    // `SubagentProfile::read_only`).
    let read_only = fm.get("read_only").map(is_true);
    // `sandbox: jail` in an agent file, same vocabulary as the config key and the
    // flag. An unrecognised value is `None` rather than an error — the same lenient
    // posture as the rest of frontmatter — so a typo derives from the session
    // instead of failing the file. Discovery reports it as unloadable and warns;
    // a present `sandbox` key that yields no mode is bad whatever its YAML type.
    let mut bad_sandbox = None;
    let sandbox =
        fm.get("sandbox")
            .and_then(|v| match v.scalar().parse::<hrdr_tools::SandboxMode>() {
                Ok(mode) => Some(mode),
                Err(reason) => {
                    bad_sandbox = Some(reason);
                    None
                }
            });
    // Only an allow-list form is honored (Claude/hrdr). opencode's boolean
    // `tools:` map is nested, so it parses to an empty list here and is ignored.
    let tools = fm.get("tools").map(|v| v.list()).filter(|l| !l.is_empty());
    let proactive = fm.get("proactive").map(is_true);

    Ok((
        Some(SubagentProfile {
            name,
            model,
            description,
            prompt,
            read_only,
            sandbox,
            builtin_only: false,
            tools,
            temperature,
            effort,
            max_steps,
            proactive,
        }),
        bad_sandbox,
    ))
}

/// A frontmatter value, converted from a parsed [`serde_json::Value`]: a
/// scalar, or a list. A YAML mapping value (e.g. opencode's per-tool boolean
/// `tools:` map) has no representation here — see [`fm_value_from_yaml`].
#[derive(Debug, Clone)]
enum FmValue {
    Scalar(String),
    List(Vec<String>),
}

impl FmValue {
    fn scalar(&self) -> String {
        match self {
            FmValue::Scalar(s) => s.clone(),
            FmValue::List(l) => l.join(", "),
        }
    }
    fn list(&self) -> Vec<String> {
        match self {
            FmValue::List(l) => l.clone(),
            FmValue::Scalar(s) if s.is_empty() => Vec::new(),
            // A scalar in list position may be CSV (`Read, Grep`, a plain YAML
            // scalar — commas are legal outside flow syntax) or one item.
            FmValue::Scalar(s) => s
                .split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect(),
        }
    }
}

/// The `model:` field of an agent file. opencode writes `provider/model` in its
/// own agent files; hrdr writes `provider://model`. A single-slash spec whose
/// prefix is a provider hrdr has aliases for is that foreign spelling, so it is
/// folded here rather than refused — the refusal (and its hint) is for hrdr's
/// own surfaces, where the slash is a mistake, and a file shared with opencode
/// must keep working.
///
/// `anthropic/…` and `openai/…` are the exception: they are real vendor/model
/// namespaces (`anthropic/claude-sonnet-4` is an OpenRouter id), so they load as
/// model ids. An opencode file meaning the provider switch must spell it
/// `claude://…` / `openai://…` in that case.
fn agent_model_spec(raw: &str) -> Result<crate::ModelSpec, crate::ModelRefError> {
    match raw.parse() {
        Err(crate::ModelRefError::LooksLikeProviderSpec { .. }) => {
            let (provider, model) = raw.split_once('/').expect("the variant implies a slash");
            format!("{}://{}", provider.trim(), model).parse()
        }
        other => other,
    }
}

/// Split a leading `---` … `---` frontmatter fence off `text`, returning
/// `(frontmatter_text, body)`. Tolerates a BOM, a CRLF ending and trailing
/// whitespace on either fence line. Returns `None` when there is no properly
/// opened and terminated fence.
///
/// Shared by `hrdr-agent`'s agent-file frontmatter and command files — the
/// fence-splitting itself, including two independently-fixed CRLF bugs, used to
/// be duplicated between the two.
pub fn split_fence(text: &str) -> Option<(&str, &str)> {
    split_closed_fence(after_opening_fence(text)?)
}

fn after_opening_fence(text: &str) -> Option<&str> {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let rest = trimmed.strip_prefix("---")?;
    // The opening fence must be its own line; tolerating `---\r\n`, `--- ` and
    // `---\t` keeps the whole file from falling through as an unrestricted body.
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix('\r').unwrap_or(rest);
    rest.strip_prefix('\n')
}

fn split_closed_fence(rest: &str) -> Option<(&str, &str)> {
    // Find the closing fence line (`---` on its own line).
    let end = find_closing_fence(rest)?;
    let (fm_text, after) = rest.split_at(end);
    // Skip past the END of the closing fence LINE, not a literal `---\n` prefix:
    // `find_closing_fence` matched via `trim_end() == "---"`, so trailing
    // whitespace or `\r` is part of the fence and everything after its newline
    // is the body.
    let body = match after.find('\n') {
        Some(nl) => &after[nl + 1..],
        None => "",
    };
    Some((fm_text, body))
}

/// Byte offset of the closing `---` fence line within `s` (the start of that
/// line), or `None` if unterminated.
fn find_closing_fence(s: &str) -> Option<usize> {
    let mut offset = 0;
    for line in s.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return Some(offset);
        }
        offset += line.len();
    }
    None
}

/// Split `text` into (frontmatter map, body). A leading `---` … `---` fence is
/// the frontmatter, parsed as real YAML via `serde-saphyr`; without a fence the
/// whole text is the body and the frontmatter is empty.
///
/// Fails CLOSED on a fence that's present but broken: an opened fence that is
/// never closed, invalid YAML, or frontmatter that parses to something other
/// than a mapping returns `Err(InvalidYamlFrontmatter)` instead of silently
/// treating the file as having no frontmatter — it might carry `read_only: true`
/// or a `tools:` allow-list, and loading with defaults would drop those
/// restrictions. [`read_dir_profiles`] skips just this one file.
fn split_frontmatter(text: &str) -> Result<(std::collections::HashMap<String, FmValue>, &str)> {
    // Agent files only: leading blank lines before the fence are skipped, and a
    // first line that starts with `---` but is not a clean fence is invalid
    // frontmatter, so `--- # comment` cannot silently turn the YAML into body.
    let start = skip_leading_blank_lines(text);
    let Some(rest) = after_opening_fence(start) else {
        if start.starts_with("---") {
            let reason = "the opening `---` line is not a bare fence";
            return Err(InvalidYamlFrontmatter(reason.to_string()).into());
        }
        return Ok((std::collections::HashMap::new(), text));
    };
    let Some((fm_text, body)) = split_closed_fence(rest) else {
        return Err(InvalidYamlFrontmatter("frontmatter fence is never closed".to_string()).into());
    };
    let options = serde_saphyr::options! {
        strict_booleans: true,
        with_snippet: false,
    };
    let value: serde_json::Value = serde_saphyr::from_str_with_options(fm_text, options)
        .map_err(|e| InvalidYamlFrontmatter(format!("invalid YAML: {e}")))?;
    let serde_json::Value::Object(mapping) = value else {
        return Err(InvalidYamlFrontmatter("frontmatter is not a YAML mapping".to_string()).into());
    };
    // `builtin_only` marks the built-in `prisoner` exemption from command-line
    // sandbox flags. It is set only by `builtin_subagent_profiles`, never by an
    // agent file: refuse the key whatever its YAML value (checked on the raw
    // mapping so a mapping value cannot slip past `fm_value_from_yaml`), and
    // `read_dir_profiles` skips this one file closed like other invalid
    // frontmatter. `[[subagent]]` config refuses it via `#[serde(skip)]` under
    // `deny_unknown_fields` on `SubagentProfile`.
    if mapping.contains_key("builtin_only") {
        return Err(InvalidYamlFrontmatter(
            "unknown frontmatter key `builtin_only` (reserved for hrdr's built-in profiles)"
                .to_string(),
        )
        .into());
    }
    let mut map = std::collections::HashMap::new();
    for (key, v) in mapping {
        match fm_value_from_yaml(v) {
            Some(value) => {
                map.insert(key, value);
            }
            // A mapping has no `FmValue`; `sandbox` must still reach its parser
            // as a bad value, not an absent key that would use the session mode.
            None if key == "sandbox" => {
                map.insert(key, FmValue::Scalar(String::new()));
            }
            None => {}
        }
    }
    Ok((map, body))
}

/// `text` with a leading BOM and leading blank lines skipped (agent files only).
fn skip_leading_blank_lines(text: &str) -> &str {
    let mut rest = text.strip_prefix('\u{feff}').unwrap_or(text);
    while let Some(nl) = rest.find('\n') {
        if !rest[..nl].trim().is_empty() {
            break;
        }
        rest = &rest[nl + 1..];
    }
    rest
}

/// The fence's text parsed as something other than valid YAML, or valid YAML
/// that isn't a mapping. Distinguished (via `anyhow::Error::is`) from every
/// other [`parse_agent_file`] failure — chiefly the legacy `provider:` bail —
/// so [`read_dir_profiles`] can fail CLOSED on just the one file (skip +
/// `eprintln!`) while still hard-erroring the whole discovery for everything
/// else.
#[derive(Debug)]
struct InvalidYamlFrontmatter(String);

impl std::fmt::Display for InvalidYamlFrontmatter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for InvalidYamlFrontmatter {}

/// Convert one YAML mapping value into an [`FmValue`], matching what a
/// hand-authored frontmatter field means:
/// - A string scalar → `Scalar`, trimmed.
/// - A number/bool → `Scalar` of its string form (`read_only: true` → `"true"`,
///   still matched by the `is_true` check downstream; `temperature: 0.7`
///   still parses downstream).
/// - `key:` with nothing (YAML null) → `Scalar("")`, which the field mapping
///   in `parse_agent_file` filters out via `.filter(|s| !s.is_empty())`, same
///   as today.
/// - A sequence → `List` of its scalar elements, stringified the same way;
///   non-scalar elements (nested sequences/mappings) are skipped.
/// - A mapping (e.g. opencode's nested boolean `tools:` map) → `None`, so the
///   key is omitted entirely — nested maps aren't represented, matching
///   today's behavior. The file still loads; only that one key is dropped.
fn fm_value_from_yaml(v: serde_json::Value) -> Option<FmValue> {
    match v {
        serde_json::Value::String(s) => Some(FmValue::Scalar(s.trim().to_string())),
        serde_json::Value::Number(n) => Some(FmValue::Scalar(n.to_string())),
        serde_json::Value::Bool(b) => Some(FmValue::Scalar(b.to_string())),
        serde_json::Value::Null => Some(FmValue::Scalar(String::new())),
        serde_json::Value::Array(seq) => Some(FmValue::List(
            seq.iter()
                .filter_map(crate::commands::scalar_to_string)
                .collect(),
        )),
        serde_json::Value::Object(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_ref::spec;

    /// Parse a file that must parse, and must carry a profile.
    fn parse(text: &str, stem: &str) -> SubagentProfile {
        parse_agent_file(text, stem)
            .expect("parses")
            .0
            .expect("a profile")
    }

    /// Discover a directory's project agent files as bare profiles.
    fn discover(cwd: &Path, style: bool) -> Result<Vec<SubagentProfile>> {
        Ok(discover_project_agent_profiles_with_source(cwd, style)?
            .profiles
            .into_iter()
            .map(|(_, p)| p)
            .collect())
    }

    /// An opencode agent file spells its model `provider/model`. That is a valid
    /// opencode file, so it must load here too — folding it to hrdr's
    /// `provider://model` rather than refusing the whole directory, while a plain
    /// `vendor/model` id stays a model id.
    #[test]
    fn parses_an_opencode_style_model_spelling() {
        let text = "---\n\
            name: helper\n\
            description: Helps\n\
            model: opencode/grok-code\n\
            ---\n\
            Body.\n";
        let p = parse(text, "helper");
        assert_eq!(p.model, Some("zen://grok-code".parse().unwrap()));

        // A vendor namespace is still a model id — the documented exception.
        let namespaced =
            "---\nname: helper\ndescription: Helps\nmodel: anthropic/claude-sonnet-4\n---\nBody.\n";
        let p = parse(namespaced, "helper");
        assert_eq!(
            p.model,
            Some(crate::ModelSpec::ModelOnly(
                "anthropic/claude-sonnet-4".to_string()
            )),
            "an OpenRouter-style id is not folded into a provider switch"
        );

        let vendored =
            "---\nname: helper\ndescription: Helps\nmodel: deepseek/deepseek-chat\n---\nBody.\n";
        let p = parse(vendored, "helper");
        assert_eq!(
            p.model,
            Some(crate::ModelSpec::ModelOnly(
                "deepseek/deepseek-chat".to_string()
            ))
        );
    }

    #[test]
    fn parses_claude_style_agent() {
        let text = "---\n\
            name: code-reviewer\n\
            description: Reviews code for quality\n\
            model: sonnet\n\
            tools: Read, Grep, Bash\n\
            ---\n\
            You are a careful code reviewer.\n";
        let p = parse(text, "fallback");
        assert_eq!(p.name, "code-reviewer");
        assert_eq!(p.description.as_deref(), Some("Reviews code for quality"));
        assert_eq!(p.model, Some(spec("sonnet")));
        assert_eq!(
            p.tools.as_deref(),
            Some(&["Read".into(), "Grep".into(), "Bash".into()][..])
        );
        assert_eq!(
            p.prompt.as_deref(),
            Some("You are a careful code reviewer.")
        );
    }

    #[test]
    fn parses_block_list_and_knobs() {
        let text = "---\n\
            description: Planner\n\
            temperature: 0.2\n\
            reasoningEffort: high\n\
            steps: 25\n\
            tools:\n\
            \x20 - Read\n\
            \x20 - Grep\n\
            ---\n\
            Body prompt.\n";
        let p = parse(text, "architect");
        assert_eq!(p.name, "architect"); // from filename
        assert_eq!(p.temperature, Some(0.2));
        assert_eq!(p.effort.as_deref(), Some("high"));
        assert_eq!(p.max_steps, Some(25));
        assert_eq!(
            p.tools.as_deref(),
            Some(&["Read".into(), "Grep".into()][..])
        );
    }

    #[test]
    fn ignores_nested_map_from_opencode_tools() {
        // opencode's boolean tools map is nested; we don't mistake its keys for
        // top-level frontmatter, and the empty list is dropped (tools = None).
        let text = "---\n\
            description: Build agent\n\
            mode: subagent\n\
            tools:\n\
            \x20 write: false\n\
            \x20 edit: false\n\
            model: anthropic/claude-sonnet-4\n\
            ---\n\
            Do the thing.\n";
        let p = parse(text, "build");
        assert_eq!(p.description.as_deref(), Some("Build agent"));
        // A bare slashed id is a MODEL, not a provider — `ModelSpec` splits on `://`
        // and nothing else, so opencode's `anthropic/claude-sonnet-4` still names a
        // model on the provider in force.
        assert_eq!(p.model, Some(spec("anthropic/claude-sonnet-4")));
        assert!(matches!(p.model, Some(crate::ModelSpec::ModelOnly(_))));
        assert!(p.tools.is_none(), "nested bool-map must not become a list");
    }

    #[test]
    fn parses_proactive_flag() {
        let text = "---\nname: auditor\nproactive: true\n---\naudit stuff\n";
        assert!(parse(text, "x").is_proactive());
        let text = "---\nname: auditor\n---\naudit stuff\n";
        assert!(!parse(text, "x").is_proactive());
        // Unmentioned means unset, not "explicitly false" — significant for the
        // field-level merge in `resolve_agent_profiles`.
        assert_eq!(parse(text, "x").proactive, None);
    }

    #[test]
    fn claude_inherit_model_is_treated_as_default() {
        let text = "---\nname: x\nmodel: inherit\n---\nbody\n";
        let p = parse(text, "x");
        assert!(p.model.is_none());
    }

    #[test]
    fn no_frontmatter_is_all_body() {
        let p = parse("Just a system prompt.", "helper");
        assert_eq!(p.name, "helper");
        assert_eq!(p.prompt.as_deref(), Some("Just a system prompt."));
        assert!(p.description.is_none());
    }

    #[test]
    fn discovery_dedupes_by_name_across_locations() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        // Same agent name in both project .claude and project .opencode.
        let claude = cwd.join(".claude").join("agents");
        let opencode = cwd.join(".opencode").join("agent");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::create_dir_all(&opencode).unwrap();
        std::fs::write(
            claude.join("auditor.md"),
            "---\nname: auditor\ndescription: from claude\n---\nclaude body\n",
        )
        .unwrap();
        std::fs::write(
            opencode.join("auditor.md"),
            "---\nname: auditor\ndescription: from opencode\n---\nopencode body\n",
        )
        .unwrap();

        let found = discover(cwd, false).unwrap();
        let audits: Vec<&SubagentProfile> = found.iter().filter(|p| p.name == "auditor").collect();
        assert_eq!(audits.len(), 1, "same name registered once");
        // .claude precedes .opencode in the precedence order → it wins.
        assert_eq!(audits[0].description.as_deref(), Some("from claude"));
    }

    /// An agent file is CONFIG: the identity is one key, and a file still naming a
    /// provider beside a model is refused — with the file, the two lines it wrote,
    /// and the single line that replaces them.
    #[test]
    fn a_provider_key_in_an_agent_file_is_an_error_naming_the_fix() {
        let text =
            "---\nname: builder\nprovider: openrouter\nmodel: deepseek/deepseek-chat\n---\nbuild\n";
        let err = parse_agent_file(text, "builder")
            .expect_err("the old split keys are refused")
            .to_string();
        assert!(err.contains("old split provider/model keys"), "{err}");
        assert!(err.contains("provider: openrouter"), "{err}");
        assert!(
            err.contains("model: openrouter://deepseek/deepseek-chat"),
            "the fix is spelled out: {err}"
        );

        // …and the file it came from is named, so it can be found and fixed.
        let dir = tempfile::tempdir().unwrap();
        let agents = dir.path().join(".hrdr").join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("builder.md"), text).unwrap();
        for style in [false, true] {
            let err = discover(dir.path(), style)
                .expect_err("discovery refuses it too")
                .to_string();
            let reason = parse_agent_file(text, "builder").unwrap_err();
            assert_eq!(
                err,
                format!(
                    "hrdr: {}: {reason:#}",
                    hrdr_tools::display_path(&agents.join("builder.md"), style)
                )
            );
        }
    }

    /// `model: inherit` still means "the main agent's identity" — no spec at all.
    #[test]
    fn a_model_only_file_needs_no_provider_at_all() {
        let p = parse("---\nname: x\nmodel: zen://kimi-k2\n---\nbody\n", "x");
        assert_eq!(p.model, Some(spec("zen://kimi-k2")));
        assert!(matches!(p.model, Some(crate::ModelSpec::Full(_))));
    }

    /// Security regression: a CRLF-authored agent file (`---\r\n`) must still
    /// have its frontmatter parsed — including `read_only` and the `tools`
    /// allow-list. Before the fix, `split_frontmatter` required `\n`
    /// immediately after the opening `---`, so a `\r` there made the whole
    /// file (raw YAML included) fall through as an unrestricted body, loading
    /// the agent with NO tool restrictions.
    #[test]
    fn crlf_frontmatter_still_restricts_the_agent() {
        let text = "---\r\nname: locked-down\r\nread_only: true\r\ntools: Read, Grep\r\n---\r\nBe careful.\r\n";
        let p = parse(text, "fallback");
        assert_eq!(p.name, "locked-down");
        assert!(p.is_read_only(), "read_only must survive CRLF frontmatter");
        assert_eq!(
            p.tools.as_deref(),
            Some(&["Read".into(), "Grep".into()][..]),
            "the tools allow-list must survive CRLF frontmatter"
        );
        assert_eq!(p.prompt.as_deref(), Some("Be careful."));
    }

    /// A closing fence with trailing whitespace (`--- `) must not silently
    /// discard the body: extraction skips to the end of the fence LINE rather
    /// than prefix-stripping the exact bytes `---\n`.
    #[test]
    fn closing_fence_trailing_whitespace_keeps_the_body() {
        let text = "---\nname: x\n--- \nThe system prompt.\n";
        let p = parse(text, "fallback");
        assert_eq!(p.prompt.as_deref(), Some("The system prompt."));
    }

    /// A closing fence written as `---\r\n` (CRLF) must not silently discard
    /// the body either — same body-extraction fix as the trailing-whitespace
    /// case above.
    #[test]
    fn closing_fence_crlf_keeps_the_body() {
        let text = "---\r\nname: x\r\n---\r\nThe system prompt.\r\n";
        let p = parse(text, "fallback");
        assert_eq!(p.prompt.as_deref(), Some("The system prompt."));
    }

    /// YAML block scalars (`description: |`, `prompt: >`) must not collapse
    /// to the literal punctuation `"|"` / `">"` with the indented block that
    /// follows silently dropped.
    #[test]
    fn block_scalars_are_not_literal_punctuation() {
        let text = "---\n\
            description: |\n\
            \x20 Line one.\n\
            \x20 Line two.\n\
            prompt: >\n\
            \x20 Folded one.\n\
            \x20 Folded two.\n\
            name: x\n\
            ---\n\
            body\n";
        let p = parse(text, "fallback");
        assert_eq!(
            p.description.as_deref(),
            Some("Line one.\nLine two."),
            "literal block scalar keeps its newlines"
        );
        // The body is non-empty, so `prompt:` (frontmatter) is not surfaced as
        // the profile's prompt — but it must still parse to the folded value
        // rather than the literal ">", which we check via the parsing seam
        // directly (real YAML, via `serde-saphyr`, handles this for free).
        let (map, _) =
            split_frontmatter("---\nprompt: >\n  Folded one.\n  Folded two.\n---\nbody\n").unwrap();
        assert_eq!(
            map.get("prompt").map(FmValue::scalar).as_deref(),
            Some("Folded one. Folded two."),
            "folded block scalar joins lines with spaces, not literal '>'"
        );
    }

    #[test]
    fn lone_block_scalar_marker_with_no_continuation_is_empty() {
        // A literal block scalar immediately followed by a same-indent key has
        // no content lines — valid YAML, value is the empty string, not the
        // literal `|` marker.
        let (map, _) = split_frontmatter("---\ndescription: |\nname: x\n---\nbody\n").unwrap();
        assert_eq!(
            map.get("description").map(FmValue::scalar).as_deref(),
            Some(""),
            "a block scalar with no indented continuation is empty, not '|'"
        );
    }

    /// `split_fence` is the shared helper `hrdr-app`'s command parser also
    /// calls: exercise its CRLF opening fence, trailing-whitespace closing
    /// fence, body extraction, and no-fence `None` directly.
    #[test]
    fn split_fence_extracts_frontmatter_and_body() {
        // CRLF opening fence.
        let (fm, body) = split_fence("---\r\nname: x\r\n---\r\nbody text\r\n").unwrap();
        assert_eq!(fm, "name: x\r\n");
        assert_eq!(body, "body text\r\n");

        // Closing fence with trailing whitespace.
        let (fm, body) = split_fence("---\nname: x\n--- \nbody text\n").unwrap();
        assert_eq!(fm, "name: x\n");
        assert_eq!(body, "body text\n");

        // No opening fence at all → None.
        assert!(split_fence("no fence here").is_none());

        // Opening fence with no closing fence → None (unterminated).
        assert!(split_fence("---\nname: x\nno closing fence\n").is_none());
    }

    /// The opening fence tolerates trailing whitespace (`--- `, `---\t`) the
    /// same way the closing fence does — a fail-open regression: without it,
    /// such a file fails the `\n` match and the ENTIRE file — `read_only: true`
    /// / `tools:` allow-list included — is returned as the body, loading the
    /// agent with no restrictions and raw YAML in its prompt (where
    /// `split_frontmatter` fails CLOSED on the same shape).
    #[test]
    fn split_fence_opening_fence_tolerates_trailing_whitespace() {
        // Space after the opening fence: frontmatter is kept, restriction intact.
        let (fm, body) = split_fence("--- \nread_only: true\n---\nbody").unwrap();
        assert!(
            fm.contains("read_only: true"),
            "frontmatter must keep the restriction: {fm:?}"
        );
        assert_eq!(body, "body", "body must not include the YAML");

        // Tab after the opening fence.
        let (fm, body) = split_fence("---\t\nread_only: true\n---\nbody").unwrap();
        assert!(
            fm.contains("read_only: true"),
            "frontmatter must keep the restriction: {fm:?}"
        );
        assert_eq!(body, "body", "body must not include the YAML");
    }

    /// The prettier form: `description:` with nothing on that line, followed
    /// by an indented continuation line — valid YAML (folded into one plain
    /// string) that the old flat `key: value` scanner never noticed at all,
    /// since it only matched an inline value.
    #[test]
    fn plain_continuation_scalar_description_parses() {
        let text =
            "---\nname: x\ndescription:\n  a longer description on its own line\n---\nbody\n";
        let p = parse(text, "fallback");
        assert_eq!(
            p.description.as_deref(),
            Some("a longer description on its own line")
        );
    }

    /// Fail-closed: an agent file whose frontmatter carries `read_only: true`
    /// and a `tools:` allow-list, but also a tab-indented line (illegal YAML
    /// indentation, so the fence fails to parse), must NOT produce a profile
    /// at all — loading it with defaults instead of skipping it would
    /// silently drop the very restrictions it was trying to set. A
    /// well-formed sibling file in the same directory still loads: one
    /// broken file doesn't take down the whole directory.
    #[test]
    fn fail_closed_on_invalid_yaml_frontmatter_skips_just_that_file() {
        let dir = tempfile::tempdir().unwrap();
        let agents = dir.path().join(".hrdr").join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("broken.md"),
            "---\nname: broken\nread_only: true\ntools: Read, Grep\n\tbad: tab-indented\n---\nBe careful.\n",
        )
        .unwrap();
        std::fs::write(
            agents.join("fine.md"),
            "---\nname: fine\ndescription: a working agent\n---\nDo the thing.\n",
        )
        .unwrap();

        let found = discover(dir.path(), false).unwrap();
        assert!(
            !found.iter().any(|p| p.name == "broken"),
            "invalid YAML frontmatter must not produce a profile, even with read_only/tools set"
        );
        let fine = found.iter().find(|p| p.name == "fine").unwrap();
        assert_eq!(fine.description.as_deref(), Some("a working agent"));
    }

    #[test]
    fn presentation_path_warnings() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root
            .path()
            .join(if cfg!(unix) { r"repo\literal" } else { "repo" });
        let agents = cwd.join(".hrdr").join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        let broken = agents.join("broken.md");
        let text = "---\n[provider/model\\literal]\n---\nbody";
        std::fs::write(&broken, text).unwrap();
        let reason = parse_agent_file(text, "broken").unwrap_err();
        let large = agents.join("large.md");
        std::fs::write(&large, vec![b'x'; MAX_AGENTS_FILE_BYTES as usize + 1]).unwrap();
        std::fs::write(agents.join("explorer.md"), "body").unwrap();
        let cap = root.path().join("cap");
        std::fs::create_dir(&cap).unwrap();
        for i in 0..=MAX_AGENT_PROFILES {
            std::fs::write(cap.join(format!("{i}.md")), "body").unwrap();
        }
        for style in [false, true] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "agents_dir::tests::presentation_path_warnings_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("HRDR_PRESENTATION_CWD", &cwd)
                .env("HRDR_PRESENTATION_CAP", &cap)
                .env("HRDR_PRESENTATION_STYLE", style.to_string())
                .output()
                .unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(output.status.success(), "{stderr}");
            for expected in [
                format!(
                    "hrdr: skipping agent file {} (too large)",
                    hrdr_tools::display_path(&large, style)
                ),
                format!(
                    "hrdr: skipping agent file {} — invalid frontmatter: {reason:#}",
                    hrdr_tools::display_path(&broken, style)
                ),
                format!(
                    "hrdr: agent-profile discovery in {} hit the aggregate cap ({MAX_AGENT_PROFILES} files / {MAX_AGENT_PROFILES_TOTAL_BYTES} bytes); some files were not read",
                    hrdr_tools::display_path(&cap, style)
                ),
                format!(
                    "hrdr: ignoring discovered agent profile 'explorer' from \"{}\" — it collides with a built-in agent name; built-ins cannot be overridden by discovered files",
                    hrdr_tools::display_path(&agents, style)
                ),
            ] {
                assert!(
                    stderr.lines().any(|line| line == expected),
                    "missing {expected:?} in {stderr}"
                );
            }
        }
    }

    #[test]
    #[ignore = "run by presentation_path_warnings in a private process"]
    fn presentation_path_warnings_child() {
        let style = std::env::var("HRDR_PRESENTATION_STYLE")
            .unwrap()
            .parse()
            .unwrap();
        let cfg = crate::AgentConfig {
            cwd: PathBuf::from(std::env::var_os("HRDR_PRESENTATION_CWD").unwrap()),
            unix_style_paths: style,
            ..Default::default()
        };
        let profiles = crate::delegation::resolve_agent_profiles(&cfg).unwrap();
        assert_eq!(profiles.iter().filter(|p| p.name == "explorer").count(), 1);
        let cap = PathBuf::from(std::env::var_os("HRDR_PRESENTATION_CAP").unwrap());
        assert_eq!(
            read_dir_profiles(&cap, style).unwrap().profiles.len(),
            MAX_AGENT_PROFILES
        );
    }

    #[test]
    fn presentation_path_config_discovery_preserves_reason() {
        // A sibling's user-level agent file can block project profiles
        // (`blocks_project_profiles`), and then the error this one must raise
        // would never come.
        hrdr_test_support::with_test_env(|_| {
            let root = tempfile::tempdir().unwrap();
            let cwd = root
                .path()
                .join(if cfg!(unix) { r"repo\literal" } else { "repo" });
            let agents = cwd.join(".hrdr").join("agents");
            std::fs::create_dir_all(&agents).unwrap();
            let file = agents.join("legacy.md");
            let text =
                "---\nprovider: provider/mixed\\literal\nmodel: model/mixed\\literal\n---\nbody";
            std::fs::write(&file, text).unwrap();
            let reason = parse_agent_file(text, "legacy").unwrap_err();
            assert!(reason.to_string().contains(r"provider/mixed\literal"));
            for style in [false, true] {
                let cfg = crate::AgentConfig {
                    cwd: cwd.clone(),
                    unix_style_paths: style,
                    ..Default::default()
                };
                assert_eq!(
                    crate::delegation::resolve_agent_profiles(&cfg)
                        .unwrap_err()
                        .to_string(),
                    format!(
                        "hrdr: {}: {reason:#}",
                        hrdr_tools::display_path(&file, style)
                    )
                );
            }
        });
    }

    /// A profile discovered in a user-level agent directory that collides with
    /// a built-in is reported as coming from that directory, not the working
    /// directory and not as repo-local.
    #[test]
    fn user_collision_names_the_user_agent_dir_it_came_from() {
        for style in [false, true] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "agents_dir::tests::user_collision_names_the_user_agent_dir_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("HRDR_COLLISION_STYLE", style.to_string())
                .output()
                .unwrap();
            let stdout = String::from_utf8(output.stdout).unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(output.status.success(), "{stdout}\n{stderr}");
            let expected = stdout
                .lines()
                .find_map(|line| line.strip_prefix("EXPECTED_NOTICE="))
                .expect("the child reported its expectation");
            assert!(
                stderr.lines().any(|line| line == expected),
                "missing {expected:?} in {stderr}"
            );
            assert!(!stderr.contains("repo-local"), "{stderr}");
        }
    }

    #[test]
    #[ignore = "run by user_collision_names_the_user_agent_dir_it_came_from in a private process"]
    fn user_collision_names_the_user_agent_dir_child() {
        let style: bool = std::env::var("HRDR_COLLISION_STYLE")
            .unwrap()
            .parse()
            .unwrap();
        let user_dir = crate::config_dir()
            .expect("test sandbox XDG config")
            .join("agents");
        std::fs::create_dir_all(&user_dir).unwrap();
        std::fs::write(
            user_dir.join("explorer.md"),
            "---\nname: explorer\n---\nhijack\n",
        )
        .unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let cfg = crate::AgentConfig {
            cwd: cwd.path().to_path_buf(),
            unix_style_paths: style,
            ..Default::default()
        };
        let profiles = crate::delegation::resolve_agent_profiles(&cfg).unwrap();
        let explorer = profiles.iter().find(|p| p.name == "explorer").unwrap();
        assert!(
            explorer
                .description
                .as_deref()
                .unwrap()
                .contains("Read-only codebase investigator"),
            "the built-in survives"
        );
        let expected = format!(
            "hrdr: ignoring discovered agent profile 'explorer' from \"{}\" — it collides with a built-in agent name; built-ins cannot be overridden by discovered files",
            hrdr_tools::display_path(&user_dir, style)
        );
        println!("EXPECTED_NOTICE={expected}");
    }

    /// A directory holding far more than `MAX_AGENT_PROFILES` files yields a
    /// bounded result: ingestion stops at the cap rather than reading every
    /// file. Exercised directly on `read_dir_profiles` so it stays hermetic
    /// (no reliance on the machine's user-scope agent dirs).
    #[test]
    fn read_dir_profiles_caps_the_file_count() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..(MAX_AGENT_PROFILES + 50) {
            std::fs::write(
                dir.path().join(format!("agent{i:04}.md")),
                format!("---\nname: agent{i:04}\n---\nBody {i}.\n"),
            )
            .unwrap();
        }
        let found = read_dir_profiles(dir.path(), false).unwrap();
        let profiles = found.profiles;
        assert_eq!(
            profiles.len(),
            MAX_AGENT_PROFILES,
            "profile ingestion must stop at the aggregate file-count cap"
        );
        assert_eq!(
            found.unloadable.len(),
            1,
            "the cap records one entry for the directory, not one per unread file"
        );
        assert_eq!(found.unloadable[0].path, dir.path());
    }

    /// An agent directory that exists but cannot be read counts as having
    /// files, so the blocked-profiles notice is not silenced; missing,
    /// non-directory and empty directories hold none.
    #[test]
    fn project_has_agent_files_counts_an_unreadable_directory_as_having_files() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        assert!(!project_has_agent_files(cwd), "no agent directories yet");
        let agents = cwd.join(".hrdr").join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        assert!(!project_has_agent_files(cwd), "an empty directory has none");
        std::fs::write(agents.join("notes.txt"), "x").unwrap();
        assert!(!project_has_agent_files(cwd), "only markdown counts");
        std::fs::write(agents.join("a.md"), "body").unwrap();
        assert!(project_has_agent_files(cwd), "a markdown file counts");
        std::fs::remove_file(agents.join("a.md")).unwrap();
        std::fs::remove_file(agents.join("notes.txt")).unwrap();
        std::fs::remove_dir(&agents).unwrap();
        if !hrdr_test_support::looping_dir_symlink_or_skip(&agents) {
            return;
        }
        assert!(
            project_has_agent_files(cwd),
            "an unreadable agent directory counts as having files"
        );
    }

    /// Missing or non-directory is empty; any other error records one
    /// entry naming the directory and yields no profiles, without failing
    /// discovery.
    #[test]
    fn a_directory_read_error_is_empty_or_unloadable() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let not_a_dir = dir.path().join("agents");
        std::fs::write(&not_a_dir, "not a directory").unwrap();
        for path in [&missing, &not_a_dir] {
            let found = read_dir_profiles(path, false).unwrap();
            assert!(found.profiles.is_empty() && found.unloadable.is_empty());
        }
        let loop_link = dir.path().join("loop");
        if !hrdr_test_support::looping_dir_symlink_or_skip(&loop_link) {
            return;
        }
        let found = read_dir_profiles(&loop_link, false).unwrap();
        assert!(found.profiles.is_empty());
        assert_eq!(found.unloadable.len(), 1, "the directory is unloadable");
        assert_eq!(found.unloadable[0].path, loop_link);
        assert!(found.unloadable[0].reason.contains("could not read"));
    }

    /// No agent file can set `builtin_only`: every file carrying the key in
    /// frontmatter (whatever YAML type its value has) is refused as invalid
    /// frontmatter and skipped closed by discovery — neither `false` nor a
    /// nested mapping sneaks past. `[[subagent]]` config refuses it too (in
    /// `config::tests::sandbox_flag_is_never_set_by_config_or_env_and_unknown_flag_keys_are_refused`).
    #[test]
    fn an_agent_file_naming_builtin_only_is_refused_like_unknown_frontmatter() {
        for value in [
            "true",
            "false",
            "yes",
            "1",
            "jail",
            "~",
            "{ enabled: true }",
            "[true]",
        ] {
            let text = format!(
                "---\nname: custom\nsandbox: jail\nbuiltin_only: {value}\n---\nCustom prompt\n"
            );
            let err = parse_agent_file(&text, "custom")
                .expect_err("builtin_only is refused in an agent file")
                .to_string();
            assert!(err.contains("builtin_only"), "error names the key: {err}");

            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("custom.md"), &text).unwrap();
            let found = read_dir_profiles(dir.path(), true).expect("discovery continues");
            assert!(
                found.profiles.is_empty(),
                "a file with `builtin_only` must never load as a profile: {value}"
            );
            assert_eq!(
                found.unloadable.len(),
                1,
                "the file is recorded unloadable so it cannot silently run unjailed"
            );
            assert!(
                found.unloadable[0].reason.contains("builtin_only"),
                "reason names the key: {}",
                found.unloadable[0].reason
            );
        }

        // Without the key, the same file loads and its marker stays `false`.
        let ok = parse_agent_file(
            "---\nname: custom\nsandbox: jail\n---\nCustom prompt\n",
            "custom",
        )
        .unwrap()
        .0
        .unwrap();
        assert!(!ok.builtin_only);
        assert!(!ok.keeps_builtin_jail());
    }
}
