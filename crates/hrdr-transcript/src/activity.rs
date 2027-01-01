//! Unified activity sections: runs of thinking blocks and groupable tool calls
//! between chat outputs, rendered as one expandable section with a collapsed
//! summary.
//!
//! The section boundaries, member ordering, summary data and summary text are
//! shared by every frontend (the native TUI, the WebAssembly PWA and future
//! renderers). The core only inspects [`Entry`] values; layout, styling and
//! expanded/collapsed view state belong to each renderer.

use std::collections::BTreeSet;

use serde::{
    Deserialize,
    Serialize,
};

use crate::DisplayEntry;
use crate::Entry;
use crate::EntryKind;

/// Built-in tools that always render in full and break an activity section:
/// their diff is the point of the call, so they never fold into a summary.
const ALWAYS_FULL_TOOLS: [&str; 2] = ["edit", "replace"];

/// Tool argument keys carrying a file path, matching the aliases the built-in
/// file tools accept.
const FILE_PATH_KEYS: [&str; 7] = [
    "path",
    "file_path",
    "filepath",
    "file",
    "filename",
    "file_name",
    "path_to_file",
];

/// Whether `name` is one of the always-full tools (`edit`, `replace`).
pub fn is_always_full_tool(name: &str) -> bool {
    ALWAYS_FULL_TOOLS.contains(&name)
}

/// How one transcript entry relates to activity sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityRole {
    /// A renderable member of a section: a non-empty thinking block or a
    /// groupable tool call.
    Member,
    /// An invisible entry (an empty assistant turn or an empty thinking block)
    /// absorbed into the surrounding section without splitting it.
    Absorbed,
    /// A visible entry that ends any section: user text, non-empty assistant
    /// text, notices, stats, `edit`/`replace` calls and the rest.
    Breaker,
}

/// The role `entry` plays in an activity section.
///
/// Emptiness is judged on the display-cleaned text, so an entry holding only a
/// wrapper block counts as empty.
pub fn activity_role(entry: &Entry) -> ActivityRole {
    match entry.display() {
        DisplayEntry::Reasoning { text, .. } => {
            if text.trim().is_empty() {
                ActivityRole::Absorbed
            } else {
                ActivityRole::Member
            }
        }
        DisplayEntry::Tool { name, .. } => {
            if is_always_full_tool(name) {
                ActivityRole::Breaker
            } else {
                ActivityRole::Member
            }
        }
        DisplayEntry::Assistant(text) => {
            if text.trim().is_empty() {
                ActivityRole::Absorbed
            } else {
                ActivityRole::Breaker
            }
        }
        _ => ActivityRole::Breaker,
    }
}

/// Whether `entry` is a renderable member of an activity section.
pub fn is_activity_member(entry: &Entry) -> bool {
    activity_role(entry) == ActivityRole::Member
}

/// One tool family's contribution to an activity section's summary.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ActivityToolCount {
    /// The tool name as reported by the call.
    pub name: String,
    /// Distinct file paths for a built-in file tool, or call count otherwise.
    pub count: usize,
    /// Whether `count` counts distinct file paths rather than calls.
    pub distinct_paths: bool,
}

impl ActivityToolCount {
    /// The summary phrase for this tool family's settled calls (`Ran 2
    /// commands`, `Read 1 file`, `Searched for 2 patterns`, or `{name} {count}`
    /// for an unrecognised tool). Each segment is capitalised as its own
    /// statement; an unmapped tool keeps its own spelling.
    pub fn text(&self) -> String {
        match tool_action(&self.name) {
            Some(action) => {
                let noun = action.noun_for(self.count);
                let phrase = if action.has_for {
                    format!("{} for {} {noun}", action.past, self.count)
                } else {
                    format!("{} {} {noun}", action.past, self.count)
                };
                crate::capitalize_first(&phrase)
            }
            None => format!("{} {}", self.name, self.count),
        }
    }
}

/// The collapsed summary data for one activity section: what the section has
/// **finished**, never what it is still doing. Live state — the spinner, the
/// progressive verb, the running clock — belongs to each member's own row and
/// to the running-turn working row, so the summary neither animates nor reads
/// the wall clock.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ActivitySummary {
    /// Sum of the settled `took_ms` durations of the section's thoughts, when
    /// any settled thought has timing.
    pub thought_ms: Option<u64>,
    /// Whether the section has any settled thought member, regardless of
    /// whether its duration is known.
    pub has_settled_thoughts: bool,
    /// Per-tool counts of the settled calls, in first-seen order.
    pub tools: Vec<ActivityToolCount>,
    /// Whether every settled tool call in the section succeeded; a still-running
    /// call (which has not reported `ok` yet) does not fail the section.
    pub all_ok: bool,
}

/// What the summary line's mark reports: what the section has done so far. A
/// renderer draws the success mark for [`Self::Ok`], the failure mark for
/// [`Self::Failed`], and no mark — or a neutral one — for
/// [`Self::NothingSettled`]; never a spinner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActivityMark {
    /// Nothing has settled yet, so the line has nothing to mark.
    NothingSettled,
    /// Every settled member succeeded.
    Ok,
    /// A settled member failed.
    Failed,
}

impl ActivitySummary {
    /// The summary's ` · `-joined segments: the aggregate thinking time of the
    /// settled thoughts, and one past-tense count per tool family with a
    /// settled call, each segment capitalised as its own statement. Empty until
    /// a member settles.
    pub fn sections(&self) -> Vec<String> {
        let mut sections = Vec::new();
        if let Some(ms) = self.thought_ms {
            sections.push(format!("Thought for {}", human_duration(ms)));
        } else if self.has_settled_thoughts {
            sections.push("Thought".to_string());
        }
        sections.extend(self.tool_sections());
        sections
    }

    /// Just the settled tool/file count segments, without the thinking segment.
    pub fn tool_sections(&self) -> Vec<String> {
        self.tools.iter().map(ActivityToolCount::text).collect()
    }

    /// The collapsed summary as one line (` · `-joined segments); empty until a
    /// member settles. Reports only what has settled — a running member's live
    /// tail is the renderer's to add.
    pub fn text(&self) -> String {
        self.sections().join(" · ")
    }

    /// The summary line's mark: success once a member has settled without a
    /// failure, failure once a settled call failed, and no mark at all until
    /// something settles.
    pub fn mark(&self) -> ActivityMark {
        if !self.all_ok {
            ActivityMark::Failed
        } else if self.has_settled_members() {
            ActivityMark::Ok
        } else {
            ActivityMark::NothingSettled
        }
    }

    /// Whether any member has settled, so the summary has something to report.
    fn has_settled_members(&self) -> bool {
        self.has_settled_thoughts || !self.tools.is_empty()
    }
}

/// One expandable activity section: consecutive thinking blocks and groupable
/// tool calls between chat outputs, in original transcript order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivitySection {
    /// Transcript index of the section's first member; the stable head used to
    /// key expansion state.
    pub head: usize,
    /// Transcript index one past the section's last owned entry.
    pub end: usize,
    /// Renderable member indices (thoughts and groupable tool calls) in
    /// original order.
    pub members: Vec<usize>,
    /// Empty assistant turns absorbed by the section (they still count as
    /// numbered messages for jump targets).
    pub absorbed_assistants: usize,
    /// Whether any renderable member is a tool call (rather than only thoughts).
    pub has_tools: bool,
    /// The collapsed summary.
    pub summary: ActivitySummary,
}

impl ActivitySection {
    /// The summary's segments, as [`ActivitySummary::sections`].
    pub fn sections(&self) -> Vec<String> {
        self.summary.sections()
    }

    /// The collapsed summary line, as [`ActivitySummary::text`].
    pub fn text(&self) -> String {
        self.summary.text()
    }

    /// Whether `index` is a renderable member of this section.
    pub fn has_member(&self, index: usize) -> bool {
        self.members.contains(&index)
    }
}

/// The expansion state of one activity section: the three steps the section
/// summary moves a renderer through.
///
/// A renderer keeps one of these per section — its own identity for the
/// section, and which member bodies are open — and moves it with the
/// transitions below, so every frontend (the TUI, the hub PWA) applies the same
/// rules: the summary folds or lists the section, a member row opens that
/// member's body alone, and folding closes every body the list showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivitySectionState {
    /// The summary line stands alone; no member shows.
    Collapsed,
    /// The summary line with one one-line row per member, no body open.
    Listed,
    /// Listed, with at least one member's body open under its row.
    MemberOpen,
}

impl ActivitySectionState {
    /// The state of a section that is `listed` (its member list shown) and
    /// whose `open_member` says whether any member body is open. A section that
    /// is not listed has no open body: folding it closes every one.
    pub fn of(listed: bool, open_member: bool) -> Self {
        match (listed, open_member) {
            (false, _) => Self::Collapsed,
            (true, false) => Self::Listed,
            (true, true) => Self::MemberOpen,
        }
    }

    /// Whether the member list is shown (the section is listed or has an open
    /// member body).
    pub fn is_listed(self) -> bool {
        !matches!(self, Self::Collapsed)
    }

    /// Whether a member body may be shown open.
    pub fn has_open_member(self) -> bool {
        matches!(self, Self::MemberOpen)
    }

    /// The state after the section summary was toggled — a click on the
    /// summary row, or `Esc` on the list: a collapsed section lists its
    /// members, and any listed state folds back, closing the open bodies.
    pub fn summary_toggled(self) -> Self {
        if self.is_listed() {
            Self::Collapsed
        } else {
            Self::Listed
        }
    }

    /// The state after a member's body was set `open`: the section stays
    /// listed and is [`Self::MemberOpen`] while any member is open. A collapsed
    /// section stays collapsed — a member body is only ever shown under its row.
    pub fn member_toggled(self, open: bool) -> Self {
        match (self.is_listed(), open) {
            (false, _) => Self::Collapsed,
            (true, true) => Self::MemberOpen,
            (true, false) => Self::Listed,
        }
    }
}

/// The activity section containing `index`, if `index` is a member or an
/// absorbed entry inside one.
pub fn activity_section_at(transcript: &[Entry], index: usize) -> Option<ActivitySection> {
    let entry = transcript.get(index)?;
    if activity_role(entry) == ActivityRole::Breaker {
        return None;
    }
    let mut run_start = index;
    while run_start > 0 && activity_role(&transcript[run_start - 1]) != ActivityRole::Breaker {
        run_start -= 1;
    }
    let head =
        (run_start..=index).find(|&i| activity_role(&transcript[i]) == ActivityRole::Member)?;
    let mut end = head + 1;
    while end < transcript.len() && activity_role(&transcript[end]) != ActivityRole::Breaker {
        end += 1;
    }
    if index < head || index >= end {
        return None;
    }
    Some(build_section(transcript, head, end))
}

/// Every activity section in `transcript`, in order.
pub fn activity_sections(transcript: &[Entry]) -> Vec<ActivitySection> {
    let mut sections = Vec::new();
    let mut index = 0;
    while index < transcript.len() {
        if activity_role(&transcript[index]) == ActivityRole::Member
            && let Some(section) = activity_section_at(transcript, index)
            && section.head == index
        {
            index = section.end;
            sections.push(section);
            continue;
        }
        index += 1;
    }
    sections
}

/// The activity-section tail a transcript change invalidated: the index of the
/// first cached section that may have changed and the sections that replace it
/// from there on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivitySectionDelta {
    /// Index in the caller's cached section list where the replacement starts;
    /// the cached list truncates to this length.
    pub from: usize,
    /// The sections replacing the cached tail from `from` on.
    pub sections: Vec<ActivitySection>,
}

/// The sections to replace from the first one `earliest_dirty` may have changed
/// on, given the sections cached for the transcript before the change.
///
/// `previous` must be [`activity_sections`] of the transcript before the
/// change, and `earliest_dirty` the earliest entry index the change touched:
/// every entry before it is unchanged, and any entry the change appended sits
/// after them. Sections ending before `earliest_dirty` are left out of the
/// returned tail, so a change at the tail of a long transcript re-serialises
/// only the affected sections; a section straddling the change is rebuilt whole.
pub fn activity_sections_delta(
    transcript: &[Entry],
    previous: &[ActivitySection],
    earliest_dirty: usize,
) -> ActivitySectionDelta {
    let from = previous
        .iter()
        .position(|section| section.end >= earliest_dirty)
        .unwrap_or(previous.len());
    // A section that straddles the change starts before it, so scanning has to
    // start at its head; anything earlier is already settled.
    let start = previous
        .get(from)
        .map_or(earliest_dirty, |section| section.head.min(earliest_dirty));
    let mut sections = Vec::new();
    let mut index = start;
    while index < transcript.len() {
        if activity_role(&transcript[index]) == ActivityRole::Member
            && let Some(section) = activity_section_at(transcript, index)
            && section.head == index
        {
            index = section.end;
            sections.push(section);
            continue;
        }
        index += 1;
    }
    ActivitySectionDelta { from, sections }
}

/// The head index of the activity section the member at `index` belongs to.
///
/// Returns `None` when `index` is out of bounds or is not a renderable member
/// (an `edit`/`replace` call or another breaker has no section head).
pub fn activity_section_head(transcript: &[Entry], index: usize) -> Option<usize> {
    let entry = transcript.get(index)?;
    if activity_role(entry) != ActivityRole::Member {
        return None;
    }
    let mut head = index;
    let mut cursor = index;
    while cursor > 0 {
        cursor -= 1;
        match activity_role(&transcript[cursor]) {
            ActivityRole::Member => head = cursor,
            ActivityRole::Absorbed => {}
            ActivityRole::Breaker => break,
        }
    }
    Some(head)
}

fn build_section(transcript: &[Entry], head: usize, end: usize) -> ActivitySection {
    let mut members = Vec::new();
    let mut absorbed_assistants = 0usize;
    let mut thought_ms: Option<u64> = None;
    let mut has_settled_thoughts = false;
    let mut all_ok = true;
    let mut has_tools = false;
    let mut tools: Vec<ToolAccumulator> = Vec::new();
    let open_tail = transcript.len().saturating_sub(1);

    for (index, entry) in transcript.iter().enumerate().take(end).skip(head) {
        match activity_role(entry) {
            ActivityRole::Member => {
                members.push(index);
                match &entry.kind {
                    EntryKind::Reasoning { took_ms, .. } => match took_ms {
                        Some(ms) => {
                            has_settled_thoughts = true;
                            thought_ms = Some(thought_ms.unwrap_or(0).saturating_add(*ms));
                        }
                        // A thought with no recorded duration is still streaming
                        // while it is the open tail, so it has not settled;
                        // legacy unstamped and restored transcripts
                        // legitimately have older settled thoughts with
                        // `took_ms: None`, and those count as settled with no
                        // timing to report.
                        None if index == open_tail => {}
                        None => has_settled_thoughts = true,
                    },
                    EntryKind::Tool {
                        name,
                        args,
                        ok,
                        done,
                        ..
                    } => {
                        has_tools = true;
                        if *done {
                            all_ok &= *ok;
                            accumulate_tool(&mut tools, name, args);
                        }
                    }
                    _ => {}
                }
            }
            ActivityRole::Absorbed => {
                if let DisplayEntry::Assistant(text) = entry.display()
                    && text.trim().is_empty()
                {
                    absorbed_assistants += 1;
                }
            }
            ActivityRole::Breaker => {}
        }
    }

    let tools = tools
        .into_iter()
        .map(|accumulator| accumulator.finish())
        .collect();
    ActivitySection {
        head,
        end,
        members,
        absorbed_assistants,
        has_tools,
        summary: ActivitySummary {
            thought_ms,
            has_settled_thoughts,
            tools,
            all_ok,
        },
    }
}

struct ToolAccumulator {
    name: String,
    distinct: bool,
    paths: BTreeSet<String>,
    calls_without_path: usize,
    calls: usize,
}

fn accumulate_tool(tools: &mut Vec<ToolAccumulator>, name: &str, args: &str) {
    let index = match tools.iter().position(|tool| tool.name == name) {
        Some(index) => index,
        None => {
            tools.push(ToolAccumulator {
                name: name.to_string(),
                distinct: is_file_tool(name),
                paths: BTreeSet::new(),
                calls_without_path: 0,
                calls: 0,
            });
            tools.len() - 1
        }
    };
    let entry = &mut tools[index];
    entry.calls += 1;
    if entry.distinct {
        match file_path_arg(name, args) {
            Some(path) => {
                entry.paths.insert(path);
            }
            None => entry.calls_without_path += 1,
        }
    }
}

impl ToolAccumulator {
    fn finish(self) -> ActivityToolCount {
        let count = if self.distinct {
            self.paths.len() + self.calls_without_path
        } else {
            self.calls
        };
        ActivityToolCount {
            name: self.name,
            count,
            distinct_paths: self.distinct,
        }
    }
}

/// The built-in file tools whose summary counts distinct paths.
fn is_file_tool(name: &str) -> bool {
    matches!(name, "read" | "write")
}

/// The file path a built-in file tool's arguments name, if any.
fn file_path_arg(name: &str, args: &str) -> Option<String> {
    if !is_file_tool(name) {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(args).ok()?;
    FILE_PATH_KEYS.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(str::to_string)
    })
}

/// What one tool family is called in prose: `ran 2 commands` once settled (the
/// count text capitalises the past-tense segment), `running` while a call is in
/// flight, and the "for" in `searching for 2 patterns`. Unmapped tools have
/// none — their own name stands in for the verb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolAction {
    /// Past tense, for a settled call: `ran`, `read`.
    pub past: &'static str,
    /// Progressive form, for a call in flight: `running`, `reading`.
    pub progressive: &'static str,
    /// What one call works on, singular: `command`, `file`, `pattern`.
    pub noun: &'static str,
    /// Whether the noun takes "for": `searching for 2 patterns`.
    pub has_for: bool,
}

impl ToolAction {
    /// The noun for `count` calls: singular at one, plural beyond (`directory`
    /// → `directories`).
    pub fn noun_for(&self, count: usize) -> String {
        plural(self.noun, count)
    }
}

/// The words for one tool family, or `None` for a tool with no mapping (an MCP
/// tool, say). Covers every built-in tool and is shared by the collapsed
/// activity summary, the summary line's live tail and every row that names a
/// running tool, so a tool is called the same thing everywhere.
pub fn tool_action(name: &str) -> Option<ToolAction> {
    let action = |past, progressive, noun, has_for| {
        Some(ToolAction {
            past,
            progressive,
            noun,
            has_for,
        })
    };
    match name {
        "shell" => action("ran", "running", "command", false),
        "read" => action("read", "reading", "file", false),
        "write" => action("wrote", "writing", "file", false),
        "edit" => action("edited", "editing", "file", false),
        "replace" => action("replaced", "replacing", "file", false),
        // "loaded", not "used": `shell`'s own noun is also `command`, and the
        // verb is all that keeps "ran 2 commands" and this apart in one summary.
        "command" => action("loaded", "loading", "command", false),
        "skill" => action("loaded", "loading", "skill", false),
        "grep" | "find" => action("searched", "searching", "pattern", true),
        "ls" | "tree" => action("listed", "listing", "directory", false),
        "memory_view" => action("read", "reading", "memory", false),
        "memory_write" => action("created", "saving", "memory", false),
        "memory_edit" => action("updated", "editing", "memory", false),
        "memory_delete" => action("deleted", "deleting", "memory", false),
        "memory_search" => action("searched", "searching", "memory", false),
        "todo_list" => action("read", "reading", "todo list", false),
        "todo_create" => action("created", "creating", "todo item", false),
        "todo_update" => action("updated", "updating", "todo item", false),
        "goal_set" => action("set", "setting", "goal", false),
        "goal_show" => action("checked", "checking", "goal", false),
        "goal_pause" => action("paused", "pausing", "goal", false),
        "goal_resume" => action("resumed", "resuming", "goal", false),
        "goal_clear" => action("cleared", "clearing", "goal", false),
        "ask" => action("asked", "asking", "question", false),
        "agent" => action("delegated", "starting", "sub-agent", false),
        "agent_release" => action("released", "releasing", "sub-agent", false),
        "agent_cancel" => action("cancelled", "cancelling", "sub-agent", false),
        "agent_usage" => action("checked", "checking", "usage report", false),
        "agent_peer_access" => action("granted", "granting", "peer access", false),
        "session_list" => action("listed", "listing", "session", false),
        "session_message" => action("messaged", "messaging", "peer", false),
        "session_rename" => action("renamed", "renaming", "session", false),
        "fetch" => action("fetched", "fetching", "page", false),
        "search" => action("searched", "searching", "query", true),
        "models" => action("listed", "listing", "model", false),
        "rebirth" => action("restarted", "restarting", "session", false),
        "nurture_arm" => action("armed", "arming", "watch", false),
        "nurture_poll" => action("polled", "polling", "watch", false),
        "nurture_status" => action("checked", "checking", "watch", false),
        "nurture_ack" => action("acknowledged", "acknowledging", "watch event", false),
        _ => None,
    }
}

/// The noun pluralized for `n` (1 stays singular; `directory` → `directories`,
/// `watch` → `watches`; an uncountable noun ending in `s`, like `peer access`,
/// stays as written).
fn plural(noun: &str, n: usize) -> String {
    if n == 1 || noun.ends_with('s') {
        return noun.to_string();
    }
    if let Some(stem) = noun.strip_suffix('y') {
        return format!("{stem}ies");
    }
    if noun.ends_with("ch") || noun.ends_with("sh") || noun.ends_with('x') || noun.ends_with('z') {
        return format!("{noun}es");
    }
    format!("{noun}s")
}

/// `92_000` ms → `1m 32s`, `9_500` → `10s`, `7_200_000` → `2h` — the compound
/// form `hrdr_app::relative_time_since` uses, for how long a thought took.
pub fn human_duration(ms: u64) -> String {
    let secs = ms.div_ceil(1000);
    if secs < 60 {
        format!("{secs}s")
    } else {
        let (m, s) = (secs / 60, secs % 60);
        if m >= 60 {
            let (h, m) = (m / 60, m % 60);
            if m > 0 {
                format!("{h}h {m}m")
            } else {
                format!("{h}h")
            }
        } else if s > 0 {
            format!("{m}m {s}s")
        } else {
            format!("{m}m")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::Timestamp;

    fn at(kind: EntryKind) -> Entry {
        Entry::at(kind, Timestamp::UNIX_EPOCH)
    }

    fn thought(text: &str, took_ms: Option<u64>) -> Entry {
        at(EntryKind::Reasoning {
            text: text.to_string(),
            took_ms,
        })
    }

    fn streaming_thought(text: &str, first_at_ms: i64) -> Entry {
        let mut entry = thought(text, None);
        entry.first_at_ms = Some(first_at_ms);
        entry
    }

    fn tool(id: &str, name: &str, args: serde_json::Value, ok: bool, done: bool) -> Entry {
        at(EntryKind::Tool {
            id: id.to_string(),
            name: name.to_string(),
            args: args.to_string(),
            result: String::new(),
            ok,
            done,
        })
    }

    fn shell(id: &str, command: &str, ok: bool, done: bool) -> Entry {
        tool(
            id,
            "shell",
            serde_json::json!({ "command": command }),
            ok,
            done,
        )
    }

    fn read(id: &str, path: &str) -> Entry {
        tool(id, "read", serde_json::json!({ "path": path }), true, true)
    }

    fn write(id: &str, path: &str) -> Entry {
        tool(
            id,
            "write",
            serde_json::json!({ "path": path, "content": "x" }),
            true,
            true,
        )
    }

    #[test]
    fn a_single_thought_is_one_section() {
        let transcript = vec![
            Entry::user("hi"),
            thought("hmm", Some(1_500)),
            Entry::assistant("done"),
        ];
        let sections = activity_sections(&transcript);
        assert_eq!(sections.len(), 1);
        let section = &sections[0];
        assert_eq!(section.head, 1);
        assert_eq!(section.end, 2);
        assert_eq!(section.members, vec![1]);
        assert_eq!(section.summary.thought_ms, Some(1_500));
        assert_eq!(section.summary.mark(), ActivityMark::Ok);
        assert!(section.summary.all_ok);
        assert_eq!(section.text(), "Thought for 2s");
    }

    #[test]
    fn consecutive_thoughts_aggregate_thinking_time() {
        let transcript = vec![
            Entry::user("hi"),
            thought("first", Some(1_000)),
            thought("second", Some(2_600)),
            Entry::assistant("done"),
        ];
        let section = &activity_sections(&transcript)[0];
        assert_eq!(section.members, vec![1, 2]);
        assert_eq!(section.summary.thought_ms, Some(3_600));
        assert_eq!(section.text(), "Thought for 4s");
    }

    #[test]
    fn a_single_tool_and_multiple_tools_summarize_counts() {
        let single = activity_sections(&[shell("a", "ls", true, true)]);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].text(), "Ran 1 command");

        let many = activity_sections(&[
            shell("a", "ls", true, true),
            read("b", "src/a.rs"),
            read("c", "src/a.rs"),
            read("d", "src/b.rs"),
        ]);
        let section = &many[0];
        assert_eq!(section.members, vec![0, 1, 2, 3]);
        assert_eq!(
            section.summary.tools,
            vec![
                ActivityToolCount {
                    name: "shell".into(),
                    count: 1,
                    distinct_paths: false,
                },
                ActivityToolCount {
                    name: "read".into(),
                    count: 2,
                    distinct_paths: true,
                },
            ]
        );
        assert_eq!(section.text(), "Ran 1 command · Read 2 files");
    }

    #[test]
    fn file_tools_count_distinct_paths_and_other_tools_count_calls() {
        let transcript = vec![
            read("r1", "a.rs"),
            read("r2", "a.rs"),
            tool(
                "r3",
                "read",
                serde_json::json!({ "file_path": "b.rs" }),
                true,
                true,
            ),
            write("w1", "a.rs"),
            write("w2", "a.rs"),
            shell("s1", "echo 1", true, true),
            shell("s2", "echo 1", true, true),
            tool(
                "g1",
                "grep",
                serde_json::json!({ "pattern": "x" }),
                true,
                true,
            ),
            tool(
                "f1",
                "find",
                serde_json::json!({ "pattern": "x" }),
                true,
                true,
            ),
            tool("l1", "ls", serde_json::json!({}), true, true),
            tool("t1", "tree", serde_json::json!({}), true, true),
            tool(
                "m1",
                "mcp__files__stat",
                serde_json::json!({ "path": "a.rs" }),
                true,
                true,
            ),
            tool(
                "m2",
                "mcp__files__stat",
                serde_json::json!({ "path": "b.rs" }),
                true,
                true,
            ),
        ];
        let section = &activity_sections(&transcript)[0];
        assert_eq!(
            section
                .summary
                .tools
                .iter()
                .find(|t| t.name == "read")
                .unwrap()
                .count,
            2
        );
        assert_eq!(
            section
                .summary
                .tools
                .iter()
                .find(|t| t.name == "write")
                .unwrap()
                .count,
            1
        );
        assert_eq!(
            section
                .summary
                .tools
                .iter()
                .find(|t| t.name == "shell")
                .unwrap()
                .count,
            2
        );
        assert_eq!(
            section
                .summary
                .tools
                .iter()
                .find(|t| t.name == "grep")
                .unwrap()
                .count,
            1
        );
        assert_eq!(
            section
                .summary
                .tools
                .iter()
                .find(|t| t.name == "ls")
                .unwrap()
                .count,
            1
        );
        assert_eq!(
            section
                .summary
                .tools
                .iter()
                .find(|t| t.name == "mcp__files__stat")
                .unwrap()
                .count,
            2,
            "MCP tools count calls, not paths"
        );
        assert_eq!(
            section.text(),
            "Read 2 files · Wrote 1 file · Ran 2 commands · Searched for 1 pattern · Searched for 1 pattern · Listed 1 directory · Listed 1 directory · mcp__files__stat 2"
        );
    }

    #[test]
    fn malformed_or_pathless_file_tool_args_fall_back_to_call_counts() {
        let transcript = vec![
            tool("r1", "read", serde_json::json!({}), true, true),
            tool(
                "r2",
                "read",
                serde_json::json!({ "path": "a.rs" }),
                true,
                true,
            ),
            tool(
                "r3",
                "read",
                serde_json::json!({ "path": "   " }),
                true,
                true,
            ),
            at(EntryKind::Tool {
                id: "r4".into(),
                name: "read".into(),
                args: "not json".into(),
                result: String::new(),
                ok: true,
                done: true,
            }),
        ];
        let section = &activity_sections(&transcript)[0];
        assert_eq!(
            section.summary.tools[0].count, 4,
            "one path plus three pathless calls"
        );
        assert!(section.summary.tools[0].distinct_paths);
    }

    #[test]
    fn interleaved_thoughts_and_tools_form_one_section_in_original_order() {
        let transcript = vec![
            Entry::user("go"),
            thought("plan", Some(1_000)),
            shell("s1", "ls", true, true),
            Entry::assistant(""),
            thought("more", Some(2_000)),
            read("r1", "a.rs"),
            shell("s2", "pwd", true, true),
            Entry::assistant("done"),
        ];
        let sections = activity_sections(&transcript);
        assert_eq!(sections.len(), 1);
        let section = &sections[0];
        assert_eq!(section.head, 1);
        assert_eq!(section.end, 7);
        assert_eq!(section.members, vec![1, 2, 4, 5, 6]);
        assert_eq!(section.absorbed_assistants, 1);
        assert_eq!(section.summary.thought_ms, Some(3_000));
        assert_eq!(
            section.text(),
            "Thought for 3s · Ran 2 commands · Read 1 file"
        );
    }

    #[test]
    fn edit_and_replace_break_sections_and_never_become_members() {
        let transcript = vec![
            shell("s1", "ls", true, true),
            thought("before edit", Some(100)),
            tool(
                "e1",
                "edit",
                serde_json::json!({ "path": "a.rs" }),
                true,
                true,
            ),
            tool(
                "r1",
                "replace",
                serde_json::json!({ "pattern": "a", "replace": "b" }),
                true,
                true,
            ),
            shell("s2", "pwd", true, true),
        ];
        let sections = activity_sections(&transcript);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].head, 0);
        assert_eq!(sections[0].end, 2, "thought joins the preceding run");
        assert_eq!(sections[0].members, vec![0, 1]);
        assert_eq!(sections[1].head, 4);
        assert_eq!(sections[1].members, vec![4]);
        assert_eq!(
            activity_section_head(&transcript, 2),
            None,
            "edit has no section"
        );
        assert_eq!(
            activity_section_head(&transcript, 3),
            None,
            "replace has no section"
        );
        assert_eq!(activity_section_at(&transcript, 2), None);
    }

    #[test]
    fn chat_outputs_and_chrome_break_sections() {
        let breakers: Vec<Entry> = vec![
            Entry::user("prompt"),
            Entry::assistant("reply"),
            Entry::system("note"),
            Entry::notice("resume"),
            Entry::stats("1.2s"),
            Entry::diff("+a"),
            Entry::header(),
        ];
        for breaker in breakers {
            let transcript = vec![
                shell("s1", "ls", true, true),
                breaker.clone(),
                shell("s2", "pwd", true, true),
            ];
            let sections = activity_sections(&transcript);
            assert_eq!(
                sections.len(),
                2,
                "{:?} did not break the section",
                breaker.kind
            );
            assert_eq!(sections[0].members, vec![0]);
            assert_eq!(sections[1].members, vec![2]);
        }
    }

    #[test]
    fn absorbed_empty_entries_do_not_split_a_section() {
        let wrapper_only = "<session_lists>\n</session_lists>";
        let transcript = vec![
            shell("s1", "ls", true, true),
            Entry::assistant(""),
            Entry::assistant("   \n"),
            thought("", None),
            thought("  \n", None),
            Entry::assistant(wrapper_only),
            thought(wrapper_only, None),
            read("r1", "a.rs"),
            Entry::assistant(""),
            shell("s2", "pwd", true, true),
        ];
        let sections = activity_sections(&transcript);
        assert_eq!(sections.len(), 1);
        let section = &sections[0];
        assert_eq!(section.head, 0);
        assert_eq!(section.end, 10);
        assert_eq!(section.members, vec![0, 7, 9]);
        assert_eq!(section.absorbed_assistants, 4);
        assert_eq!(section.text(), "Ran 2 commands · Read 1 file");
    }

    #[test]
    fn leading_absorbed_entries_belong_to_no_section() {
        let transcript = vec![
            Entry::assistant(""),
            shell("s1", "ls", true, true),
            Entry::reasoning("  "),
            shell("s2", "pwd", true, true),
        ];
        let sections = activity_sections(&transcript);
        assert_eq!(sections.len(), 1);
        let section = &sections[0];
        assert_eq!(section.head, 1);
        assert_eq!(section.members, vec![1, 3]);
        assert_eq!(section.absorbed_assistants, 0);
        assert_eq!(activity_section_at(&transcript, 0), None);
        assert_eq!(activity_section_at(&transcript, 2), Some(section.clone()));
    }

    #[test]
    fn a_streaming_thought_reports_nothing_until_it_settles() {
        let mut transcript = vec![streaming_thought("thinking", 1_000)];
        let section = &activity_sections(&transcript)[0];
        assert_eq!(section.summary.thought_ms, None);
        assert!(!section.summary.has_settled_thoughts);
        assert_eq!(
            section.text(),
            "",
            "nothing has settled, so the summary is empty"
        );
        assert_eq!(section.summary.mark(), ActivityMark::NothingSettled);

        // Settled: the thought's own duration is the summary.
        if let EntryKind::Reasoning { took_ms, .. } = &mut transcript[0].kind {
            *took_ms = Some(1_500);
        }
        let section = &activity_sections(&transcript)[0];
        assert!(section.summary.has_settled_thoughts);
        assert_eq!(section.summary.thought_ms, Some(1_500));
        assert_eq!(section.text(), "Thought for 2s");
        assert_eq!(section.summary.mark(), ActivityMark::Ok);
    }

    #[test]
    fn a_streaming_thought_adds_no_live_time_to_the_settled_total() {
        let transcript = vec![
            thought("first", Some(1_000)),
            streaming_thought("second", 5_000),
        ];
        let section = &activity_sections(&transcript)[0];
        assert_eq!(section.summary.thought_ms, Some(1_000));
        assert_eq!(
            section.text(),
            "Thought for 1s",
            "the open thought's live elapsed never enters the summary"
        );
        assert_eq!(section.summary.mark(), ActivityMark::Ok);
    }

    #[test]
    fn a_settled_thought_without_a_duration_still_counts_as_settled() {
        let transcript = vec![
            Entry::user("go"),
            thought("legacy thought", None),
            shell("s1", "ls", true, true),
            Entry::assistant("done"),
        ];
        let section = &activity_sections(&transcript)[0];
        assert!(
            section.summary.has_settled_thoughts,
            "a mid-section thought is settled, not still streaming"
        );
        assert_eq!(section.summary.thought_ms, None);
        assert_eq!(section.text(), "Thought · Ran 1 command");
        assert_eq!(section.summary.mark(), ActivityMark::Ok);
    }

    #[test]
    fn a_settled_legacy_thought_only_section_renders_thought() {
        let thought_only = vec![thought("legacy thought", None), Entry::assistant("reply")];
        let section = &activity_sections(&thought_only)[0];
        assert!(section.summary.has_settled_thoughts);
        assert_eq!(section.text(), "Thought");
        assert_eq!(section.summary.mark(), ActivityMark::Ok);
    }

    #[test]
    fn an_unsettled_running_tool_is_not_counted_and_not_failed() {
        let transcript = vec![Entry::tool_running("a", "shell", r#"{"command":"ls"}"#)];
        let section = &activity_sections(&transcript)[0];
        assert!(
            section.summary.tools.is_empty(),
            "a call in flight is not counted yet"
        );
        assert!(
            section.summary.all_ok,
            "a running call's default ok: false is not a failure"
        );
        assert_eq!(section.text(), "");
        assert_eq!(section.summary.mark(), ActivityMark::NothingSettled);
    }

    #[test]
    fn a_settled_failure_still_fails_a_section_with_a_running_call() {
        let transcript = vec![
            Entry::tool_running("a", "shell", r#"{"command":"ls"}"#),
            shell("b", "false", false, true),
        ];
        let section = &activity_sections(&transcript)[0];
        assert!(!section.summary.all_ok);
        assert_eq!(
            section.text(),
            "Ran 1 command",
            "only the settled call is counted"
        );
        assert_eq!(section.summary.mark(), ActivityMark::Failed);
    }

    #[test]
    fn only_settled_members_are_counted_while_a_call_still_runs() {
        let mut transcript = vec![shell("a", "ls", true, false), read("b", "a.rs")];
        let section = &activity_sections(&transcript)[0];
        assert!(section.summary.all_ok, "a running call is not failed yet");
        assert_eq!(
            section.text(),
            "Read 1 file",
            "the call in flight is left out of the summary"
        );
        assert_eq!(section.summary.mark(), ActivityMark::Ok, "the read settled");

        if let EntryKind::Tool { done, .. } = &mut transcript[0].kind {
            *done = true;
        }
        let section = &activity_sections(&transcript)[0];
        assert_eq!(section.text(), "Ran 1 command · Read 1 file");

        if let EntryKind::Tool { ok, .. } = &mut transcript[0].kind {
            *ok = false;
        }
        let section = &activity_sections(&transcript)[0];
        assert!(!section.summary.all_ok);
        assert_eq!(section.summary.mark(), ActivityMark::Failed);
    }

    /// Nothing has finished yet, so the summary line reports nothing at all —
    /// whichever kind of member is still in flight.
    #[test]
    fn nothing_settled_yet_reports_no_summary_for_any_member_kind() {
        let transcript = vec![
            Entry::tool_running("a", "shell", r#"{"command":"ls"}"#),
            streaming_thought("thinking", 10),
        ];
        let section = &activity_sections(&transcript)[0];
        assert!(section.summary.all_ok, "nothing settled, so nothing failed");
        assert_eq!(section.summary.mark(), ActivityMark::NothingSettled);
        assert_eq!(section.text(), "");
        assert!(section.sections().is_empty());
    }

    /// A section with settled work and a call still running counts only what
    /// finished, in the past tense, and ticks nothing on the wall clock.
    #[test]
    fn settled_work_is_counted_in_the_past_tense_while_a_call_still_runs() {
        let transcript = vec![
            thought("first", Some(1_200)),
            shell("a", "ls", true, true),
            read("b", "a.rs"),
            Entry::tool_running("c", "grep", r#"{"pattern":"x"}"#),
        ];
        let section = &activity_sections(&transcript)[0];
        assert_eq!(
            section.text(),
            "Thought for 2s · Ran 1 command · Read 1 file",
            "the grep in flight is left out and nothing reads as progressive"
        );
        assert!(
            !section.text().contains("searching"),
            "no progressive verb for the running call"
        );
        assert_eq!(section.summary.mark(), ActivityMark::Ok);
    }

    #[test]
    fn section_head_resolves_any_member_including_across_absorbed_entries() {
        let transcript = vec![
            Entry::assistant("break"),
            thought("first", Some(1)),
            Entry::assistant(""),
            shell("s1", "ls", true, true),
            read("r1", "a.rs"),
            Entry::assistant("break"),
        ];
        assert_eq!(activity_section_head(&transcript, 1), Some(1));
        assert_eq!(activity_section_head(&transcript, 3), Some(1));
        assert_eq!(activity_section_head(&transcript, 4), Some(1));
        assert_eq!(activity_section_head(&transcript, 0), None);
        assert_eq!(activity_section_head(&transcript, 2), None);
        assert_eq!(activity_section_head(&transcript, 5), None);
        assert_eq!(activity_section_head(&transcript, 99), None);
        assert_eq!(activity_section_at(&transcript, 3).unwrap().head, 1);
    }

    #[test]
    fn section_state_transitions_through_the_three_states() {
        // Folded → listed → a member body open, and back.
        let collapsed = ActivitySectionState::of(false, false);
        assert_eq!(collapsed, ActivitySectionState::Collapsed);
        assert!(!collapsed.is_listed());
        assert!(!collapsed.has_open_member());

        let listed = collapsed.summary_toggled();
        assert_eq!(listed, ActivitySectionState::Listed);
        assert!(listed.is_listed(), "the list is shown");
        assert!(!listed.has_open_member(), "no body open yet");

        let open = listed.member_toggled(true);
        assert_eq!(open, ActivitySectionState::MemberOpen);
        assert!(open.is_listed(), "an open body keeps its list");
        assert!(open.has_open_member());

        // Closing the last open body returns to the bare list, not folded.
        assert_eq!(open.member_toggled(false), ActivitySectionState::Listed);

        // Toggling the summary folds any listed state, open bodies and all.
        assert_eq!(listed.summary_toggled(), ActivitySectionState::Collapsed);
        assert_eq!(open.summary_toggled(), ActivitySectionState::Collapsed);

        // A collapsed section never shows a member body.
        assert_eq!(
            collapsed.member_toggled(true),
            ActivitySectionState::Collapsed
        );
        assert_eq!(
            ActivitySectionState::of(false, true),
            ActivitySectionState::Collapsed,
            "an open body cannot outlive the list it sits under"
        );
        assert_eq!(
            ActivitySectionState::of(true, true),
            ActivitySectionState::MemberOpen
        );
    }

    #[test]
    fn section_state_serializes_snake_case() {
        for (state, name) in [
            (ActivitySectionState::Collapsed, "\"collapsed\""),
            (ActivitySectionState::Listed, "\"listed\""),
            (ActivitySectionState::MemberOpen, "\"member_open\""),
        ] {
            let json = serde_json::to_string(&state).unwrap();
            assert_eq!(json, name);
            let parsed: ActivitySectionState = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, state);
        }
    }

    #[test]
    fn sections_serialize_round_trip() {
        let transcript = vec![
            thought("thinking", Some(1_200)),
            shell("s1", "ls", true, true),
            read("r1", "a.rs"),
            read("r2", "a.rs"),
            read("r3", "b.rs"),
        ];
        let section = activity_sections(&transcript).remove(0);
        let json = serde_json::to_string(&section).unwrap();
        let parsed: ActivitySection = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, section);
        assert!(json.contains(r#""thought_ms":1200"#), "{json}");
        assert!(json.contains(r#""distinct_paths":true"#), "{json}");
        assert!(json.contains(r#""members":[0,1,2,3,4]"#), "{json}");
    }

    /// The delta's patched result must equal a full recompute: unchanged prefix,
    /// replaced tail. Returns the delta so the caller can assert how little it
    /// carried.
    fn patched(
        transcript: &[Entry],
        previous: &[ActivitySection],
        earliest_dirty: usize,
    ) -> ActivitySectionDelta {
        let delta = activity_sections_delta(transcript, previous, earliest_dirty);
        let full = activity_sections(transcript);
        assert!(
            delta.from <= full.len(),
            "delta.from {} is past the {} recomputed sections",
            delta.from,
            full.len()
        );
        assert_eq!(
            &full[..delta.from],
            &previous[..delta.from],
            "sections before the delta must be unchanged"
        );
        assert_eq!(
            &full[delta.from..],
            delta.sections.as_slice(),
            "the patched tail must equal a full recompute"
        );
        delta
    }

    /// Apply a delta the way a cached-sections consumer does.
    fn patch_sections(
        previous: &[ActivitySection],
        delta: ActivitySectionDelta,
    ) -> Vec<ActivitySection> {
        let mut patched = previous[..delta.from].to_vec();
        patched.extend(delta.sections);
        patched
    }

    #[test]
    fn a_change_in_the_last_section_resends_only_that_section() {
        let mut transcript = vec![
            shell("s1", "ls", true, true),
            Entry::assistant("done"),
            tool(
                "r1",
                "read",
                serde_json::json!({ "path": "a.rs" }),
                true,
                false,
            ),
        ];
        let previous = activity_sections(&transcript);
        assert_eq!(previous.len(), 2, "two sections before the change");

        if let EntryKind::Tool { done, .. } = &mut transcript[2].kind {
            *done = true;
        }
        let delta = patched(&transcript, &previous, 2);
        assert_eq!(delta.from, 1, "the first section is left out");
        assert_eq!(
            delta.sections.len(),
            1,
            "only the changed tail section is sent"
        );
        assert_eq!(delta.sections[0].head, 2);
        assert_eq!(
            delta.sections[0].summary.text(),
            "Read 1 file",
            "the settled call is now in the summary"
        );
    }

    #[test]
    fn a_change_in_an_early_section_resends_it_and_the_sections_after_it() {
        let mut transcript = vec![
            tool(
                "s1",
                "shell",
                serde_json::json!({ "command": "ls" }),
                true,
                false,
            ),
            Entry::assistant("done"),
            read("r1", "a.rs"),
        ];
        let previous = activity_sections(&transcript);
        assert_eq!(previous.len(), 2);

        if let EntryKind::Tool { done, .. } = &mut transcript[0].kind {
            *done = true;
        }
        let delta = patched(&transcript, &previous, 0);
        assert_eq!(delta.from, 0, "the changed section heads the sent tail");
        assert_eq!(delta.sections.len(), 2, "the section after it comes too");
        assert_eq!(
            delta.sections.iter().map(|s| s.head).collect::<Vec<_>>(),
            vec![0, 2]
        );
    }

    #[test]
    fn a_member_pushed_after_a_breaker_sends_only_the_new_section() {
        let mut transcript = vec![shell("s1", "ls", true, true), Entry::assistant("done")];
        let previous = activity_sections(&transcript);
        assert_eq!(previous.len(), 1);
        assert_eq!(previous[0].end, 1, "the breaker ends the section");

        transcript.push(read("r1", "a.rs"));
        let delta = patched(&transcript, &previous, 2);
        assert_eq!(
            delta.from,
            previous.len(),
            "no cached section changed: the new one starts at the cache's end"
        );
        assert_eq!(delta.sections.len(), 1);
        assert_eq!(delta.sections[0].head, 2);
        assert_eq!(
            patch_sections(&previous, delta),
            activity_sections(&transcript)
        );
    }

    #[test]
    fn a_thought_that_stops_being_the_tail_is_resent_with_its_section() {
        // An unstamped open thought reports no change of its own when the next
        // entry lands, yet its section's summary flips because it is no longer
        // the transcript tail and so counts as settled.
        let mut transcript = vec![Entry::reasoning("legacy")];
        let previous = activity_sections(&transcript);
        assert!(
            !previous[0].summary.has_settled_thoughts,
            "it is the open tail, so it has not settled"
        );
        assert_eq!(previous[0].end, 1);

        transcript.push(shell("s1", "ls", true, true));
        let delta = patched(&transcript, &previous, 1);
        assert_eq!(delta.from, 0);
        assert_eq!(delta.sections.len(), 1);
        assert!(
            delta.sections[0].summary.has_settled_thoughts,
            "the thought is no longer the tail, so it stopped streaming"
        );
        assert_eq!(delta.sections[0].summary.text(), "Thought · Ran 1 command");
        assert_eq!(delta.sections[0].members, vec![0, 1]);
    }

    #[test]
    fn the_section_delta_matches_a_full_recompute_for_every_change_kind() {
        let mut transcript = vec![
            Entry::assistant("intro"),
            streaming_thought("think", 5),
            shell("s1", "ls", true, true),
            Entry::assistant("middle"),
            read("r1", "a.rs"),
        ];
        let mut previous = activity_sections(&transcript);
        assert_eq!(previous.len(), 2, "two sections before any change");

        let step = |dirty: usize, transcript: &[Entry], previous: &mut Vec<ActivitySection>| {
            let delta = patched(transcript, previous, dirty);
            *previous = patch_sections(previous, delta);
        };

        // A breaker appended at the tail extends nothing and changes nothing.
        transcript.push(Entry::assistant("end"));
        step(5, &transcript, &mut previous);
        assert_eq!(previous.len(), 2);

        // Growing a thought's text inside the first section.
        if let EntryKind::Reasoning { text, .. } = &mut transcript[1].kind {
            text.push_str(" more");
        }
        step(1, &transcript, &mut previous);
        assert_eq!(previous.len(), 2);

        // Settling that thought.
        if let EntryKind::Reasoning { took_ms, .. } = &mut transcript[1].kind {
            *took_ms = Some(100);
        }
        step(1, &transcript, &mut previous);
        assert_eq!(previous[0].summary.thought_ms, Some(100));

        // Emptying the middle breaker merges the two sections into one.
        transcript[3] = Entry::assistant("");
        step(3, &transcript, &mut previous);
        assert_eq!(previous.len(), 1);
        assert_eq!(previous[0].members, vec![1, 2, 4]);

        // Restoring the breaker splits them apart again.
        transcript[3] = Entry::assistant("middle");
        step(3, &transcript, &mut previous);
        assert_eq!(previous.len(), 2);

        // A new member after the final breaker adds a third section without
        // resending the two before it.
        transcript.push(read("r2", "b.rs"));
        let before = previous.clone();
        let delta = patched(&transcript, &before, 6);
        assert_eq!(delta.from, 2, "both earlier sections stay cached");
        assert_eq!(delta.sections.len(), 1);
        previous = patch_sections(&before, delta);
        assert_eq!(previous.len(), 3);
    }

    #[test]
    fn human_duration_formats_compound_units() {
        assert_eq!(human_duration(0), "0s");
        assert_eq!(human_duration(500), "1s");
        assert_eq!(human_duration(9_000), "9s");
        assert_eq!(human_duration(9_500), "10s");
        assert_eq!(human_duration(60_000), "1m");
        assert_eq!(human_duration(92_000), "1m 32s");
        assert_eq!(human_duration(3_600_000), "1h");
        assert_eq!(human_duration(5_520_000), "1h 32m");
    }

    /// `edit` and `replace` never join a section summary, but the shared table
    /// still names them: a row that has to name a running call reads
    /// `editing a file`, not the tool's bare name. A tool outside the table has
    /// no words of its own.
    #[test]
    fn the_verb_table_names_the_editing_tools_too() {
        let edit = tool_action("edit").expect("edit is mapped");
        assert_eq!(edit.past, "edited");
        assert_eq!(edit.progressive, "editing");
        assert_eq!(edit.noun_for(1), "file");
        assert_eq!(edit.noun_for(2), "files");
        assert!(!edit.has_for);
        assert_eq!(
            tool_action("replace").map(|action| action.progressive),
            Some("replacing")
        );
        assert_eq!(tool_action("task"), None);
    }

    /// One tool family's settled count text at 1 and at 2 calls.
    fn count_text(name: &str, count: usize) -> String {
        ActivityToolCount {
            name: name.to_string(),
            count,
            distinct_paths: false,
        }
        .text()
    }

    /// Every built-in tool reads as an English past-tense count, singular and
    /// plural — none falls back to `{name} {count}`. The list is the built-in
    /// tool registry plus the agent's own tools; an MCP or other unmapped tool
    /// keeps its own name.
    #[test]
    fn every_builtin_tool_reads_as_an_english_count() {
        // (tool name, one settled call, two settled calls).
        let builtins = [
            ("shell", "Ran 1 command", "Ran 2 commands"),
            ("read", "Read 1 file", "Read 2 files"),
            ("write", "Wrote 1 file", "Wrote 2 files"),
            ("edit", "Edited 1 file", "Edited 2 files"),
            ("replace", "Replaced 1 file", "Replaced 2 files"),
            ("command", "Loaded 1 command", "Loaded 2 commands"),
            ("skill", "Loaded 1 skill", "Loaded 2 skills"),
            ("grep", "Searched for 1 pattern", "Searched for 2 patterns"),
            ("find", "Searched for 1 pattern", "Searched for 2 patterns"),
            ("ls", "Listed 1 directory", "Listed 2 directories"),
            ("tree", "Listed 1 directory", "Listed 2 directories"),
            ("memory_view", "Read 1 memory", "Read 2 memories"),
            ("memory_write", "Created 1 memory", "Created 2 memories"),
            ("memory_edit", "Updated 1 memory", "Updated 2 memories"),
            ("memory_delete", "Deleted 1 memory", "Deleted 2 memories"),
            ("memory_search", "Searched 1 memory", "Searched 2 memories"),
            ("todo_list", "Read 1 todo list", "Read 2 todo lists"),
            ("todo_create", "Created 1 todo item", "Created 2 todo items"),
            ("todo_update", "Updated 1 todo item", "Updated 2 todo items"),
            ("goal_set", "Set 1 goal", "Set 2 goals"),
            ("goal_show", "Checked 1 goal", "Checked 2 goals"),
            ("goal_pause", "Paused 1 goal", "Paused 2 goals"),
            ("goal_resume", "Resumed 1 goal", "Resumed 2 goals"),
            ("goal_clear", "Cleared 1 goal", "Cleared 2 goals"),
            ("ask", "Asked 1 question", "Asked 2 questions"),
            ("agent", "Delegated 1 sub-agent", "Delegated 2 sub-agents"),
            (
                "agent_release",
                "Released 1 sub-agent",
                "Released 2 sub-agents",
            ),
            (
                "agent_cancel",
                "Cancelled 1 sub-agent",
                "Cancelled 2 sub-agents",
            ),
            (
                "agent_usage",
                "Checked 1 usage report",
                "Checked 2 usage reports",
            ),
            (
                "agent_peer_access",
                "Granted 1 peer access",
                "Granted 2 peer access",
            ),
            ("session_list", "Listed 1 session", "Listed 2 sessions"),
            ("session_message", "Messaged 1 peer", "Messaged 2 peers"),
            ("session_rename", "Renamed 1 session", "Renamed 2 sessions"),
            ("fetch", "Fetched 1 page", "Fetched 2 pages"),
            ("search", "Searched for 1 query", "Searched for 2 queries"),
            ("models", "Listed 1 model", "Listed 2 models"),
            ("rebirth", "Restarted 1 session", "Restarted 2 sessions"),
            ("nurture_arm", "Armed 1 watch", "Armed 2 watches"),
            ("nurture_poll", "Polled 1 watch", "Polled 2 watches"),
            ("nurture_status", "Checked 1 watch", "Checked 2 watches"),
            (
                "nurture_ack",
                "Acknowledged 1 watch event",
                "Acknowledged 2 watch events",
            ),
        ];
        for (name, one, two) in builtins {
            assert!(tool_action(name).is_some(), "{name} is mapped");
            assert_eq!(count_text(name, 1), one, "{name} at one call");
            assert_eq!(count_text(name, 2), two, "{name} at two calls");
        }
        assert_eq!(
            count_text("mcp__files__stat", 2),
            "mcp__files__stat 2",
            "an unmapped tool keeps its own name and count"
        );
    }

    /// The live phrase's words come from the same table: every mapped built-in
    /// has a progressive verb and a countable noun the turn status and the
    /// summary tail both read.
    #[test]
    fn the_verb_table_gives_every_live_phrase_its_words() {
        for name in [
            "memory_view",
            "memory_write",
            "memory_edit",
            "memory_delete",
            "memory_search",
            "todo_list",
            "todo_create",
            "todo_update",
            "goal_set",
            "goal_show",
            "goal_pause",
            "goal_resume",
            "goal_clear",
            "ask",
            "agent",
            "agent_release",
            "agent_cancel",
            "agent_usage",
            "agent_peer_access",
            "session_list",
            "session_message",
            "session_rename",
            "fetch",
            "search",
            "models",
            "rebirth",
            "nurture_arm",
            "nurture_poll",
            "nurture_status",
            "nurture_ack",
        ] {
            let action = tool_action(name).unwrap_or_else(|| panic!("{name} is mapped"));
            assert!(!action.progressive.is_empty(), "{name} progressive");
            assert!(!action.noun.is_empty(), "{name} noun");
        }
        let edit = tool_action("memory_edit").expect("memory_edit is mapped");
        assert_eq!(edit.past, "updated");
        assert_eq!(edit.progressive, "editing");
        assert_eq!(edit.noun_for(1), "memory");
        assert_eq!(edit.noun_for(2), "memories");
        let agent = tool_action("agent").expect("agent is mapped");
        assert_eq!(agent.past, "delegated");
        assert_eq!(agent.progressive, "starting");
        assert_eq!(agent.noun_for(2), "sub-agents");
    }

    /// Each summary segment is capitalised as its own statement, the thought
    /// first and the settled tool counts after it.
    #[test]
    fn each_summary_segment_is_capitalised_as_its_own_statement() {
        let transcript = vec![
            thought("plan", Some(1_000)),
            tool(
                "m1",
                "memory_write",
                serde_json::json!({ "content": "x" }),
                true,
                true,
            ),
            tool("m2", "memory_write", serde_json::json!({}), true, true),
            tool("m3", "memory_edit", serde_json::json!({}), true, true),
            shell("s1", "ls", true, true),
            read("r1", "a.rs"),
            tool(
                "mcp",
                "mcp__files__stat",
                serde_json::json!({ "path": "a.rs" }),
                true,
                true,
            ),
        ];
        let section = &activity_sections(&transcript)[0];
        assert_eq!(
            section.text(),
            "Thought for 1s · Created 2 memories · Updated 1 memory · Ran 1 command · Read 1 file · mcp__files__stat 1"
        );
    }
}
