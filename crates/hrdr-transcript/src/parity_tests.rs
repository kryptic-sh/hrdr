//! The golden parity fixtures for the shared transcript core.
//!
//! [`golden_parity.json`](golden_parity.json) holds canonical event logs and
//! durable record logs beside the view model the core builds from them: the
//! entries (with their stable `seq`/`first_at_ms` identity and thought
//! timings), the activity section boundaries, each section's summary counts and
//! the summary line it renders. The same file is folded here natively and by the
//! hub PWA's tests through the built WebAssembly module
//! (`crates/hrdr-agent/web/hub/tests/transcript-parity.test.js` and
//! `tests/e2e/transcript-parity.spec.js`), so a change to the core's structure,
//! grouping, timing or counts that reaches one frontend and not the other fails
//! CI. [docs/transcript-core.md](../../../docs/transcript-core.md) owns the
//! boundary this guards: the core is the only place transcript behaviour is
//! implemented, and every renderer paints what the core reports.

use jiff::Timestamp;
use serde::{
    Deserialize,
    Serialize,
};
use serde_json::Value;

use crate::{
    ActivitySection,
    Entry,
    Event,
    TranscriptCost,
    activity_sections,
    apply_event,
    fold_lines,
};

/// One golden case: a canonical event log (`events`, the live path) or a
/// durable record log (`records`, the restored path), never both, beside the
/// view the core must build from it.
#[derive(Deserialize)]
struct Case {
    name: String,
    #[serde(default)]
    events: Option<Vec<Event>>,
    #[serde(default)]
    records: Option<Vec<String>>,
    /// The time unstamped lines of a legacy `records` log fold with.
    #[serde(default)]
    fallback_time_ms: Option<i64>,
    expected: Option<Value>,
}

#[derive(Deserialize)]
struct Fixture {
    cases: Vec<Case>,
}

/// One activity section as the boundary carries it: the core's section plus the
/// summary line it renders (`ActivitySection::text`), which the WASM bridge adds
/// as `summary_text`.
#[derive(Serialize)]
struct SectionJson {
    #[serde(flatten)]
    section: ActivitySection,
    summary_text: String,
}

impl SectionJson {
    fn all(sections: &[ActivitySection]) -> Vec<Self> {
        sections
            .iter()
            .map(|section| Self {
                section: section.clone(),
                summary_text: section.text(),
            })
            .collect()
    }
}

fn cases() -> Vec<Case> {
    serde_json::from_str::<Fixture>(include_str!("golden_parity.json"))
        .expect("golden_parity.json is a valid fixture")
        .cases
}

/// The view the core builds for one case: its entries and activity sections,
/// plus — for a durable log — the fold's skipped-line count and session cost,
/// which only the record path reports.
fn view_of(case: &Case) -> Value {
    match (&case.events, &case.records) {
        (Some(events), None) => {
            let mut entries = Vec::new();
            for event in events {
                apply_event(&mut entries, event);
            }
            let sections = activity_sections(&entries);
            view(&entries, &sections, None)
        }
        (None, Some(records)) => {
            let fallback_time_ms = case
                .fallback_time_ms
                .expect("a record log carries the fallback time its unstamped lines fold with");
            let fallback = Timestamp::from_millisecond(fallback_time_ms)
                .expect("the fallback time is a representable timestamp");
            let (entries, skipped, cost) = fold_lines(records.iter().cloned(), fallback);
            let sections = activity_sections(&entries);
            view(&entries, &sections, Some((skipped, cost)))
        }
        _ => panic!(
            "case {} must hold exactly one of events or records",
            case.name
        ),
    }
}

fn view(
    entries: &[Entry],
    sections: &[ActivitySection],
    fold: Option<(usize, Option<TranscriptCost>)>,
) -> Value {
    let mut view = serde_json::json!({
        "entries": entries,
        "sections": SectionJson::all(sections),
    });
    if let Some((skipped, cost)) = fold {
        view["skipped"] = serde_json::json!(skipped);
        view["cost"] = serde_json::json!(cost);
    }
    view
}

/// The names of the cases the fixture must hold: each one pins a behaviour the
/// cross-UI parity guard exists for, so a case dropped from the file is caught
/// instead of leaving the gap unrecorded.
const GUARDED_CASES: [&str; 11] = [
    "a_thought_and_a_file_read_fold_into_one_section",
    "repeated_reads_count_distinct_paths_and_shell_counts_calls",
    "a_failed_tool_call_fails_the_section_summary",
    "a_running_tool_counts_for_nothing_until_it_ends",
    "edit_and_replace_break_a_section",
    "an_empty_assistant_turn_is_absorbed_into_the_section",
    "assistant_text_splits_activity_into_two_sections",
    "two_thoughts_sum_their_settled_durations",
    "a_streaming_tail_thought_is_not_settled_yet",
    "a_restored_log_without_stamps_reports_no_thought_timing",
    "a_restored_stamped_log_folds_like_the_live_path",
];

mod tests {
    use super::*;

    /// Every golden case folds to the view the fixture pins. The hub PWA's tests
    /// fold the same cases through the built WebAssembly module, so the entries,
    /// section boundaries, summaries, tool/file counts and timing lines cannot
    /// drift between the native core, the TUI that renders it and the browser
    /// core. A case without an expectation prints the view the core built for
    /// it, which is the `expected` block to pin.
    #[test]
    fn every_golden_case_folds_to_its_expected_view() {
        let cases = cases();
        assert!(!cases.is_empty(), "the fixture holds at least one case");
        for case in &cases {
            let actual = view_of(case);
            let Some(expected) = &case.expected else {
                panic!(
                    "case {} carries no expected view; the core builds {actual}",
                    case.name
                );
            };
            assert_eq!(
                &actual, expected,
                "case {} diverged from the golden view",
                case.name
            );
        }
    }

    /// A case is either a live event log or a restored record log: a case with
    /// both or neither would make which fold path it pins ambiguous.
    #[test]
    fn each_golden_case_names_exactly_one_log_shape() {
        for case in cases() {
            assert!(
                case.events.is_some() != case.records.is_some(),
                "case {} must hold exactly one of events or records",
                case.name
            );
        }
    }

    /// The fixture holds one case per guarded behaviour, and no case name twice,
    /// so a dropped or duplicated case is caught.
    #[test]
    fn the_fixture_holds_every_guarded_case_once() {
        let mut names: Vec<String> = cases().into_iter().map(|case| case.name).collect();
        names.sort();
        let mut guarded: Vec<String> = GUARDED_CASES.iter().map(|name| name.to_string()).collect();
        guarded.sort();
        assert_eq!(names, guarded, "the fixture's case names");
    }
}
