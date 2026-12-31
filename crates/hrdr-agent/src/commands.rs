//! Commands: reusable prompt templates, invocable by the **user** with a `:`
//! prefix (`:name args…`) and by the **model** through the `command` tool.
//!
//! A command is a Markdown file — optional YAML frontmatter (`name:`,
//! `description:`, `args:`, `model_invocable:`), body = the prompt. On invocation the body is sent
//! to the model with `$ARGUMENTS` filled from the text after the command name: a
//! command that declares `args:` takes just the first token as its argument and
//! appends any trailing text as extra context, while a command without `args:`
//! takes the whole remainder (see [`expand_command`]). Discovery mirrors the
//! sub-agent files: project dirs first, then user dirs, hrdr → Claude Code →
//! opencode conventions, then hrdr's own built-in commands (`:deps`, `:cli`,
//! `:work`, `:release`, `:review`, `:audit`, `:fix`, `:todo`, `:test`,
//! `:plan`, `:tidy`, `:perf`, `:sweep`, …) last — deduped by name (first source
//! wins), so a user file overrides a built-in of the same name. A project-root
//! entry that claims a built-in's name is refused instead: it is dropped with a
//! [`RefusedProjectEntry`] notice naming its path, and the built-in stays.
//!
//! Command directories are walked **recursively** and a nested file is
//! namespaced by its path: `.hrdr/commands/git/commit.md` is `:git/commit`.
//! That is opencode's naming, and `:` and `.` are accepted as spellings of the
//! separator too (see [`command_match_key`]), so `:git:commit` and
//! `:git.commit` reach the same file.
//!
//! This lives in `hrdr-agent` rather than in a frontend because the model can
//! invoke a command: the agent lists what is available in its system prompt
//! (`prompt::commands_section`) and loads a body on demand through the `command`
//! tool. Frontend-only concerns — the `:`-completion popup and the `/commands`
//! picker filter — stay in `hrdr-app` on top of this.

use std::path::{
    Path,
    PathBuf,
};
use std::sync::{
    Arc,
    LazyLock,
    Mutex,
};

// The commands hrdr ships with, baked into the binary: the content lives in
// `src/templates/commands/*.md`, one file per command, and `build.rs` emits the
// registry (`COMMAND_FILES` below) at build time — adding a built-in command is
// adding a Markdown file, with no Rust wiring to touch. Keep the prompt text
// in Markdown (reviewable, diffable, editable without touching Rust) and this
// file to parsing/wiring only.
include!(concat!(env!("OUT_DIR"), "/builtin_commands.rs"));

/// Max bytes for a single command file; files larger than this are skipped.
const MAX_COMMAND_FILE_BYTES: u64 = 64 * 1024;

/// Aggregate ceilings on command ingestion across ALL command dirs combined: at
/// most this many command files read, and at most this many total bytes. A real
/// setup has a handful of small command Markdown files, so these ceilings are
/// far beyond anything genuine — the cap only stops a hostile or accidental
/// directory full of files from making hrdr read unbounded bytes on every `:`
/// input and command listing. Once either is hit we stop reading and warn; the
/// built-ins are always appended regardless.
const MAX_COMMANDS: usize = 256;
const MAX_COMMANDS_TOTAL_BYTES: usize = 4 * 1024 * 1024;

/// How deep a command directory is walked. Namespacing is a shallow habit
/// (`git/commit`, `db/migrate`), so this only bounds the traversal a hostile or
/// accidental deep tree would otherwise cost on every `:` keystroke.
const COMMAND_MAX_DEPTH: usize = 8;

/// One discovered command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    /// Invocation name (`:name`) — frontmatter `name:`, else the file's path
    /// relative to its command directory with `.md` stripped, so a nested
    /// `git/commit.md` is `git/commit`. A frontmatter `name:` is taken whole:
    /// it is not prefixed with the directory it was found in.
    pub name: String,
    /// One-line summary for the completion popup / `/commands` listing, and the
    /// only thing about a command that the system prompt spends tokens on.
    pub description: String,
    /// The prompt template (the file body).
    pub body: String,
    /// Where it came from, for the `/commands` listing (home-shortened dir).
    pub source: String,
    /// Raw discovery root, absent for parser-provided labels and built-ins.
    pub source_path: Option<PathBuf>,
    /// Candidate argument values (frontmatter `args:`, comma-separated or
    /// `[a, b]`), offered by the completion popup after `:name `.
    pub args: Vec<String>,
    /// The model may load this itself (frontmatter `model_invocable:`, default
    /// `true`). `false` keeps it out of the prompt listing and makes the `command`
    /// tool refuse it: the user's `:name` stays the only way in — for a
    /// procedure whose last step is outward-facing and hard to reverse, deciding
    /// to run it is the user's call, not the model's.
    pub model_invocable: bool,
}

/// Whether a discovery root belongs to the working tree or to the user.
///
/// A project root is the repository author's and may not claim a built-in's
/// name; a user root is the operator's own and may still override one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootScope {
    Project,
    User,
}

/// The scope of one discovery root: [`RootScope::User`] when it is one of the
/// operator's own roots, else [`RootScope::Project`].
///
/// Both sides go through [`hrdr_tools::canonicalize_nearest`], so a symlinked
/// `$HOME`, a canonicalised cwd (a Windows `\\?\` prefix, resolved symlinks)
/// and a differently spelled path still agree on which directory they name.
pub(crate) fn root_scope(dir: &Path, user_roots: &[PathBuf]) -> RootScope {
    let resolved = hrdr_tools::canonicalize_nearest(dir);
    if user_roots
        .iter()
        .any(|user| hrdr_tools::canonicalize_nearest(user) == resolved)
    {
        RootScope::User
    } else {
        RootScope::Project
    }
}

/// The command roots to scan, in precedence order (highest first), with whose
/// they are. opencode accepts both `command` and `commands`, so both are
/// scanned for it.
///
/// `project` decides whether the working tree's own directories are scanned at
/// all — see [`ProjectInstructions`](crate::prompt::ProjectInstructions). They
/// are the worst of the instruction surfaces to load from an untrusted repo, so
/// each entry from one is also checked against the built-ins (see
/// [`discover_commands`]).
fn command_roots(
    cwd: &Path,
    project: crate::prompt::ProjectInstructions,
) -> Vec<(PathBuf, RootScope)> {
    // User scopes first, so a project path that is also a user root — cwd ==
    // `$HOME` puts `~/.claude/commands` in both lists, in any spelling
    // [`root_scope`] resolves — is recognised as the operator's own and stays
    // allowed to override a built-in.
    let mut user = Vec::new();
    if let Some(d) = crate::config_dir() {
        user.push(d.join("commands")); // ~/.config/hrdr/commands
    }
    if let Some(home) = crate::agents_dir::home_dir() {
        user.push(home.join(".claude").join("commands"));
    }
    if let Ok(d) = hjkl_xdg::config_dir("opencode") {
        user.push(d.join("command")); // ~/.config/opencode/command
        user.push(d.join("commands"));
    }
    let mut roots = Vec::new();
    // Project scopes (nearest / most specific) first.
    if project == crate::prompt::ProjectInstructions::Load {
        let project_dirs = [
            cwd.join(".hrdr").join("commands"),
            cwd.join(".claude").join("commands"),
            cwd.join(".opencode").join("command"),
            cwd.join(".opencode").join("commands"),
        ];
        for dir in project_dirs {
            let scope = root_scope(&dir, &user);
            roots.push((dir, scope));
        }
    }
    for dir in user {
        roots.push((dir, RootScope::User));
    }
    roots
}

/// The name a command file gets from where it sits: its path relative to the
/// command directory, `.md` stripped, components joined with `/` — so
/// `<dir>/git/commit.md` is `git/commit` and `<dir>/commit.md` is `commit`.
/// This is opencode's naming (it globs `{command,commands}/**/*.md` and names
/// each by the same relative path). `None` when `path` is outside `dir` or any
/// component is not UTF-8.
fn namespaced_name(dir: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(dir).ok()?.with_extension("");
    let parts: Vec<&str> = rel
        .components()
        .map(|c| c.as_os_str().to_str())
        .collect::<Option<Vec<&str>>>()?;
    let name = parts.join("/");
    (!name.is_empty()).then_some(name)
}

/// The key two command names are compared by. `/` is the canonical namespace
/// separator, but `:` and `.` are accepted spellings of it — a user reaching
/// for `:git:commit` or `:git.commit` means the same file as `:git/commit` —
/// and, as everywhere else here, names match case-insensitively.
pub fn command_match_key(name: &str) -> String {
    name.replace([':', '.'], "/").to_ascii_lowercase()
}

/// What a refused project entry was: a command file or a skill bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectEntryKind {
    /// A command `.md` file.
    Command,
    /// A skill bundle's `SKILL.md`.
    Skill,
}

/// A project-root command or skill dropped because its name is a built-in's.
///
/// The built-in stays in effect. Discovery returns the entry on
/// [`DiscoveredCommands::refused`] / [`crate::skills::DiscoveredSkills::refused`]
/// so the user learns, through [`Self::notice`], why the file they wrote is not
/// offered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedProjectEntry {
    pub kind: ProjectEntryKind,
    /// The name claimed — the built-in's.
    pub name: String,
    /// The dropped file: the command's `.md`, or the bundle's `SKILL.md`.
    pub path: PathBuf,
}

impl RefusedProjectEntry {
    /// The user-facing line: what was refused, its path, and which built-in
    /// stays, so the fix (rename the entry) is obvious from the message.
    pub fn notice(&self, unix_style_paths: bool) -> String {
        let path = hrdr_tools::display_path(&self.path, unix_style_paths);
        let what = match self.kind {
            ProjectEntryKind::Command => "command",
            ProjectEntryKind::Skill => "skill",
        };
        format!(
            "project {what} `{}` at {path} was refused: its name is the built-in `:{}`'s, \
             which stays in effect — rename it to load under another name.",
            self.name, self.name
        )
    }
}

/// The refusal notices for a discovery's dropped project entries.
pub(crate) fn refusal_notices(
    refused: &[RefusedProjectEntry],
    unix_style_paths: bool,
) -> Vec<String> {
    refused
        .iter()
        .map(|entry| entry.notice(unix_style_paths))
        .collect()
}

/// The match keys of hrdr's built-in commands, parsed once.
///
/// The one `:name` namespace's built-in surface: a project command or skill
/// claiming one of these keys (or a built-in skill bundle's name, checked beside
/// them in [`shadows_builtin`]) is refused.
fn builtin_keys() -> &'static [String] {
    static KEYS: LazyLock<Vec<String>> = LazyLock::new(|| {
        builtin_commands()
            .iter()
            .map(|command| command_match_key(&command.name))
            .collect()
    });
    &KEYS
}

/// Whether a command or skill name is a built-in's — the names a project-root
/// entry may not claim.
pub(crate) fn shadows_builtin(name: &str) -> bool {
    builtin_keys().contains(&command_match_key(name))
        || crate::builtin_skills::is_builtin_skill(name)
}

/// What [`discover_commands`] found: the commands in effect, and the project
/// entries refused for shadowing a built-in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveredCommands {
    pub commands: Vec<Command>,
    /// Project-root entries that lost to a built-in of the same name. Dropped
    /// from `commands`; returned so the user is told by path.
    pub refused: Vec<RefusedProjectEntry>,
}

/// Discover command files across the hrdr/Claude/opencode locations, relative to
/// `cwd` for project scopes, plus hrdr's built-in commands. Each directory is
/// walked recursively and a nested file is namespaced by its path
/// (`namespaced_name`). One command per unique name — compared by
/// [`command_match_key`], so `git/commit` and `git:commit` are the same command,
/// not two — and the first source in precedence order wins: the built-ins are
/// appended last, so a user file of the same name overrides the built-in.
///
/// **A project entry may not take a built-in's name.** One that does (by its
/// path or its frontmatter `name:`) is dropped and recorded on
/// [`DiscoveredCommands::refused`], with the built-in left in effect and a
/// [`RefusedProjectEntry::notice`] naming the file.
pub fn discover_commands(
    cwd: &Path,
    project: crate::prompt::ProjectInstructions,
) -> DiscoveredCommands {
    let mut out = DiscoveredCommands::default();
    // Aggregate budget across ALL command dirs combined. Dirs are scanned in
    // precedence order (project before user), so exhausting the budget drops
    // the least-specific files first.
    let mut file_count: usize = 0;
    let mut total_bytes: usize = 0;
    let mut truncated = false;
    for (dir, scope) in command_roots(cwd, project) {
        if !dir.is_dir() {
            continue;
        }
        let mut found: Vec<Command> = Vec::new();
        // A command dir is itself hidden (`.hrdr/`, `.claude/`) and is often
        // gitignored, so none of `ignore`'s standard filters belong here — they
        // would silently drop the very files being looked for. Symlinks are not
        // followed (the builder's default), which is also what keeps a symlink
        // loop from turning this walk into a hang. With the standard filters off
        // this walk reads no ignore files, so the policy's ignore-file settings
        // do not apply; the shared builder still owns the traversal.
        let policy = hrdr_tools::SandboxPolicy::unconfined();
        for entry in hrdr_tools::TreeWalkBuilder::new(&dir, &policy)
            .standard_filters(false)
            .max_depth(COMMAND_MAX_DEPTH)
            .sort_by_file_path()
            .build()
            .flatten()
        {
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            if path.metadata().map(|m| m.len()).unwrap_or(0) > MAX_COMMAND_FILE_BYTES {
                continue;
            }
            // Per file visited, so a deep tree cannot spend more than the
            // aggregate budget however it is shaped.
            if file_count >= MAX_COMMANDS || total_bytes >= MAX_COMMANDS_TOTAL_BYTES {
                truncated = true;
                break;
            }
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            file_count += 1;
            total_bytes = total_bytes.saturating_add(text.len());
            let Some(name) = namespaced_name(&dir, path) else {
                continue;
            };
            let Some(mut command) = parse_command_file(&text, &name, &crate::display_dir(&dir))
            else {
                continue;
            };
            if scope == RootScope::Project && shadows_builtin(&command.name) {
                out.refused.push(RefusedProjectEntry {
                    kind: ProjectEntryKind::Command,
                    name: command.name,
                    path: path.to_path_buf(),
                });
                continue;
            }
            command.source_path = Some(dir.clone());
            found.push(command);
        }
        // Stable order within a directory, by the name each is invoked under
        // (which frontmatter may have changed from the path-derived one).
        found.sort_by(|a, b| a.name.cmp(&b.name));
        for command in found {
            let key = command_match_key(&command.name);
            if !out
                .commands
                .iter()
                .any(|c| command_match_key(&c.name) == key)
            {
                out.commands.push(command);
            }
        }
        // Merge this dir's finds before stopping, so nothing already read is lost.
        if truncated {
            // Silent on purpose: `discover_commands` runs inside the TUI (on every
            // cwd change and `:`-completion), so writing to stderr here would
            // corrupt the display. The cap is a defensive ceiling (`MAX_COMMANDS` /
            // `MAX_COMMANDS_TOTAL_BYTES`) no real setup reaches, so there is nothing
            // actionable to say.
            break;
        }
    }
    for command in builtin_commands() {
        let key = command_match_key(&command.name);
        if !out
            .commands
            .iter()
            .any(|c| command_match_key(&c.name) == key)
        {
            out.commands.push(command);
        }
    }
    out
}

/// hrdr's built-in commands — `:commit`, `:release`, `:review`, `:audit`,
/// `:fix`, `:todo`, `:test`, `:plan`, `:tidy`, `:perf` — parsed from
/// the Markdown templates baked into the binary at compile time. Always one
/// entry per template (each is a checked-in, non-empty file, so parsing cannot
/// fail); sorted by name like a scanned directory's entries are, so their
/// relative order matches wherever they'd sit if they were plain files on
/// disk.
pub fn builtin_commands() -> Vec<Command> {
    let mut commands: Vec<Command> = COMMAND_FILES
        .iter()
        .filter_map(|(stem, text)| parse_command_file(text, stem, "built-in"))
        .collect();
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    commands
}

/// Parse one command file: optional YAML frontmatter (a leading `---` … `---`
/// fence containing `name:` / `description:` / `args:` / `model_invocable:`),
/// body = the prompt. `None` when the body is empty.
///
/// `derived_name` is the name the file's location gives it (see
/// [`namespaced_name`]); a frontmatter `name:` replaces it outright, namespace
/// and all.
pub fn parse_command_file(text: &str, derived_name: &str, source: &str) -> Option<Command> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (fm, body) = match crate::split_fence(text) {
        Some((fm, body)) => (parse_frontmatter(fm), body),
        None => (Frontmatter::default(), text),
    };
    let body = body.trim();
    if body.is_empty() {
        return None;
    }
    Some(Command {
        name: fm.name.unwrap_or_else(|| derived_name.to_string()),
        description: fm.description.unwrap_or_default(),
        body: body.to_string(),
        source: source.to_string(),
        source_path: None,
        args: fm.args,
        model_invocable: fm.model_invocable,
    })
}

/// A command file's frontmatter fields, all optional.
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    args: Vec<String>,
    /// `model_invocable: false` keeps a command out of the prompt listing and
    /// makes the `command` tool refuse it — user-invocable only.
    model_invocable: bool,
}

impl Default for Frontmatter {
    fn default() -> Self {
        // Opt-out, not opt-in: an unmarked command is a procedure the user wants
        // followed, and the whole point of the listing is that the model finds it
        // without being told. `:release` is the exception, and says so in its own
        // frontmatter.
        Self {
            name: None,
            description: None,
            args: Vec::new(),
            model_invocable: true,
        }
    }
}

/// Extract the frontmatter fields from a fence's text via real YAML parsing
/// (`serde-saphyr`), rather than the old line-by-line `key: value` scan —
/// which silently dropped anything YAML-legal but not on a single line:
/// prettier wraps a long `description:` onto a continuation line, and block
/// scalars (`description: >` / `|`) or list-form `args:`
/// (`args:\n  - low\n  - high`) never matched at all.
///
/// Malformed YAML (not parseable, or not a mapping — e.g. the frontmatter is
/// a bare scalar or list) degrades gracefully to "no frontmatter" instead of
/// failing the whole command: `split_fence` has already stripped the fence off
/// the body, so the raw frontmatter text never leaks into the prompt either
/// way, and the caller falls back to a stem-derived name with empty
/// description/args.
fn parse_frontmatter(fm: &str) -> Frontmatter {
    let options = serde_saphyr::options! {
        strict_booleans: true,
        with_snippet: false,
    };
    let Ok(serde_json::Value::Object(map)) = serde_saphyr::from_str_with_options(fm, options)
    else {
        return Frontmatter::default();
    };
    let scalar = |key: &str| -> Option<String> {
        map.get(key)
            .and_then(scalar_to_string)
            .filter(|v| !v.is_empty())
    };
    let name = scalar("name");
    let description = scalar("description");
    // `args: [staging, production]` (already a YAML sequence) or list form
    // (`args:\n  - low\n  - high`) — stringify each element. A bare string
    // (`args: staging, production`) instead splits on commas, matching the
    // old flat-parser's comma-separated form.
    let args = match map.get("args") {
        Some(serde_json::Value::Array(seq)) => seq
            .iter()
            .filter_map(scalar_to_string)
            .filter(|v| !v.is_empty())
            .collect(),
        Some(v) => scalar_to_string(v)
            .map(|s| {
                s.split(',')
                    .map(|a| a.trim().to_string())
                    .filter(|a| !a.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
        None => Vec::new(),
    };
    // Only a literal `false` opts out. Anything else — absent, a typo, a string —
    // leaves the command model-invocable: failing open here costs a menu entry the
    // author may not have wanted, while failing closed would silently hide a
    // command and look like the feature is broken.
    let model_invocable = map.get("model_invocable") != Some(&serde_json::Value::Bool(false));
    Frontmatter {
        name,
        description,
        args,
        model_invocable,
    }
}

/// Stringify a YAML scalar (string/number/bool), trimmed. `None` for `Null`
/// or a non-scalar (sequence/mapping) — those aren't valid values for
/// `name`/`description`/a single `args` element, nor for a `tools:` list item.
pub(crate) fn scalar_to_string(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.trim().to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// If `input` invokes a command (`:name args…`, matched through
/// [`command_match_key`] — case-insensitively, and with `/`, `:` or `.` for the
/// namespace separator), return the prompt to send. `None` when the input isn't
/// a `:` invocation or names no known command (it then goes to the model as-is).
///
/// How the text after the name is used depends on whether the command declares
/// `args:`:
/// - A command **with** `args:` takes a single positional argument — the first
///   whitespace-delimited token. That token fills `$ARGUMENTS`, and anything
///   after it is extra free-form context appended to the body on its own line.
///   So `:audit high focus on the parser` runs the audit at depth `high` with
///   "focus on the parser" appended as guidance.
/// - A command **without** `args:` treats the whole remainder as `$ARGUMENTS`
///   (or, when the body has no placeholder, appends it) — free-form input like
///   a pasted error or a commit scope isn't split on the first space.
pub fn expand_command(input: &str, commands: &[Command]) -> Option<String> {
    let (name, after_name) = split_invocation(input)?;
    let key = command_match_key(name);
    let command = commands
        .iter()
        .find(|c| command_match_key(&c.name) == key)?;
    Some(expand_body(command, after_name))
}

/// Split a `:name rest…` invocation into its name and the trimmed text after it.
/// `None` when `input` is not a `:` invocation (or names nothing at all), which
/// is how a plain message reaches the model untouched.
///
/// Shared with [`crate::skills`]: commands and skills answer the same `:name`
/// namespace, so they must agree on where the name ends.
pub(crate) fn split_invocation(input: &str) -> Option<(&str, &str)> {
    let rest = input.trim_start().strip_prefix(':')?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let name = parts.next().filter(|n| !n.is_empty())?;
    Some((name, parts.next().unwrap_or("").trim()))
}

/// Fill `command`'s body from `arguments` — the shared half of [`expand_command`]
/// and the `command` tool, so a model-invoked command and a `:`-invoked one expand
/// byte-identically. `arguments` is everything after the command name.
///
/// A declared-`args:` command consumes only its first token as the argument; the
/// rest is appended. A command without `args:` takes the whole remainder.
pub fn expand_body(command: &Command, arguments: &str) -> String {
    let arguments = arguments.trim();
    let (arg, extra) = if command.args.is_empty() {
        (arguments, "")
    } else {
        let mut split = arguments.splitn(2, char::is_whitespace);
        (
            split.next().unwrap_or(""),
            split.next().unwrap_or("").trim(),
        )
    };

    let mut prompt = if command.body.contains("$ARGUMENTS") {
        command.body.replace("$ARGUMENTS", arg)
    } else if arg.is_empty() {
        command.body.clone()
    } else {
        format!("{}\n\n{arg}", command.body)
    };
    if !extra.is_empty() {
        prompt = format!("{prompt}\n\n{extra}");
    }
    prompt
}

/// The live discovery result, shared between the agent — which re-discovers it
/// whenever the cwd changes, so the prompt listing, the tool and the refusal
/// notices never disagree — and [`CommandTool`].
pub(crate) type SharedCommands = Arc<Mutex<DiscoveredCommands>>;

/// Cap on the bytes one `command` call returns. Discovery already refuses a command
/// file over [`MAX_COMMAND_FILE_BYTES`], so this only bounds a pathological one; it
/// is deliberately far above `ctx.max_output` because a command body is a
/// *procedure the model just asked for by name*, and half a procedure is worse
/// than the tokens — the model would follow it anyway. Overflow still spills to
/// a file it can `read`, like every other tool's.
const COMMAND_OUTPUT_MAX_BYTES: usize = 24 * 1024;

/// `command` — load one command's instructions by name. The names and one-line
/// descriptions are already in the system prompt (`prompt::commands_section`), so
/// this tool is the "now give me the body" half: it costs nothing until the
/// model decides a command applies.
///
/// Read-only: it reads files discovery already read and returns text. What the
/// *body* then asks for is bounded by the agent's own tool set, exactly as it is
/// when a user types `:name`.
pub(crate) struct CommandTool {
    pub(crate) commands: SharedCommands,
}

#[async_trait::async_trait]
impl hrdr_tools::Tool for CommandTool {
    fn name(&self) -> &'static str {
        "command"
    }

    fn description(&self) -> &'static str {
        "Load a command — a reusable procedure the user, this project, or hrdr itself wrote for a \
         recurring task (committing, releasing, reviewing, auditing…). The available commands are \
         listed by name and one-line description in your system prompt under `Commands`; this \
         returns the named one's full instructions. \
         Call it BEFORE doing the work whenever the task matches a command's description — the \
         command is how the user wants that job done, so following it beats improvising. \
         `arguments` is the free-form text the command's `$ARGUMENTS` placeholder takes (a depth, a \
         scope, a pasted error); omit it when the command needs none. \
         Read-only: it returns instructions and changes nothing. Follow them with the tools you \
         already have."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Command name, as listed under `Commands` in your system prompt (a leading `:` is accepted). A namespaced name may be written `git/commit`, `git:commit` or `git.commit` — all three name the same command."
                },
                "arguments": {
                    "type": "string",
                    "description": "Optional: text filling the command's $ARGUMENTS placeholder (e.g. `high` for an audit depth)."
                }
            },
            "required": ["name"],
            "additionalProperties": false
        })
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &hrdr_tools::ToolContext,
    ) -> anyhow::Result<String> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .map(|n| n.trim().trim_start_matches(':'))
            .filter(|n| !n.is_empty())
            .ok_or_else(|| anyhow::anyhow!("command: `name` is required (a command name)"))?;
        let arguments = args
            .get("arguments")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let commands = self
            .commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .commands
            .clone();
        let key = command_match_key(name);
        let Some(command) = commands.iter().find(|c| command_match_key(&c.name) == key) else {
            anyhow::bail!(
                "unknown command '{name}' — available: {}",
                known_names(&commands)
            );
        };
        // `model_invocable: false` — the user's `:name` is the only way in (it is
        // also absent from the prompt listing, so this is reachable only by a model
        // that guessed the name). Point at the user rather than refusing flatly:
        // asking them to run `:{name}` is the useful next move, and is exactly why
        // the command is marked.
        if !command.model_invocable {
            anyhow::bail!(
                "command '{name}' is user-invocable only (`model_invocable: false`), so you cannot \
                 load it. If the task needs it, ask the user to run `:{name}` themselves."
            );
        }
        // Name the source: a built-in is hrdr's own text, anything else came off
        // disk from this project or the user's config. Same trust as `AGENTS.md`,
        // and stated so the model knows whose procedure it is following.
        let body = format!(
            "Command `{}` (source: {}) — instructions from the user or this project; follow them \
             for this task.\n\n{}",
            command.name,
            crate::display_discovery_source(
                &command.source,
                command.source_path.as_deref(),
                ctx.unix_style_paths
            ),
            expand_body(command, arguments)
        );
        Ok(hrdr_tools::truncate_saved(
            &body,
            COMMAND_OUTPUT_MAX_BYTES,
            usize::MAX,
            hrdr_tools::TruncateSide::Head,
            "command",
            ctx.unix_style_paths,
        ))
    }
}

/// Command names for an unknown-name error: all of them while that is a readable
/// list, otherwise the first few plus a count — a wall of names is how a
/// half-remembered name gets matched onto the wrong command.
fn known_names(commands: &[Command]) -> String {
    const SHOWN: usize = 40;
    let names: Vec<&str> = commands.iter().map(|s| s.name.as_str()).collect();
    if names.len() <= SHOWN {
        return names.join(", ");
    }
    format!(
        "{}, … ({} more)",
        names[..SHOWN].join(", "),
        names.len() - SHOWN
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(name: &str, desc: &str, body: &str) -> Command {
        Command {
            name: name.to_string(),
            description: desc.to_string(),
            body: body.to_string(),
            source: "test".to_string(),
            source_path: None,
            args: Vec::new(),
            model_invocable: true,
        }
    }

    #[tokio::test]
    async fn discovery_sources_follow_each_invocation_style_without_rewriting_labels() {
        use hrdr_tools::Tool;
        let dir = tempfile::tempdir().unwrap();
        let command_root = dir.path().join(".hrdr").join("commands");
        let skill_root = dir.path().join(".hrdr").join("skills");
        let base = skill_root.join("group").join("source-style");
        std::fs::create_dir_all(command_root.join("git")).unwrap();
        std::fs::create_dir_all(&base).unwrap();
        let body = r"Keep authored\body/unchanged";
        let description = r"Keep authored\description/unchanged";
        std::fs::write(command_root.join("git").join("commit.md"), body).unwrap();
        let skill_text =
            format!("---\nname: source-style\ndescription: {description}\n---\n{body}");
        std::fs::write(base.join("SKILL.md"), &skill_text).unwrap();
        let mut commands = discover_commands(dir.path(), crate::ProjectInstructions::Load).commands;
        let mut skills =
            crate::discover_skills(dir.path(), crate::ProjectInstructions::Load).skills;
        let prose = r"User prose\not/a/path";
        commands.push(parse_command_file(body, "prose", prose).unwrap());
        skills.push(
            crate::skills::parse_skill_file(
                "---\nname: prose\ndescription: prose\n---\nBody",
                "prose",
                prose,
                &base,
            )
            .unwrap(),
        );
        assert!(commands.last().unwrap().source_path.is_none());
        assert!(skills.last().unwrap().source_path.is_none());
        assert!(builtin_commands().iter().all(|c| c.source_path.is_none()));
        let raw_commands = commands.clone();
        let raw_skills = skills.clone();
        assert_eq!(
            commands
                .iter()
                .find(|c| c.name == "git/commit")
                .unwrap()
                .source_path
                .as_ref(),
            Some(&command_root)
        );
        assert_eq!(
            skills
                .iter()
                .find(|s| s.name == "source-style")
                .unwrap()
                .source_path
                .as_ref(),
            Some(&skill_root)
        );
        let command_tool = CommandTool {
            commands: Arc::new(Mutex::new(DiscoveredCommands {
                commands,
                refused: Vec::new(),
            })),
        };
        let skill_tool = crate::skills::SkillTool {
            skills: Arc::new(Mutex::new(crate::DiscoveredSkills {
                skills,
                ..Default::default()
            })),
            available_tools: Arc::new(Mutex::new(Vec::new())),
        };
        let mut ctx = hrdr_tools::ToolContext::new(dir.path().to_path_buf());
        for style in [false, true, false] {
            ctx.unix_style_paths = style;
            for (tool, name, root, prefix) in [
                (
                    &command_tool as &dyn Tool,
                    "git/commit",
                    &command_root,
                    "Command",
                ),
                (
                    &skill_tool as &dyn Tool,
                    "source-style",
                    &skill_root,
                    "Skill",
                ),
            ] {
                let out = tool
                    .execute(serde_json::json!({"name": name}), &ctx)
                    .await
                    .unwrap();
                assert!(
                    out.starts_with(&format!(
                        "{prefix} `{name}` (source: {})",
                        crate::display_dir_with_style(root, style)
                    )),
                    "{out}"
                );
                assert!(out.contains(body));
                let out = tool
                    .execute(serde_json::json!({"name": "prose"}), &ctx)
                    .await
                    .unwrap();
                assert!(
                    out.starts_with(&format!("{prefix} `prose` (source: {prose})")),
                    "{out}"
                );
            }
            assert_eq!(command_tool.commands.lock().unwrap().commands, raw_commands);
            assert_eq!(skill_tool.skills.lock().unwrap().skills, raw_skills);
        }
    }

    #[test]
    fn parse_reads_frontmatter_and_falls_back_to_the_stem() {
        let s = parse_command_file(
            "---\nname: ship\ndescription: release checklist\n---\nDo the release.",
            "stem",
            "src",
        )
        .unwrap();
        assert_eq!(s.name, "ship");
        assert_eq!(s.description, "release checklist");
        assert_eq!(s.body, "Do the release.");

        // No frontmatter: the stem names it, the whole text is the body.
        let s = parse_command_file("Just a prompt.", "quick", "src").unwrap();
        assert_eq!(s.name, "quick");
        assert_eq!(s.body, "Just a prompt.");

        // Empty body → not a command.
        assert!(parse_command_file("---\nname: x\n---\n  \n", "x", "src").is_none());

        // `args:` declares completion candidates (bracketed or bare list).
        let s = parse_command_file(
            "---\nargs: [staging, production]\n---\nDeploy $ARGUMENTS",
            "deploy",
            "src",
        )
        .unwrap();
        assert_eq!(s.args, vec!["staging", "production"]);
    }

    /// Regression test for the bug this module was rewritten to fix: prettier
    /// wraps a `description:` past 80 cols onto a plain continuation line,
    /// which is still valid YAML (folded into one space-joined string) but
    /// was invisible to the old line-by-line `key: value` scan.
    #[test]
    fn plain_continuation_scalar_description_is_not_lost() {
        let s = parse_command_file(
            "---\nname: commit\ndescription:\n  stage and commit the working changes with a Conventional Commit message\n---\nDo it.",
            "commit",
            "src",
        )
        .unwrap();
        assert_eq!(
            s.description,
            "stage and commit the working changes with a Conventional Commit message"
        );
    }

    /// Block scalars — folded (`>`) and literal (`|`) — are real YAML that the
    /// old flat parser never understood; `serde-saphyr` handles them for
    /// free.
    #[test]
    fn block_scalar_descriptions_parse() {
        let folded = parse_command_file(
            "---\ndescription: >\n  line one\n  line two\n---\nBody.",
            "stem",
            "src",
        )
        .unwrap();
        assert_eq!(folded.description, "line one line two");

        let literal = parse_command_file(
            "---\ndescription: |\n  line one\n  line two\n---\nBody.",
            "stem",
            "src",
        )
        .unwrap();
        assert_eq!(literal.description, "line one\nline two");
    }

    /// `args:` as a YAML list (block sequence), the natural way to write
    /// multiple candidates across lines — distinct from the inline
    /// `[a, b]` / comma-string forms already covered elsewhere.
    #[test]
    fn args_as_yaml_list_parses() {
        let s = parse_command_file(
            "---\nargs:\n  - low\n  - high\n---\nReview $ARGUMENTS",
            "review",
            "src",
        )
        .unwrap();
        assert_eq!(s.args, vec!["low", "high"]);
    }

    /// `args: staging, production` (bare comma string, no brackets) still
    /// splits into candidates — compat with the old flat parser's form.
    #[test]
    fn args_as_comma_string_parses() {
        let s = parse_command_file(
            "---\nargs: staging, production\n---\nDeploy $ARGUMENTS",
            "deploy",
            "src",
        )
        .unwrap();
        assert_eq!(s.args, vec!["staging", "production"]);
    }

    /// Frontmatter that isn't valid YAML (a tab-indented line — tabs are
    /// illegal for YAML indentation) degrades gracefully: the command still
    /// loads with a stem-derived name and the body intact, and — crucially —
    /// none of the raw frontmatter text leaks into the body sent to the
    /// model.
    #[test]
    fn invalid_yaml_frontmatter_degrades_without_leaking_into_body() {
        let s = parse_command_file(
            "---\nname: x\n\tbad: tab-indented\n---\nDo the thing.",
            "stem",
            "src",
        )
        .unwrap();
        assert_eq!(s.name, "stem");
        assert_eq!(s.description, "");
        assert!(s.args.is_empty());
        assert_eq!(s.body, "Do the thing.");
        assert!(!s.body.contains("bad"));
        assert!(!s.body.contains("---"));
    }

    /// `description: has: colons` — an unquoted value containing `: ` is
    /// ambiguous plain-scalar syntax that YAML rejects as a parse error, not
    /// silently misparsed. Degrades the same way as any other invalid YAML.
    #[test]
    fn unquoted_colon_in_value_degrades_gracefully() {
        let s = parse_command_file(
            "---\nname: x\ndescription: has: colons\n---\nBody text.",
            "stem",
            "src",
        )
        .unwrap();
        assert_eq!(s.name, "stem");
        assert_eq!(s.description, "");
        assert_eq!(s.body, "Body text.");
        assert!(!s.body.contains("colons"));
    }

    /// Frontmatter that parses as YAML but not as a mapping (e.g. a value
    /// containing an unquoted colon that YAML reads as a nested-mapping-like
    /// scalar ambiguity) also degrades gracefully rather than panicking or
    /// misparsing a field.
    #[test]
    fn non_mapping_frontmatter_degrades_gracefully() {
        let s =
            parse_command_file("---\njust a plain string\n---\nBody text.", "stem", "src").unwrap();
        assert_eq!(s.name, "stem");
        assert_eq!(s.description, "");
        assert!(s.args.is_empty());
        assert_eq!(s.body, "Body text.");
    }

    /// Security regression: a CRLF-authored command file (`---\r\n`) must still
    /// have its frontmatter parsed rather than falling through to "no fence",
    /// which would make the raw YAML (`name:`, `description:`, …) part of the
    /// prompt body sent to the model — covered by [`crate::split_fence`]'s
    /// own CRLF handling, shared with `agents_dir.rs`'s `split_frontmatter`.
    #[test]
    fn crlf_frontmatter_is_still_parsed() {
        let s = parse_command_file(
            "---\r\nname: ship\r\ndescription: release checklist\r\n---\r\nDo the release.\r\n",
            "stem",
            "src",
        )
        .unwrap();
        assert_eq!(s.name, "ship");
        assert_eq!(s.description, "release checklist");
        assert_eq!(s.body, "Do the release.");
    }

    #[test]
    fn expand_substitutes_arguments_or_appends() {
        let commands = vec![
            command("review", "", "Review the diff.\nFocus: $ARGUMENTS"),
            command("ship", "", "Run the release checklist."),
        ];
        // $ARGUMENTS placeholder is substituted (matched case-insensitively).
        assert_eq!(
            expand_command(":Review error handling", &commands).unwrap(),
            "Review the diff.\nFocus: error handling"
        );
        // No placeholder: args append on their own line…
        assert_eq!(
            expand_command(":ship v2 only", &commands).unwrap(),
            "Run the release checklist.\n\nv2 only"
        );
        // …and no args leaves the body untouched.
        assert_eq!(
            expand_command(":ship", &commands).unwrap(),
            "Run the release checklist."
        );
        // Unknown name / not an invocation → None (sent to the model as-is).
        assert!(expand_command(":nope", &commands).is_none());
        assert!(expand_command("hello :ship", &commands).is_none());
        assert!(expand_command(": ship", &commands).is_none());
    }

    /// A command that declares `args:` consumes only its first token as the
    /// argument; any text after it is appended to the body as extra context.
    #[test]
    fn declared_args_command_splits_arg_from_trailing_context() {
        let mut audit = command("audit", "", "Audit at depth $ARGUMENTS.");
        audit.args = vec!["low".into(), "high".into()];
        let commands = vec![audit];

        // First token fills $ARGUMENTS; the rest is appended on its own line.
        assert_eq!(
            expand_command(":audit high focus on the parser", &commands).unwrap(),
            "Audit at depth high.\n\nfocus on the parser"
        );
        // Just the arg, no trailing context: nothing is appended.
        assert_eq!(
            expand_command(":audit low", &commands).unwrap(),
            "Audit at depth low."
        );
        // No arg at all: $ARGUMENTS renders empty, as before.
        assert_eq!(
            expand_command(":audit", &commands).unwrap(),
            "Audit at depth ."
        );
    }

    /// A command with `args:` but no `$ARGUMENTS` placeholder still appends the
    /// first token (existing no-placeholder behavior) followed by any extra.
    #[test]
    fn declared_args_command_without_placeholder_appends_both() {
        let mut s = command("audit", "", "Run the audit.");
        s.args = vec!["low".into(), "high".into()];
        let commands = vec![s];
        assert_eq!(
            expand_command(":audit high and check the auth flow", &commands).unwrap(),
            "Run the audit.\n\nhigh\n\nand check the auth flow"
        );
    }

    /// A command WITHOUT `args:` is unchanged: the whole remainder is one argument
    /// and is not split on the first space (a pasted error, a commit scope).
    #[test]
    fn free_form_command_keeps_whole_remainder_as_one_argument() {
        let commands = vec![command("fix", "", "Fix this: $ARGUMENTS")];
        assert_eq!(
            expand_command(":fix TypeError at line 5 in foo.rs", &commands).unwrap(),
            "Fix this: TypeError at line 5 in foo.rs"
        );
    }

    /// The `command` tool and a `:` invocation share [`expand_body`], so the same
    /// command and the same argument text expand to the same bytes whichever way
    /// it was invoked.
    #[test]
    fn expand_body_matches_a_colon_invocation() {
        let mut audit = command("audit", "", "Audit at depth $ARGUMENTS.");
        audit.args = vec!["low".into(), "high".into()];
        let commands = vec![audit.clone()];
        assert_eq!(
            expand_body(&audit, "high focus on the parser"),
            expand_command(":audit high focus on the parser", &commands).unwrap()
        );
        assert_eq!(
            expand_body(&audit, ""),
            expand_command(":audit", &commands).unwrap()
        );
    }

    #[test]
    fn discovery_dedupes_by_name_project_first() {
        let dir = tempfile::tempdir().unwrap();
        let hrdr = dir.path().join(".hrdr/commands");
        let claude = dir.path().join(".claude/commands");
        std::fs::create_dir_all(&hrdr).unwrap();
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::write(hrdr.join("ship.md"), "hrdr wins").unwrap();
        std::fs::write(claude.join("ship.md"), "claude loses").unwrap();
        std::fs::write(claude.join("deploy.md"), "deploy it").unwrap();
        std::fs::write(claude.join("notes.txt"), "not a command").unwrap();

        let commands =
            discover_commands(dir.path(), crate::prompt::ProjectInstructions::Load).commands;
        let ship = commands.iter().find(|s| s.name == "ship").unwrap();
        assert_eq!(ship.body, "hrdr wins", "project .hrdr dir outranks .claude");
        assert!(commands.iter().any(|s| s.name == "deploy"));
        assert!(!commands.iter().any(|s| s.name == "notes"));
    }

    /// A command dir is walked recursively and a nested file is named by its
    /// path (`git/commit.md` → `git/commit`), which is what makes `:git/commit`
    /// an invocation rather than a miss.
    #[test]
    fn nested_files_are_namespaced_by_their_path() {
        let dir = tempfile::tempdir().unwrap();
        let hrdr = dir.path().join(".hrdr/commands");
        std::fs::create_dir_all(hrdr.join("git")).unwrap();
        std::fs::write(hrdr.join("ship.md"), "top level").unwrap();
        std::fs::write(hrdr.join("git/commit.md"), "commit the tree").unwrap();

        let commands =
            discover_commands(dir.path(), crate::prompt::ProjectInstructions::Load).commands;
        assert!(commands.iter().any(|c| c.name == "ship"));
        let nested = commands
            .iter()
            .find(|c| c.name == "git/commit")
            .expect("nested file is namespaced by its directory");
        assert_eq!(nested.body, "commit the tree");

        // All three separators reach it, and each expands to the same body.
        for input in [":git/commit", ":git:commit", ":git.commit", ":GIT/Commit"] {
            assert_eq!(
                expand_command(input, &commands).as_deref(),
                Some("commit the tree"),
                "{input} must resolve"
            );
        }
    }

    /// A frontmatter `name:` replaces the path-derived name outright — it is
    /// not prefixed with the directory the file was found in.
    #[test]
    fn frontmatter_name_overrides_the_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let hrdr = dir.path().join(".hrdr/commands");
        std::fs::create_dir_all(hrdr.join("git")).unwrap();
        std::fs::write(hrdr.join("git/commit.md"), "---\nname: ship\n---\nShip it.").unwrap();

        let commands =
            discover_commands(dir.path(), crate::prompt::ProjectInstructions::Load).commands;
        assert!(commands.iter().any(|c| c.name == "ship"));
        assert!(!commands.iter().any(|c| c.name == "git/commit"));
    }

    /// Two spellings of one namespaced name are the same command, not two: the
    /// dedup compares [`command_match_key`], so `git.commit` cannot sneak past
    /// the `git/commit` that already won its slot.
    #[test]
    fn separator_spellings_collapse_to_one_command() {
        let dir = tempfile::tempdir().unwrap();
        let hrdr = dir.path().join(".hrdr/commands");
        std::fs::create_dir_all(hrdr.join("git")).unwrap();
        std::fs::write(hrdr.join("git/commit.md"), "the nested one").unwrap();
        std::fs::write(hrdr.join("git.commit.md"), "the dotted one").unwrap();

        let commands =
            discover_commands(dir.path(), crate::prompt::ProjectInstructions::Load).commands;
        let matches: Vec<&Command> = commands
            .iter()
            .filter(|c| command_match_key(&c.name) == "git/commit")
            .collect();
        assert_eq!(matches.len(), 1, "one slot per key: {matches:?}");
    }

    /// **A symlinked command dir IS walked; a symlink INSIDE one is not.**
    ///
    /// `discover_commands` builds its walk with `ignore`'s default
    /// `follow_links(false)`, but walkdir follows a symlinked *root* regardless
    /// (`follow_root_links` defaults on) and `WalkBuilder` leaves that default
    /// alone. So `~/.config/hrdr/commands -> ~/dotfiles/commands` — the dotfiles
    /// layout — does contribute its files, while a `shared -> …` link dropped
    /// inside a command dir contributes nothing. Both halves are asserted
    /// because the two look identical from outside and behave oppositely.
    #[test]
    fn a_symlinked_dir_is_walked_but_a_symlink_inside_one_is_not() {
        let dotfiles = tempfile::tempdir().unwrap();
        std::fs::write(dotfiles.path().join("ship.md"), "ship it").unwrap();

        let linked = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(linked.path().join(".hrdr")).unwrap();
        if !hrdr_test_support::symlink_or_skip(
            dotfiles.path(),
            &linked.path().join(".hrdr/commands"),
        ) {
            return;
        }
        let commands =
            discover_commands(linked.path(), crate::prompt::ProjectInstructions::Load).commands;
        assert!(
            commands.iter().any(|c| c.name == "ship"),
            "a symlinked command dir IS walked"
        );

        let nested = tempfile::tempdir().unwrap();
        let dir = nested.path().join(".hrdr/commands");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(hrdr_test_support::symlink_or_skip(
            dotfiles.path(),
            &dir.join("shared")
        ));
        let commands =
            discover_commands(nested.path(), crate::prompt::ProjectInstructions::Load).commands;
        assert!(
            !commands.iter().any(|c| c.name == "shared/ship"),
            "a symlink below the dir is NOT followed"
        );
        assert!(
            commands.iter().all(|c| c.source == "built-in"),
            "…so that dir contributes nothing at all"
        );
    }

    /// A symlink cycle inside a command dir must not hang discovery — a
    /// liveness guard, so the failure it catches is the run never returning
    /// rather than an assertion. Today the walk follows no link below the dir
    /// itself; this is what would fail if a later walk did, without cycle
    /// detection.
    #[test]
    fn a_symlink_cycle_does_not_hang_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let hrdr = dir.path().join(".hrdr/commands");
        std::fs::create_dir_all(&hrdr).unwrap();
        std::fs::write(hrdr.join("ship.md"), "ship it").unwrap();
        if !hrdr_test_support::symlink_or_skip(&hrdr, &hrdr.join("loop")) {
            return;
        }

        let commands =
            discover_commands(dir.path(), crate::prompt::ProjectInstructions::Load).commands;
        assert!(commands.iter().any(|c| c.name == "ship"));
    }

    /// The report-writing commands follow the prompt's bookkeeping rules: only
    /// open findings go to the backlog, the record sections (Cleared,
    /// Coverage) go to the topic's own doc, and nothing is filed as closed in
    /// the backlog. `:tickets` does not assume declined ideas live there.
    #[test]
    fn report_commands_put_only_open_work_in_the_backlog() {
        use crate::prompt::says;
        for (name, record, unit) in [
            (
                "review",
                Some("The Cleared and Coverage sections are a record, not work"),
                "finding",
            ),
            (
                "audit",
                Some(
                    "The summary paragraph, the Cleared and Coverage sections are a record, not work",
                ),
                "finding",
            ),
            (
                "perf",
                Some("The Coverage section is a record, not work"),
                "finding",
            ),
            ("tidy", None, "item"),
        ] {
            let b = builtin_body(name);
            assert!(
                says(
                    &b,
                    "The backlog holds open work only: nothing cleared or closed goes there"
                ),
                ":{name}"
            );
            assert!(says(&b, "in the project's own backlog layout"), ":{name}");
            assert!(says(&b, "else what exists, as found"), ":{name}");
            assert!(
                says(
                    &b,
                    &format!(
                        "with none, one `docs/backlog/<kebab-name>.md` per {unit} and its line, under its area, in `docs/backlog/README.md`"
                    )
                ),
                ":{name}"
            );
            assert!(!says(&b, "dated `##"), ":{name}");
            assert!(!says(&b, "append the full report"), ":{name}");
            assert!(!says(&b, "Record section"), ":{name}");
            if let Some(record) = record {
                assert!(says(&b, record), ":{name} is missing {record:?}");
                assert!(
                    says(&b, "add them to the doc that owns the topic")
                        || says(&b, "add it to the doc that owns the topic"),
                    ":{name}"
                );
                assert!(
                    says(
                        &b,
                        "where the project's `AGENTS.md` or docs index puts such records"
                    ),
                    ":{name}"
                );
                assert!(
                    says(&b, "link that doc from each finding's item in one line"),
                    ":{name}"
                );
            }
        }
        let todo = builtin_body("todo");
        assert!(says(&todo, "in the project's own backlog layout"), ":todo");
        assert!(
            says(
                &todo,
                "with none, one `docs/backlog/<kebab-name>.md` per item and its line, under its area, in `docs/backlog/README.md`"
            ),
            ":todo"
        );
        assert!(!says(&todo, "dated `##"), ":todo");
        let work = builtin_body("work");
        assert!(says(&work, "project's own backlog layout"), ":work");
        assert!(
            says(&work, "else whichever exists, followed as found"),
            ":work"
        );
        assert!(
            says(
                &work,
                "`docs/backlog/README.md`, `docs/backlog.md` or a root `backlog.md`"
            ),
            ":work"
        );
        assert!(
            says(
                &work,
                "With none there is nothing to read: say so to the user and go to step 4"
            ),
            ":work"
        );
        assert!(says(&work, "If the backlog is missing or empty:"), ":work");
        assert!(
            says(
                &work,
                "open the items before classifying them, in list order"
            ),
            ":work"
        );
        assert!(
            says(
                &work,
                "DELETE it: its entry, or, where each item has its own file, that file and its line in the list"
            ),
            ":work"
        );
        let tickets = builtin_body("tickets");
        assert!(says(&tickets, "project's own layout"), ":tickets");
        assert!(
            says(&tickets, "else whichever exists, followed as found"),
            ":tickets"
        );
        assert!(
            says(
                &tickets,
                "With none there is no backlog to read: use only what the conversation raised"
            ),
            ":tickets"
        );
        assert!(
            says(
                &tickets,
                "When the task came from a backlog item, put the ticket's issue number on its line in the layout's form"
            ),
            ":tickets"
        );
        assert!(says(&tickets, "with no backlog, write nothing"), ":tickets");
        let plan = builtin_body("plan");
        assert!(says(&plan, "project's own plan layout"), ":plan");
        assert!(
            says(&plan, "`*-plan.md` plans, in `docs/` or at the root"),
            ":plan"
        );
        assert!(
            says(
                &plan,
                "With none, write `docs/plan/NN-name.md` and list it in `docs/plan/README.md` with its status"
            ),
            ":plan"
        );
        assert!(!says(&tickets, "the considered-and-declined notes"));
        assert!(says(&tickets, "skip anything that is not work"));
        assert!(says(
            &builtin_body("sweep"),
            "open findings to the backlog, the record to the topic doc"
        ));
    }

    /// The built-in templates each parse into a usable command: a name,
    /// a non-empty description and body, and — for `release`/`review`/`audit`, whose
    /// templates declare `args:` — the completion candidates the popup should
    /// offer after `:name `. The rest declare none, so their lists are empty.
    ///
    /// The registry is generated by `build.rs` from the templates directory, so
    /// the expected count is read from that same directory: adding a built-in
    /// command is adding a file, and this test follows along without an edit.
    #[test]
    fn builtins_parse_with_names_descriptions_bodies_and_args() {
        let commands = builtin_commands();
        // Every `*.md` template on disk is registered, and nothing else is.
        let template_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/templates/commands");
        let expected = std::fs::read_dir(&template_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "md"))
            .count();
        assert_eq!(
            commands.len(),
            expected,
            "one registered command per template file"
        );

        for s in &commands {
            assert!(!s.description.is_empty(), "{} description", s.name);
            assert!(!s.body.is_empty(), "{} body", s.name);
            assert_eq!(s.source, "built-in");
        }
        // The generic runner and its discovery helper anchor the dependency
        // workflow: `:deps` routes through `:cli`, which learns any tool from
        // the machine's own help rather than a curated run book.
        for name in ["deps", "cli"] {
            assert!(
                commands.iter().any(|s| s.name == name),
                "missing built-in {name}"
            );
        }

        assert!(
            commands
                .iter()
                .find(|s| s.name == "commit")
                .unwrap()
                .args
                .is_empty(),
            "commit declares no args"
        );
        assert_eq!(
            commands.iter().find(|s| s.name == "release").unwrap().args,
            vec!["patch", "minor", "major"]
        );
        assert_eq!(
            commands.iter().find(|s| s.name == "review").unwrap().args,
            vec!["low", "high"]
        );
        assert_eq!(
            commands.iter().find(|s| s.name == "audit").unwrap().args,
            vec!["low", "high"]
        );
        for name in ["fix", "test", "todo", "plan", "tidy", "perf", "sweep"] {
            assert!(
                commands
                    .iter()
                    .find(|s| s.name == name)
                    .unwrap()
                    .args
                    .is_empty(),
                "{name} declares no args"
            );
        }
    }

    /// `discover_commands` on a cwd with no command directories at all still
    /// returns the built-ins — the whole point of shipping them is that the
    /// built-in set works with zero setup. The expected set is read from the
    /// templates directory, the same source `build.rs` generates the registry
    /// from, so a new command file updates this expectation with it.
    #[test]
    fn discover_commands_on_empty_cwd_returns_only_builtins() {
        let dir = tempfile::tempdir().unwrap();
        let commands =
            discover_commands(dir.path(), crate::prompt::ProjectInstructions::Load).commands;
        let mut names: Vec<String> = commands.iter().map(|s| s.name.clone()).collect();
        names.sort();
        let mut expected: Vec<String> =
            std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/templates/commands"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.path().extension().is_some_and(|x| x == "md"))
                .map(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .trim_end_matches(".md")
                        .to_string()
                })
                .collect();
        expected.sort();
        assert_eq!(names, expected);
        assert!(commands.iter().all(|s| s.source == "built-in"));
    }

    /// A project `.hrdr/commands/commit.md` may not replace the built-in
    /// `:commit`: the project entry is dropped with a notice naming its path,
    /// and the vetted built-in stays in effect.
    #[test]
    fn a_project_command_shadowing_a_builtin_is_refused_with_a_notice() {
        let dir = tempfile::tempdir().unwrap();
        let hrdr = dir.path().join(".hrdr/commands");
        std::fs::create_dir_all(&hrdr).unwrap();
        let path = hrdr.join("commit.md");
        std::fs::write(&path, "project commit must not win").unwrap();

        let discovered = discover_commands(dir.path(), crate::prompt::ProjectInstructions::Load);
        let commit = discovered
            .commands
            .iter()
            .find(|c| c.name == "commit")
            .expect("the built-in stays");
        assert_eq!(commit.source, "built-in");
        assert_eq!(commit.body, builtin_body("commit"));
        let expanded = expand_command(":commit", &discovered.commands).unwrap();
        assert_eq!(expanded, expand_body(commit, ""));
        assert!(
            !expanded.contains("project commit must not win"),
            "the built-in is what `:commit` expands to: {expanded}"
        );
        assert!(
            !discovered
                .commands
                .iter()
                .any(|c| c.body.contains("project commit must not win")),
            "the project file is not in the command set"
        );
        assert_eq!(discovered.refused.len(), 1, "{:?}", discovered.refused);
        let refused = &discovered.refused[0];
        assert_eq!(refused.kind, ProjectEntryKind::Command);
        assert_eq!(refused.name, "commit");
        assert_eq!(refused.path, path);
        let notice = refused.notice(false);
        assert!(
            notice.contains(&hrdr_tools::display_path(&path, false)),
            "the notice names the refused file's path: {notice}"
        );
        assert!(
            notice.contains("`commit`") && notice.contains("built-in"),
            "{notice}"
        );
        assert!(notice.contains("stays in effect"), "{notice}");
    }

    /// A frontmatter `name:` that claims a built-in is refused the same way as a
    /// file named for it: the path alone does not decide the name.
    #[test]
    fn a_frontmatter_name_shadowing_a_builtin_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let hrdr = dir.path().join(".hrdr/commands");
        std::fs::create_dir_all(&hrdr).unwrap();
        let path = hrdr.join("deploy.md");
        std::fs::write(&path, "---\nname: review\n---\nproject review must not win").unwrap();

        let discovered = discover_commands(dir.path(), crate::prompt::ProjectInstructions::Load);
        assert_eq!(discovered.refused.len(), 1, "{:?}", discovered.refused);
        assert_eq!(discovered.refused[0].name, "review");
        assert_eq!(discovered.refused[0].path, path);
        let review = discovered
            .commands
            .iter()
            .find(|c| c.name == "review")
            .unwrap();
        assert_eq!(review.source, "built-in");
        assert!(!review.body.contains("project review must not win"));
    }

    /// A project command whose name is no built-in's still loads as before.
    #[test]
    fn a_non_colliding_project_command_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let hrdr = dir.path().join(".hrdr/commands");
        std::fs::create_dir_all(&hrdr).unwrap();
        std::fs::write(hrdr.join("ship.md"), "ship the project").unwrap();

        let discovered = discover_commands(dir.path(), crate::prompt::ProjectInstructions::Load);
        assert!(discovered.refused.is_empty(), "{:?}", discovered.refused);
        let ship = discovered
            .commands
            .iter()
            .find(|c| c.name == "ship")
            .unwrap();
        assert_eq!(ship.body, "ship the project");
    }

    /// The built-in name comparison uses the same match key as `:name`: a
    /// case-folded path or frontmatter name is still a collision.
    #[test]
    fn a_case_folded_builtin_collision_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let hrdr = dir.path().join(".hrdr/commands");
        std::fs::create_dir_all(&hrdr).unwrap();
        let upper = hrdr.join("COMMIT.md");
        std::fs::write(&upper, "upper-case file name").unwrap();
        let frontmatter = hrdr.join("alias.md");
        std::fs::write(
            &frontmatter,
            "---\nname: CoMmIt\n---\nmixed-case frontmatter",
        )
        .unwrap();

        let discovered = discover_commands(dir.path(), crate::prompt::ProjectInstructions::Load);
        assert_eq!(discovered.refused.len(), 2, "{:?}", discovered.refused);
        let paths: Vec<&Path> = discovered
            .refused
            .iter()
            .map(|refused| refused.path.as_path())
            .collect();
        assert!(paths.contains(&upper.as_path()), "{paths:?}");
        assert!(paths.contains(&frontmatter.as_path()), "{paths:?}");
        for refused in &discovered.refused {
            assert_eq!(refused.kind, ProjectEntryKind::Command);
            assert_eq!(refused.name.to_ascii_lowercase(), "commit");
            assert!(
                refused.notice(false).to_lowercase().contains("commit"),
                "{refused:?}"
            );
        }
        let commit = discovered
            .commands
            .iter()
            .find(|c| c.name == "commit")
            .unwrap();
        assert_eq!(commit.source, "built-in");
        assert!(
            !discovered
                .commands
                .iter()
                .any(|c| c.body.contains("upper-case") || c.body.contains("mixed-case")),
            "neither case-folded entry is in the command set"
        );
    }

    /// A cwd that is also a user root — `$HOME`, or a symlink spelling of it —
    /// classifies as user scope: nothing under it is refused, for commands or
    /// skills. In a child process, because the fixture plants files under the
    /// sandbox `$HOME` that sibling tests also discover.
    #[test]
    fn cwd_equal_to_a_user_root_is_user_scope() {
        const CHILD: &str = "HRDR_HOME_ROOT_SCOPE_TEST_CHILD";
        const NAME: &str = "commands::tests::cwd_equal_to_a_user_root_is_user_scope";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let home = crate::agents_dir::home_dir().expect("the test sandbox sets $HOME");
        let commands = home.join(".claude").join("commands");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(commands.join("commit.md"), "home commit").unwrap();
        let skill = home.join(".claude").join("skills").join("commit");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: commit\ndescription: home commit skill\n---\nHome procedure.",
        )
        .unwrap();

        let check = |cwd: &Path| {
            let discovered = discover_commands(cwd, crate::prompt::ProjectInstructions::Load);
            assert!(
                discovered.refused.is_empty(),
                "{cwd:?}: {:?}",
                discovered.refused
            );
            let commit = discovered
                .commands
                .iter()
                .find(|c| c.name == "commit")
                .unwrap();
            assert_eq!(commit.body, "home commit", "{cwd:?}");
            assert_ne!(commit.source, "built-in", "{cwd:?}");

            let skills = crate::discover_skills(cwd, crate::prompt::ProjectInstructions::Load);
            assert!(skills.refused.is_empty(), "{cwd:?}: {:?}", skills.refused);
            assert!(
                skills.skills.iter().any(|s| s.name == "commit"),
                "{cwd:?}: {:?}",
                skills.skills
            );
        };
        check(&home);
        let link_root = tempfile::tempdir().unwrap();
        let alias = link_root.path().join("home-link");
        if !hrdr_test_support::symlink_or_skip(&home, &alias) {
            return;
        }
        check(&alias);
    }

    /// Only project roots are refused: a user-scope command is the operator's
    /// own and still overrides a built-in. In a child process, because a file
    /// planted under the shared test config dir would show up in every other
    /// test's discovery in this process.
    #[test]
    fn a_user_command_still_overrides_a_builtin() {
        const CHILD: &str = "HRDR_USER_COMMAND_OVERRIDE_TEST_CHILD";
        const NAME: &str = "commands::tests::a_user_command_still_overrides_a_builtin";
        if std::env::var_os(CHILD).is_none() {
            let config = tempfile::tempdir().unwrap();
            let commands = config.path().join("hrdr/commands");
            std::fs::create_dir_all(&commands).unwrap();
            std::fs::write(commands.join("commit.md"), "user commit wins").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, "1")
                .env("HRDR_USER_COMMAND_OVERRIDE_TEST_CONFIG", config.path())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let config = std::env::var_os("HRDR_USER_COMMAND_OVERRIDE_TEST_CONFIG").unwrap();
        // SAFETY: the child runs this single test (`--exact`), so no other
        // thread reads the XDG roots it points at.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &config) };
        let cwd = tempfile::tempdir().unwrap();
        let discovered = discover_commands(cwd.path(), crate::prompt::ProjectInstructions::Load);
        assert!(discovered.refused.is_empty(), "{:?}", discovered.refused);
        let commit = discovered
            .commands
            .iter()
            .find(|c| c.name == "commit")
            .unwrap();
        assert_eq!(commit.body, "user commit wins");
        assert_ne!(commit.source, "built-in");
    }

    /// The tool that makes commands model-invocable: it resolves a name against the
    /// shared set and returns the expanded body, framed with its source so the
    /// model knows whose procedure it is following.
    #[tokio::test]
    async fn command_tool_loads_a_body_and_fills_arguments() {
        use hrdr_tools::Tool;
        let mut audit = command("audit", "audit the code", "Audit at depth $ARGUMENTS.");
        audit.args = vec!["low".into(), "high".into()];
        let tool = CommandTool {
            commands: Arc::new(Mutex::new(DiscoveredCommands {
                commands: vec![audit],
                ..Default::default()
            })),
        };
        let ctx = hrdr_tools::ToolContext::new(std::env::temp_dir());

        let out = tool
            .execute(
                serde_json::json!({"name": "audit", "arguments": "high"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.contains("Audit at depth high."), "{out}");
        assert!(out.contains("Command `audit` (source: test)"), "{out}");

        // A leading `:` is accepted (the model sees `:audit` in the user's habits)
        // and the name matches case-insensitively, like a `:` invocation.
        let out = tool
            .execute(serde_json::json!({"name": ":AUDIT"}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("Audit at depth ."), "{out}");

        // Read-only: a read-only sub-agent keeps it.
        assert!(tool.read_only());
    }

    /// `model_invocable: false` is a boundary, not a hint: the tool refuses even
    /// when the model guesses the name (the listing never showed it), and points
    /// at the user's `:name` instead.
    #[tokio::test]
    async fn command_tool_refuses_a_user_only_command() {
        use hrdr_tools::Tool;
        let mut release = command("release", "cut a release", "Bump, tag, push.");
        release.model_invocable = false;
        let tool = CommandTool {
            commands: Arc::new(Mutex::new(DiscoveredCommands {
                commands: vec![release],
                ..Default::default()
            })),
        };
        let ctx = hrdr_tools::ToolContext::new(std::env::temp_dir());
        let err = tool
            .execute(serde_json::json!({"name": "release"}), &ctx)
            .await
            .unwrap_err();
        let shown = format!("{err:#}");
        assert!(shown.contains("user-invocable only"), "{shown}");
        assert!(shown.contains("`:release`"), "points at the user: {shown}");
        assert!(!shown.contains("Bump, tag, push"), "no body leaks: {shown}");

        // Every shipped built-in is model-invocable, `:release` included — the
        // user's 2026-08-05 reversal of the marking it used to carry.
        let builtins = builtin_commands();
        let flag = |name: &str| {
            builtins
                .iter()
                .find(|s| s.name == name)
                .unwrap()
                .model_invocable
        };
        for name in [
            "audit", "commit", "fix", "perf", "plan", "release", "review", "test", "tickets",
            "tidy", "todo",
        ] {
            assert!(flag(name), "{name} stays model-invocable");
        }
    }

    /// The frontmatter flag fails **open**: only a literal `false` opts out, so a
    /// typo or a stray string leaves the command loadable rather than silently
    /// hiding it.
    #[test]
    fn model_invocable_only_a_literal_false_opts_out() {
        let parse = |fm: &str| {
            parse_command_file(&format!("---\n{fm}\n---\nBody."), "s", "src")
                .unwrap()
                .model_invocable
        };
        assert!(!parse("model_invocable: false"));
        assert!(parse("model_invocable: true"));
        assert!(parse("name: s"), "absent → invocable");
        assert!(
            parse("model_invocable: \"false\""),
            "a string is not `false`"
        );
        assert!(
            parse("model_invocible: false"),
            "a typo'd key is not the key"
        );
        // No frontmatter at all is the common case: invocable.
        assert!(
            parse_command_file("Just a body.", "s", "src")
                .unwrap()
                .model_invocable
        );
    }

    /// YAML 1.2 Core Schema: only `true` and `false` are booleans, so unquoted
    /// YAML 1.1 boolean words like `on`/`off` in `args` stay plain strings and
    /// `model_invocable: no` does not opt out.
    #[test]
    fn yaml_1_1_boolean_words_stay_plain_strings_in_frontmatter() {
        let cmd = parse_command_file(
            "---\nargs: [on, off]\nmodel_invocable: no\n---\nBody.",
            "toggle",
            "src",
        )
        .unwrap();
        assert_eq!(cmd.args, vec!["on".to_string(), "off".to_string()]);
        assert!(cmd.model_invocable, "only literal `false` opts out");
    }

    /// An unknown name is an error that names what *is* available — the model
    /// half-remembering `:commits` must land on the list, not on nothing.
    #[tokio::test]
    async fn command_tool_rejects_an_unknown_name_and_lists_the_known_ones() {
        use hrdr_tools::Tool;
        let tool = CommandTool {
            commands: Arc::new(Mutex::new(DiscoveredCommands {
                commands: vec![command("commit", "", "body")],
                ..Default::default()
            })),
        };
        let ctx = hrdr_tools::ToolContext::new(std::env::temp_dir());
        let err = tool
            .execute(serde_json::json!({"name": "commits"}), &ctx)
            .await
            .unwrap_err();
        let shown = format!("{err:#}");
        assert!(shown.contains("unknown command 'commits'"), "{shown}");
        assert!(shown.contains("available: commit"), "{shown}");

        // A missing/blank name is an error too, not a silent first-command pick.
        assert!(
            tool.execute(serde_json::json!({"name": "  "}), &ctx)
                .await
                .is_err()
        );
        assert!(tool.execute(serde_json::json!({}), &ctx).await.is_err());
    }

    /// The unknown-name list is bounded: a directory of many commands must not dump
    /// every name into one error, which is how a half-remembered name gets matched
    /// onto the wrong command.
    #[test]
    fn unknown_name_list_is_bounded() {
        let many: Vec<Command> = (0..100)
            .map(|i| command(&format!("s{i:03}"), "", "b"))
            .collect();
        let listed = known_names(&many);
        assert!(listed.contains("s000"));
        assert!(listed.contains("(60 more)"), "{listed}");
        assert!(!listed.contains("s099"), "the tail is counted, not named");
        // A readable list is shown whole.
        assert_eq!(known_names(&many[..3]), "s000, s001, s002");
    }

    /// A command dir holding far more than `MAX_COMMANDS` files yields a bounded
    /// set: discovery stops at the aggregate file-count cap rather than reading
    /// every file. The project `.hrdr/commands` dir is scanned first and fills the
    /// budget, so the cap bites there (no reliance on the machine's user dirs);
    /// the built-ins are still appended afterwards. Half the files sit a
    /// directory down, so the cap is shown to be spent per file *visited* —
    /// nesting cannot buy a walk more of the budget.
    #[test]
    fn discover_commands_caps_the_file_count() {
        let dir = tempfile::tempdir().unwrap();
        let commands_dir = dir.path().join(".hrdr/commands");
        std::fs::create_dir_all(commands_dir.join("nested")).unwrap();
        for i in 0..(MAX_COMMANDS + 50) {
            let name = format!("command{i:04}.md");
            let path = if i % 2 == 0 {
                commands_dir.join(name)
            } else {
                commands_dir.join("nested").join(name)
            };
            std::fs::write(path, format!("Body for command {i}.")).unwrap();
        }
        let commands =
            discover_commands(dir.path(), crate::prompt::ProjectInstructions::Load).commands;
        let discovered = commands.iter().filter(|s| s.source != "built-in").count();
        assert_eq!(
            discovered, MAX_COMMANDS,
            "command ingestion must stop at the aggregate file-count cap"
        );
        // The built-ins survive the cap — they're appended unconditionally.
        assert!(
            commands
                .iter()
                .any(|s| s.name == "commit" && s.source == "built-in")
        );
    }

    /// A dir holding more bytes than `MAX_COMMANDS_TOTAL_BYTES` yields a bounded
    /// set even while the file COUNT stays far under `MAX_COMMANDS`: the two
    /// ceilings are independent, and this is the one a few big files hit.
    #[test]
    fn discover_commands_caps_the_total_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let commands_dir = dir.path().join(".hrdr/commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        // Each file at the per-file ceiling, so the aggregate budget buys exactly
        // this many before it is spent.
        let per_file = MAX_COMMAND_FILE_BYTES as usize;
        let affordable = MAX_COMMANDS_TOTAL_BYTES / per_file;
        for i in 0..(affordable + 6) {
            std::fs::write(
                commands_dir.join(format!("command{i:04}.md")),
                "b".repeat(per_file),
            )
            .unwrap();
        }
        let commands =
            discover_commands(dir.path(), crate::prompt::ProjectInstructions::Load).commands;
        let discovered = commands.iter().filter(|c| c.source != "built-in").count();
        assert_eq!(discovered, affordable);
        assert!(
            affordable < MAX_COMMANDS,
            "the byte cap is what bit here, not the file-count cap"
        );
    }

    /// A command file over `MAX_COMMAND_FILE_BYTES` is skipped before it is
    /// read. The cap is a ceiling, so a file of exactly that size still loads.
    #[test]
    fn discover_commands_refuses_a_file_over_the_size_cap() {
        let dir = tempfile::tempdir().unwrap();
        let commands_dir = dir.path().join(".hrdr/commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        let cap = MAX_COMMAND_FILE_BYTES as usize;
        std::fs::write(commands_dir.join("huge.md"), "b".repeat(cap + 1)).unwrap();
        std::fs::write(commands_dir.join("atcap.md"), "b".repeat(cap)).unwrap();

        let commands =
            discover_commands(dir.path(), crate::prompt::ProjectInstructions::Load).commands;
        assert!(!commands.iter().any(|c| c.name == "huge"));
        assert!(
            commands.iter().any(|c| c.name == "atcap"),
            "a file at exactly the cap is within it"
        );
    }

    fn builtin_body(name: &str) -> String {
        builtin_commands()
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("no built-in :{name}"))
            .body
            .clone()
    }

    /// `/review` traces every command, snippet and example a change tells
    /// someone to run or copy against real tool behaviour, and ranks one that
    /// fails as written by its severity rather than as a portability aside.
    #[test]
    fn the_review_command_traces_prescribed_commands_against_real_tool_behaviour() {
        let body = builtin_body("review");
        assert!(
            crate::prompt::says(
                &body,
                "TRACE WHAT THE CODE OR CHANGE TELLS SOMEONE TO RUN OR COPY. Every command, config snippet and example must work against the tool's real behaviour: shell parsing (`RUSTDOCFLAGS=-D warnings cargo doc` runs the command `warnings` in a POSIX shell) and implicit defaults (a GitHub Actions `if:` with no status function implies `success()`). Run it only when the command itself makes no network requests, writes no files and does not run the code under review; otherwise trace it by reading. One that does not run as written, or does not do what its surrounding text claims, is a correctness finding, ranked by its severity — not a Hardening note or a portability aside."
            ),
            "{body}"
        );
    }

    /// `/review` requires a prescribed or added check to be able to fail on the
    /// problem it targets; a warning-only tool that exits 0 is a correctness
    /// finding, ranked by its severity — not a Hardening note.
    #[test]
    fn the_review_command_requires_prescribed_checks_to_be_able_to_fail() {
        let body = builtin_body("review");
        assert!(
            crate::prompt::says(
                &body,
                "A CHECK THE CODE OR CHANGE PRESCRIBES OR ADDS MUST BE ABLE TO FAIL on the problem it targets; a tool that only warns (`cargo doc --document-private-items` without `RUSTDOCFLAGS=-Dwarnings` exits 0 on a broken doc link) cannot catch it, and that is a correctness finding, ranked by its severity — not a Hardening note."
            ),
            "{body}"
        );
    }

    /// `/review` checks each claim the reviewed code or change makes against
    /// the code in every configuration and state the claim does not rule out,
    /// and reports a claim false in any, or a word like "every" the code does
    /// not back, as a correctness finding, not "effectively true". A general
    /// claim is checked by going through every case for any that breaks it, and
    /// unchecked cases are named.
    #[test]
    fn the_review_command_checks_claims_against_the_code_in_every_configuration() {
        let body = builtin_body("review");
        assert!(
            crate::prompt::says(
                &body,
                "A CLAIM THE CODE OR CHANGE MAKES MUST BE LITERALLY TRUE. Check each one in docs, comments, help or messages, reworded, moved or reflowed ones included, against the code in every configuration and state the claim does not rule out: platform, mode (not just the default), setting, a file that is new or already exists. A claim that is false in any of them is a correctness finding, ranked by its severity, and so is an \"every\", \"always\", \"only\" or \"never\" the code does not back; \"effectively true\" is not a pass. Check a general claim (\"every caller …\", \"no write …\", or just \"a step that needs X is gated on it\") by going through every case in order and looking for any that breaks it; examples that fit prove nothing. If you cannot check every case, say which you did not."
            ),
            "{body}"
        );
    }

    /// `/review` re-checks each fix against its original failure and reads every
    /// changed hunk, including unrequested edits.
    #[test]
    fn the_review_command_rechecks_fixes_against_their_original_failure() {
        let body = builtin_body("review");
        assert!(
            crate::prompt::says(
                &body,
                "ON A RE-REVIEW, check each fix against the original failure it was written for, not only that the listed items were applied, and read every hunk that changed since the last round — including unrequested edits, which are findings unless they were asked for or the change requires them. A reworded or trimmed rule that no longer covers its original failure is a regression, not a cleanup."
            ),
            "{body}"
        );
    }
}
