//! The turn status's phrases: what its row says, how it shortens, and the
//! present-tense words the summary line's live tail borrows from it.

use super::*;

use hrdr_transcript::{
    ActivitySection,
    capitalize_first,
    sanitize_display_label,
    tool_action,
};

/// The phrases the turn status row offers for the phase `pane` is in, from the
/// most descriptive to the barest. `working_line` takes the first that fits,
/// so the row loses its description before it loses what the turn is doing.
pub(super) fn working_phrases(
    app: &App,
    pane: &hrdr_agent::Pane,
    now: std::time::Instant,
) -> Vec<String> {
    // A wait the agent is sitting through is what the turn is doing: the row
    // counts the retry down instead of claiming to wait for the model.
    if let Some((line, wait)) = retry_phrases(pane, now) {
        return vec![line, wait];
    }
    let turn = &pane.turn;
    if turn.tools_running > 0 {
        let newest = running_tool(&pane.state().transcript);
        return tool_phrases(turn.tools_running, newest, app.unix_style_paths());
    }
    if !turn.round_has_streamed() {
        // The round in flight's own first token, not the turn's: after a tool
        // round the turn has streamed before, but this round has not yet.
        return vec![
            format!("waiting for {}…", pane.model()),
            "waiting…".to_string(),
        ];
    }
    if reasoning_open(&pane.state().transcript) {
        return vec!["thinking…".to_string()];
    }
    vec!["writing…".to_string()]
}

/// The retry `pane` is waiting out at `now`, as the line to show and the wait
/// alone for a row too narrow for the cause. `None` when the pane has no retry,
/// or when the announced wait has run out: the next attempt is on its way, so
/// the row goes back to saying what the turn is doing.
pub(super) fn retry_phrases(
    pane: &hrdr_agent::Pane,
    now: std::time::Instant,
) -> Option<(String, String)> {
    let wait = pane.retry.as_ref()?;
    let remaining = wait.remaining(now);
    (!remaining.is_zero()).then(|| {
        (
            wait.notice.countdown(remaining),
            wait.notice.wait_label(remaining),
        )
    })
}

/// The newest running tool call's name and arguments: the last still-open
/// `Tool` entry of the pane's own transcript, which is the call the transcript
/// is already rendering (folded behind its activity summary, so this row is
/// where it shows).
fn running_tool(transcript: &[Entry]) -> Option<(&str, &str)> {
    transcript.iter().rev().find_map(|entry| match &entry.kind {
        EntryKind::Tool {
            name,
            args,
            done: false,
            ..
        } => Some((name.as_str(), args.as_str())),
        _ => None,
    })
}

/// Whether a thought block is open at the tail of the transcript — the
/// reasoning stream. Only a thought can stay open, and any event that is not
/// `Reasoning` closes it ([`hrdr_transcript::finish_open_reasoning_at`]), so an
/// open one is the tail entry or there is none. A delta alone cannot say
/// whether the round is reasoning or writing; the transcript can.
fn reasoning_open(transcript: &[Entry]) -> bool {
    matches!(
        transcript.last().map(|entry| &entry.kind),
        Some(EntryKind::Reasoning { took_ms: None, .. })
    )
}

/// The running-tools phrases for `count` calls in flight: the newest call's
/// own words, the work alone, the count when several run, and the bare phase.
/// Two calls or more say how many, and name the newest when the transcript
/// holds the open call: `PaneSet::sync` reads the turn snapshot and the
/// transcript under separate locks, so a `ToolEnd` recorded between them
/// leaves the count against a closed entry for a frame and only the count and
/// the bare phase are offered.
fn tool_phrases(count: usize, newest: Option<(&str, &str)>, unix_style_paths: bool) -> Vec<String> {
    let mut phrases: Vec<String> = Vec::new();
    if let Some((name, args)) = newest {
        let words = tool_words(name, args, unix_style_paths);
        if count > 1 {
            push_phrase(
                &mut phrases,
                format!("running {count} tools: {}", words.detail),
            );
        } else {
            push_phrase(&mut phrases, words.phrase);
            push_phrase(&mut phrases, words.kind.unwrap_or_default());
        }
    }
    if count > 1 {
        push_phrase(&mut phrases, format!("running {count} tools"));
    }
    push_phrase(
        &mut phrases,
        if count > 1 {
            "running tools"
        } else {
            "running a tool"
        }
        .to_string(),
    );
    phrases
}

/// Add `phrase` unless it is empty or repeats the level before it: a shorter
/// level saying the same thing as the longer one is no level at all.
fn push_phrase(phrases: &mut Vec<String>, phrase: String) {
    if !phrase.is_empty() && phrases.last() != Some(&phrase) {
        phrases.push(phrase);
    }
}

/// The summary line's live tail for `section`: the newest member in flight —
/// a running tool's present-tense phrase ([`tool_words`], the same words the
/// turn status row offers) or `Thinking` for a thought still streaming at the
/// tail — capitalised and dressed as `▸ …`. Only the transcript's last section
/// can be updating: a section closed by a later breaker (a tool parked in the
/// background by Esc Esc is still `done: false`) renders its settled list, as
/// does a turn waiting on the model or writing text, which is the turn status
/// row's to say.
pub(super) fn section_live_phrase(
    transcript: &[Entry],
    section: &ActivitySection,
    unix_style_paths: bool,
) -> Option<String> {
    if section.end != transcript.len() {
        return None;
    }
    let open_tail = transcript.len().checked_sub(1);
    section.members.iter().rev().find_map(|&index| {
        let entry = transcript.get(index)?;
        let phrase = match &entry.kind {
            EntryKind::Tool {
                name,
                args,
                done: false,
                ..
            } => tool_words(name, args, unix_style_paths).phrase,
            // Only the open tail of the transcript is still streaming, the same
            // rule the section builder counts settled thoughts by.
            EntryKind::Reasoning { took_ms: None, .. } if open_tail == Some(index) => {
                "thinking".to_string()
            }
            _ => return None,
        };
        Some(format!("▸ {}…", capitalize_first(&phrase)))
    })
}

/// One running tool call's words, at the lengths the turn status row offers.
struct ToolWords {
    /// The call named at length: `running "run the session tests"`,
    /// `editing src/lib.rs`.
    phrase: String,
    /// The call named after the count's own `running N tools: ` — the
    /// description, the verb and its summary, or the tool's name when the call
    /// has no words of its own ([`tool_phrases`]).
    detail: String,
    /// The work alone — `running a command`, `editing a file` — or `None` for
    /// a tool the verb table does not name.
    kind: Option<String>,
}

/// The words for one running tool call, from the tool line's own summary
/// ([`hrdr_app::tool_display`] — the same headline a tool block wears) and the
/// shared verb table ([`hrdr_transcript::tool_action`], which the collapsed
/// activity summary also wears): a `shell` call's `description`, quoted so it
/// reads as a description and not as the command it runs; any other mapped
/// tool's summary behind its progressive verb; and a tool with no mapping
/// under its own name.
fn tool_words(name: &str, args: &str, unix_style_paths: bool) -> ToolWords {
    // One row's worth of a summary: the sanitizer keeps it to one line and a
    // capped length (what a display label gets), and `tool_display`'s own
    // doubled-space separators (`"  in "`, `"  (glob)"`, `"  (offset: …)"`)
    // read as a gap in prose.
    let summary =
        sanitize_display_label(&hrdr_app::tool_display(name, args, unix_style_paths).headline);
    let summary = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    let label = sanitize_display_label(name);
    let Some(action) = tool_action(name) else {
        let detail = if summary.is_empty() {
            label
        } else {
            format!("{label} {summary}")
        };
        return ToolWords {
            phrase: format!("running {detail}"),
            detail,
            kind: None,
        };
    };
    let kind = if action.has_for {
        format!("{} for a {}", action.progressive, action.noun)
    } else {
        format!("{} a {}", action.progressive, action.noun)
    };
    // A described `shell` call says what the command does in its own words,
    // which is the description the tool line shows on its header.
    if name == "shell" && !summary.is_empty() {
        let detail = format!("\"{summary}\"");
        return ToolWords {
            phrase: format!("{} {detail}", action.progressive),
            detail,
            kind: Some(kind),
        };
    }
    let phrase = if summary.is_empty() {
        kind.clone()
    } else if action.has_for {
        format!("{} for {summary}", action.progressive)
    } else {
        format!("{} {summary}", action.progressive)
    };
    // A call with no summary of its own is named by the tool where the count
    // leaves no room for the verb (`running 2 tools: shell`).
    let detail = if summary.is_empty() {
        label
    } else {
        phrase.clone()
    };
    ToolWords {
        detail,
        phrase,
        kind: Some(kind),
    }
}
