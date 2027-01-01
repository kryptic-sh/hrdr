use super::*;
use serde_json::{
    Value,
    json,
};

/// A fixed unix-millisecond time so every expectation is exact.
const T0: i64 = 1_700_000_000_000;

fn parse(json: &str) -> Value {
    serde_json::from_str(json).expect("bridge output is valid JSON")
}

fn event(seq: u64, at_ms: i64, body: Value) -> String {
    json!({ "seq": seq, "at_ms": at_ms, "body": body }).to_string()
}

fn apply(state: &mut TranscriptState, seq: u64, at_ms: i64, body: Value) -> Value {
    parse(
        &state
            .apply(&event(seq, at_ms, body))
            .expect("valid event applies"),
    )
}

#[test]
fn fold_projects_entries_sections_and_cost_over_the_json_boundary() {
    let jsonl = [
        format!(
            r#"{{"t":"start","model":"m","label":"main","prompt":"do it","seq":1,"at_ms":{T0}}}"#
        ),
        format!(r#"{{"t":"reasoning","text":"think","seq":2,"at_ms":{}}}"#, T0 + 100),
        format!(r#"{{"t":"reasoning","text":"ing","seq":3,"at_ms":{}}}"#, T0 + 200),
        format!(
            r#"{{"t":"tool_start","id":"c1","name":"shell","args":"{{\"command\":\"ls\"}}","seq":4,"at_ms":{}}}"#,
            T0 + 300
        ),
        format!(
            r#"{{"t":"tool_end","id":"c1","name":"shell","result":"ok","ok":true,"seq":5,"at_ms":{}}}"#,
            T0 + 400
        ),
        format!(r#"{{"t":"text","chunk":"done","seq":6,"at_ms":{}}}"#, T0 + 500),
        r#"{"t":"cost","cost_micro_usd":750000,"cost_partial":true}"#.to_string(),
    ]
    .join("\n");

    let mut state = TranscriptState::new();
    let view = parse(&state.fold(&jsonl, T0).expect("valid JSONL folds"));

    assert_eq!(view["skipped"], 0);
    assert_eq!(
        view["cost"],
        json!({ "cost_micro_usd": 750000, "cost_partial": true })
    );

    let entries = view["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 4);
    assert_eq!(
        entries[0],
        json!({
            "kind": "user",
            "data": "do it",
            "time": T0 / 1000,
            "seq": 1,
            "first_at_ms": T0,
        })
    );
    assert_eq!(
        entries[1],
        json!({
            "kind": "reasoning",
            "data": { "text": "thinking", "took_ms": 200 },
            "time": (T0 + 100) / 1000,
            "seq": 2,
            "first_at_ms": T0 + 100,
        })
    );
    assert_eq!(
        entries[2],
        json!({
            "kind": "tool",
            "data": {
                "id": "c1",
                "name": "shell",
                "args": r#"{"command":"ls"}"#,
                "result": "ok",
                "ok": true,
                "done": true,
            },
            "time": (T0 + 300) / 1000,
            "seq": 4,
            "first_at_ms": T0 + 300,
        })
    );
    assert_eq!(
        entries[3],
        json!({
            "kind": "assistant",
            "data": "done",
            "time": (T0 + 500) / 1000,
            "seq": 6,
            "first_at_ms": T0 + 500,
        })
    );

    let sections = view["sections"].as_array().expect("sections array");
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0]["head"], 1);
    assert_eq!(sections[0]["end"], 3);
    assert_eq!(sections[0]["members"], json!([1, 2]));
    assert_eq!(sections[0]["absorbed_assistants"], 0);
    assert_eq!(sections[0]["has_tools"], true);
    assert_eq!(
        sections[0]["summary"],
        json!({
            "thought_ms": 200,
            "has_thoughts": true,
            "thinking_running": false,
            "thinking_since_ms": null,
            "tools": [{ "name": "shell", "count": 1, "distinct_paths": false }],
            "tools_running": false,
            "running": false,
            "all_ok": true,
        })
    );
}

#[test]
fn fold_reports_skipped_lines_and_uses_the_injected_fallback_time_for_legacy_lines() {
    let fallback_ms = 1_500_000_000_000_i64;
    let jsonl = [
        r#"{"t":"text","chunk":"legacy"}"#,
        r#"{"t":"text","chunk":"torn""#,
    ]
    .join("\n");

    let mut state = TranscriptState::new();
    let view = parse(&state.fold(&jsonl, fallback_ms).expect("fold succeeds"));

    assert_eq!(view["skipped"], 1, "the torn line is reported, not hidden");
    let entries = view["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0],
        json!({
            "kind": "assistant",
            "data": "legacy",
            "time": fallback_ms / 1000,
        }),
        "a legacy line keeps no canonical stamp and takes the host's fallback time"
    );
    assert!(
        view["sections"]
            .as_array()
            .expect("sections array")
            .is_empty()
    );
    assert_eq!(view["cost"], Value::Null);
}

#[test]
fn an_empty_fold_yields_an_empty_view_and_bad_fallback_times_are_rejected() {
    let mut state = TranscriptState::new();
    let view = parse(&state.fold("", T0).expect("empty fold succeeds"));
    assert_eq!(
        view,
        json!({ "entries": [], "sections": [], "skipped": 0, "cost": null })
    );

    let before = state.view().expect("view serializes");
    let err = state
        .fold(r#"{"t":"text","chunk":"x"}"#, i64::MAX)
        .expect_err("an out-of-range fallback time is an error");
    assert!(matches!(err, BridgeError::FallbackTime(_)), "{err:?}");
    assert!(err.to_string().contains("fallback_time_ms"), "{err}");
    assert_eq!(
        state.view().expect("view serializes"),
        before,
        "a refused fold leaves the state untouched"
    );
}

#[test]
fn apply_returns_the_dirty_tail_patch_and_view_matches() {
    let mut state = TranscriptState::new();

    let patch = apply(&mut state, 1, T0, json!({ "text": "hello" }));
    assert_eq!(patch["earliest_dirty"], 0);
    assert_eq!(
        patch["entries"],
        json!([{
            "kind": "assistant",
            "data": "hello",
            "time": T0 / 1000,
            "seq": 1,
            "first_at_ms": T0,
        }])
    );
    assert!(patch["sections"].as_array().expect("sections").is_empty());

    let patch = apply(&mut state, 2, T0 + 50, json!({ "text": " world" }));
    assert_eq!(patch["earliest_dirty"], 0);
    assert_eq!(
        patch["entries"].as_array().expect("entries").len(),
        1,
        "the coalesced entry is the only tail entry"
    );
    assert_eq!(patch["entries"][0]["data"], "hello world");

    let patch = apply(
        &mut state,
        3,
        T0 + 100,
        json!({ "tool_start": { "id": "c1", "name": "shell", "args": r#"{"command":"ls"}"# } }),
    );
    assert_eq!(patch["earliest_dirty"], 1);
    assert_eq!(
        patch["entries"].as_array().expect("entries").len(),
        1,
        "the patch carries only entries from the earliest dirty index"
    );
    assert_eq!(patch["entries"][0]["kind"], "tool");
    assert_eq!(patch["sections"][0]["head"], 1);
    assert_eq!(patch["sections"][0]["members"], json!([1]));
    assert_eq!(patch["sections"][0]["summary"]["tools_running"], true);
    assert_eq!(patch["sections"][0]["summary"]["running"], true);

    let patch = apply(
        &mut state,
        4,
        T0 + 200,
        json!({ "tool_end": { "id": "c1", "name": "shell", "result": "ok", "ok": true } }),
    );
    assert_eq!(patch["earliest_dirty"], 1);
    assert_eq!(patch["entries"][0]["data"]["done"], true);
    assert_eq!(patch["entries"][0]["data"]["result"], "ok");
    assert_eq!(patch["sections"][0]["summary"]["tools_running"], false);
    assert_eq!(patch["sections"][0]["summary"]["all_ok"], true);

    let patch = apply(&mut state, 5, T0 + 300, json!({ "reasoning": "hmm" }));
    assert_eq!(patch["earliest_dirty"], 2);
    assert_eq!(
        patch["entries"].as_array().expect("entries").len(),
        1,
        "the reasoning entry is appended after the tool"
    );
    assert_eq!(patch["entries"][0]["data"]["text"], "hmm");
    assert_eq!(patch["sections"][0]["members"], json!([1, 2]));

    let patch = apply(&mut state, 6, T0 + 350, json!({ "text": "hi" }));
    assert_eq!(
        patch["earliest_dirty"], 2,
        "settling the thought precedes the appended reply"
    );
    let tail = patch["entries"].as_array().expect("entries");
    assert_eq!(tail.len(), 2);
    assert_eq!(
        tail[0]["data"],
        json!({ "text": "hmm", "took_ms": 50 }),
        "the closing event measures the thought's duration"
    );
    assert_eq!(tail[1]["data"], "hi");
    assert_eq!(
        patch["sections"][0]["summary"]["thought_ms"], 50,
        "the section summary reflects the settled thought"
    );

    let view = parse(&state.view().expect("view serializes"));
    assert_eq!(
        view["entries"].as_array().expect("entries").len(),
        4,
        "the view always carries the full state"
    );
    assert_eq!(view["skipped"], 0);
    assert_eq!(view["cost"], Value::Null);
}

#[test]
fn an_empty_delta_changes_nothing_and_reports_a_null_earliest_dirty() {
    let mut state = TranscriptState::new();
    let patch = apply(&mut state, 1, T0, json!({ "text": "" }));
    assert_eq!(patch["earliest_dirty"], Value::Null);
    assert_eq!(patch["entries"], json!([]));
    assert_eq!(
        state.view().expect("view"),
        r#"{"entries":[],"sections":[],"skipped":0,"cost":null}"#
    );

    apply(&mut state, 2, T0 + 10, json!({ "text": "kept" }));
    let patch = apply(&mut state, 3, T0 + 20, json!({ "text": "" }));
    assert_eq!(patch["earliest_dirty"], Value::Null);
    assert_eq!(patch["entries"], json!([]));
    assert_eq!(
        parse(&state.view().expect("view"))["entries"][0]["data"],
        "kept"
    );
}

#[test]
fn invalid_events_are_rejected_without_changing_state() {
    let mut state = TranscriptState::new();
    apply(&mut state, 1, T0, json!({ "text": "keep" }));
    let before = state.view().expect("view serializes");

    for bad in [
        "not json",
        "{}",
        r#"{"seq":1,"at_ms":1000,"body":{"unknown":"x"}}"#,
        r#"{"seq":"one","at_ms":1000,"body":{"text":"x"}}"#,
        r#"{"seq":1,"at_ms":1000,"body":{"text":5}}"#,
        r#"{"seq":1,"body":{"text":"missing at_ms"}}"#,
    ] {
        let err = state.apply(bad).expect_err("bad event JSON is an error");
        assert!(matches!(err, BridgeError::EventJson(_)), "{bad}: {err:?}");
        assert!(err.to_string().contains("invalid event JSON"), "{err}");
        assert!(std::error::Error::source(&err).is_some());
    }
    assert_eq!(
        state.view().expect("view serializes"),
        before,
        "a rejected event leaves the state untouched"
    );
}

#[test]
fn fallback_time_conversion_accepts_safe_integers_and_refuses_the_rest() {
    for (input, expected) in [
        (T0 as f64, T0),
        (0.0, 0),
        (-500.0, -500),
        (9_007_199_254_740_991.0, 9_007_199_254_740_991),
    ] {
        assert_eq!(fallback_ms_from_f64(input).expect("safe integer"), expected);
    }
    for bad in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        1.5,
        1e20,
        9_007_199_254_740_992.0,
    ] {
        let err = fallback_ms_from_f64(bad).expect_err("unsafe timestamp is refused");
        assert!(
            matches!(err, BridgeError::FallbackTime(_)),
            "{bad}: {err:?}"
        );
        assert!(err.to_string().contains("safe integer"), "{bad}: {err}");
    }
}

#[test]
fn sections_follow_the_core_grouping_rules_through_the_json_boundary() {
    let mut state = TranscriptState::new();
    apply(
        &mut state,
        1,
        T0,
        json!({ "tool_start": { "id": "s1", "name": "shell", "args": r#"{"command":"ls"}"# } }),
    );
    apply(
        &mut state,
        2,
        T0 + 10,
        json!({ "tool_start": { "id": "r1", "name": "read", "args": r#"{"path":"a.rs"}"# } }),
    );
    apply(
        &mut state,
        3,
        T0 + 20,
        json!({ "tool_start": { "id": "r2", "name": "read", "args": r#"{"path":"a.rs"}"# } }),
    );
    apply(
        &mut state,
        4,
        T0 + 30,
        json!({ "tool_start": { "id": "r3", "name": "read", "args": r#"{"path":"b.rs"}"# } }),
    );
    apply(
        &mut state,
        5,
        T0 + 40,
        json!({ "tool_start": { "id": "e1", "name": "edit", "args": r#"{"path":"a.rs"}"# } }),
    );
    apply(
        &mut state,
        6,
        T0 + 50,
        json!({ "tool_start": { "id": "s2", "name": "shell", "args": r#"{"command":"pwd"}"# } }),
    );

    let view = parse(&state.view().expect("view serializes"));
    let sections = view["sections"].as_array().expect("sections array");
    assert_eq!(sections.len(), 2);
    assert_eq!(sections[0]["head"], 0);
    assert_eq!(sections[0]["end"], 4);
    assert_eq!(sections[0]["members"], json!([0, 1, 2, 3]));
    assert_eq!(
        sections[0]["summary"]["tools"],
        json!([
            { "name": "shell", "count": 1, "distinct_paths": false },
            { "name": "read", "count": 2, "distinct_paths": true },
        ]),
        "file tools count distinct paths and other tools count calls"
    );
    assert_eq!(
        sections[1]["head"], 5,
        "edit breaks the section and renders in full"
    );
    assert_eq!(sections[1]["members"], json!([5]));
}

#[test]
fn out_of_range_times_fall_back_to_the_injected_time_and_keep_the_raw_stamp() {
    let huge = i64::MAX;

    let mut state = TranscriptState::new();
    let patch = apply(&mut state, 7, huge, json!({ "text": "future" }));
    assert_eq!(patch["earliest_dirty"], 0);
    assert_eq!(
        patch["entries"][0]["time"], 0,
        "apply falls back to the Unix epoch for an out-of-range at_ms"
    );
    assert_eq!(patch["entries"][0]["seq"], 7);
    assert_eq!(patch["entries"][0]["first_at_ms"], huge);

    let mut state = TranscriptState::new();
    let jsonl = format!(r#"{{"t":"text","chunk":"future","seq":8,"at_ms":{huge}}}"#);
    let view = parse(
        &state
            .fold(&jsonl, T0)
            .expect("an out-of-range at_ms is not refused"),
    );
    assert_eq!(view["skipped"], 0);
    assert_eq!(
        view["entries"][0]["time"],
        T0 / 1000,
        "fold falls back to the injected fallback_time_ms for an out-of-range at_ms"
    );
    assert_eq!(view["entries"][0]["seq"], 8);
    assert_eq!(view["entries"][0]["first_at_ms"], huge);
}

#[test]
fn highlight_returns_rows_of_styled_spans_and_falls_back_to_plain() {
    let code = "fn main() {\n    let x = 1;\n}\n";

    let rust = parse(&highlight_code_json("rust", code, "dark").expect("rust highlights"));
    assert_eq!(rust["plain"], false, "a rust block is not plain text");
    let lines = rust["lines"].as_array().expect("lines array");
    let text: String = lines
        .iter()
        .flat_map(|line| line.as_array().expect("row of spans"))
        .map(|span| span["text"].as_str().expect("span text"))
        .collect();
    assert_eq!(text, code, "highlighting keeps the block's text exactly");
    let mut colors: Vec<&str> = lines
        .iter()
        .flat_map(|line| line.as_array().expect("row of spans"))
        .map(|span| span["fg"].as_str().expect("span colour"))
        .collect();
    colors.sort_unstable();
    colors.dedup();
    assert!(
        colors.len() > 1,
        "a rust block renders in one colour: {colors:?}"
    );
    assert!(
        colors.iter().all(|c| c.len() == 7 && c.starts_with('#')),
        "every colour crosses as #rrggbb: {colors:?}"
    );

    let plain = highlight_code_json("", code, "dark").expect("plain text highlights");
    assert_eq!(
        highlight_code_json("not-a-language", code, "dark").expect("unknown language highlights"),
        plain,
        "an unknown info string renders exactly like an absent one"
    );
    let plain = parse(&plain);
    assert_eq!(
        plain["plain"], true,
        "a block no grammar claims reports itself as plain"
    );
    let plain_colors: Vec<&str> = plain["lines"]
        .as_array()
        .expect("lines array")
        .iter()
        .flat_map(|line| line.as_array().expect("row of spans"))
        .map(|span| span["fg"].as_str().expect("span colour"))
        .collect();
    assert!(
        plain_colors.windows(2).all(|w| w[0] == w[1]),
        "plain text is one colour: {plain_colors:?}"
    );
    assert_ne!(plain, rust);
}

#[test]
fn the_wasm_transcript_type_round_trips_valid_json_on_native() {
    let mut transcript = Transcript::new();
    let patch = parse(
        &transcript
            .apply(&event(1, T0, json!({ "text": "hi" })))
            .expect("valid event applies through the exported type"),
    );
    assert_eq!(patch["earliest_dirty"], 0);

    let view = parse(
        &transcript
            .fold(
                &format!(r#"{{"t":"tool_start","id":"c1","name":"shell","args":"{{}}","seq":9,"at_ms":{}}}"#, T0 + 900),
                (T0 + 1_000) as f64,
            )
            .expect("valid JSONL and fallback time fold through the exported type"),
    );
    assert_eq!(view["entries"][0]["data"]["name"], "shell");
    assert_eq!(parse(&transcript.view().expect("view")), view);
}

#[test]
fn the_wasm_highlight_export_maps_themes_and_refuses_unknown_ones() {
    let code = "fn main() {}\n";
    let dark = highlight_code("rust", code, "dark").expect("the exported function highlights");
    let light = highlight_code("rust", code, "light").expect("the light theme highlights");
    assert_ne!(dark, light, "the theme selector changes the colours");
    let light = parse(&light);
    assert_eq!(light["plain"], false, "a rust block is not plain text");
    let rows = light["lines"].as_array().expect("lines array");
    let text: String = rows
        .iter()
        .flat_map(|line| line.as_array().expect("row of spans"))
        .map(|span| span["text"].as_str().expect("span text"))
        .collect();
    assert_eq!(text, code, "the light theme keeps the block's text");
    for span in rows
        .iter()
        .flat_map(|line| line.as_array().expect("row of spans"))
    {
        let fg = span["fg"].as_str().expect("span colour");
        assert!(
            fg.len() == 7 && fg.starts_with('#'),
            "a light-theme colour crossed as {fg:?}"
        );
    }

    let err =
        highlight_code_json(code, code, "solarized").expect_err("an unknown theme is refused");
    assert!(matches!(err, BridgeError::Theme(_)), "{err:?}");
    assert!(err.to_string().contains("unknown highlight theme"), "{err}");
}
