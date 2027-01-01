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
        sections[0]["summary_text"], "Thought for 1s · ran 1 command",
        "the section carries the core's rendered summary line"
    );
    assert_eq!(
        sections[0]["summary"],
        json!({
            "thought_ms": 200,
            "has_settled_thoughts": true,
            "tools": [{ "name": "shell", "count": 1, "distinct_paths": false }],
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

/// Continuation records a large tool payload was split into rejoin across the
/// bridge's `fold`: the view carries the whole payload, as if it had never been
/// split, and no line is reported skipped.
#[test]
fn fold_rejoins_tool_payload_continuation_lines() {
    let jsonl = [
        format!(r#"{{"t":"tool_start","id":"c1","name":"shell","args":"{{}}","seq":1,"at_ms":{T0}}}"#),
        format!(
            r#"{{"t":"tool_end","id":"c1","name":"shell","result":"head ","ok":true,"seq":2,"at_ms":{}}}"#,
            T0 + 100
        ),
        r#"{"t":"tool_end_continuation","id":"c1","chunk":"middle "}"#.to_string(),
        r#"{"t":"tool_end_continuation","id":"c1","chunk":"tail"}"#.to_string(),
    ]
    .join("\n");

    let mut state = TranscriptState::new();
    let view = parse(&state.fold(&jsonl, T0).expect("valid JSONL folds"));

    assert_eq!(view["skipped"], 0);
    let entries = view["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0]["data"]["result"], "head middle tail",
        "the split payload rejoins onto the record before it: {}",
        entries[0]
    );
    assert_eq!(entries[0]["data"]["done"], true);
    assert_eq!(entries[0]["seq"], 1);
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

/// The consumer side of the patch contract: an entry list and a section list
/// updated only through the patch JSON, the way the PWA applies it.
#[derive(Debug, Default)]
struct Consumer {
    entries: Vec<Value>,
    sections: Vec<Value>,
}

impl Consumer {
    fn apply(&mut self, patch: &Value) {
        for op in patch["entry_ops"].as_array().expect("entry_ops array") {
            let index = op["index"].as_u64().expect("entry index") as usize;
            match op["op"].as_str().expect("op name") {
                "push" => {
                    assert_eq!(
                        index,
                        self.entries.len(),
                        "a push lands at the end of the entry list"
                    );
                    self.entries.push(op["entry"].clone());
                }
                "append_text" => {
                    let delta = op["delta"].as_str().expect("append_text delta");
                    let data = &mut self.entries[index]["data"];
                    match data {
                        Value::String(text) => text.push_str(delta),
                        Value::Object(fields) => {
                            let text = fields["text"].as_str().expect("reasoning text").to_owned();
                            fields["text"] = Value::String(text + delta);
                        }
                        other => panic!("append_text on entry data {other:?}"),
                    }
                }
                "append_result" => {
                    let delta = op["delta"].as_str().expect("append_result delta");
                    let result = self.entries[index]["data"]["result"]
                        .as_str()
                        .expect("tool result")
                        .to_owned();
                    self.entries[index]["data"]["result"] = Value::String(result + delta);
                }
                "settle_thought" => {
                    self.entries[index]["data"]["took_ms"] = op["took_ms"].clone();
                }
                "replace" => {
                    self.entries[index] = op["entry"].clone();
                }
                other => panic!("unknown entry op {other:?}"),
            }
        }
        let from = patch["sections_from"].as_u64().expect("sections_from") as usize;
        assert!(
            from <= self.sections.len(),
            "sections_from {from} is past the {} cached sections",
            self.sections.len()
        );
        self.sections.truncate(from);
        self.sections.extend(
            patch["sections"]
                .as_array()
                .expect("sections array")
                .iter()
                .cloned(),
        );
    }
}

#[test]
fn apply_sends_incremental_entry_ops_and_the_view_matches() {
    let mut state = TranscriptState::new();
    let mut consumer = Consumer::default();

    let patch = apply(&mut state, 1, T0, json!({ "text": "hello" }));
    consumer.apply(&patch);
    assert_eq!(
        patch,
        json!({
            "earliest_dirty": 0,
            "entry_ops": [{
                "op": "push",
                "index": 0,
                "entry": {
                    "kind": "assistant",
                    "data": "hello",
                    "time": T0 / 1000,
                    "seq": 1,
                    "first_at_ms": T0,
                },
            }],
            "sections_from": 0,
            "sections": [],
        })
    );

    let patch = apply(&mut state, 2, T0 + 50, json!({ "text": " world" }));
    consumer.apply(&patch);
    assert_eq!(
        patch,
        json!({
            "earliest_dirty": 0,
            "entry_ops": [{ "op": "append_text", "index": 0, "delta": " world" }],
            "sections_from": 0,
            "sections": [],
        }),
        "a streamed text chunk crosses as its delta alone, not the entry"
    );

    let patch = apply(
        &mut state,
        3,
        T0 + 100,
        json!({ "tool_start": { "id": "c1", "name": "shell", "args": r#"{"command":"ls"}"# } }),
    );
    consumer.apply(&patch);
    assert_eq!(patch["earliest_dirty"], 1);
    assert_eq!(
        patch["entry_ops"],
        json!([{
            "op": "push",
            "index": 1,
            "entry": {
                "kind": "tool",
                "data": {
                    "id": "c1",
                    "name": "shell",
                    "args": r#"{"command":"ls"}"#,
                    "result": "",
                    "ok": true,
                    "done": false,
                },
                "time": (T0 + 100) / 1000,
                "seq": 3,
                "first_at_ms": T0 + 100,
            },
        }])
    );
    assert_eq!(patch["sections_from"], 0);
    assert_eq!(patch["sections"][0]["head"], 1);
    assert_eq!(patch["sections"][0]["members"], json!([1]));
    assert_eq!(
        patch["sections"][0]["summary"]["tools"],
        json!([]),
        "a call in flight is not counted until it settles"
    );

    let patch = apply(
        &mut state,
        4,
        T0 + 200,
        json!({ "tool_end": { "id": "c1", "name": "shell", "result": "ok", "ok": true } }),
    );
    consumer.apply(&patch);
    assert_eq!(patch["earliest_dirty"], 1);
    assert_eq!(patch["entry_ops"][0]["op"], "replace");
    assert_eq!(patch["entry_ops"][0]["index"], 1);
    assert_eq!(patch["entry_ops"][0]["entry"]["data"]["done"], true);
    assert_eq!(patch["entry_ops"][0]["entry"]["data"]["result"], "ok");
    assert_eq!(
        patch["sections"][0]["summary"]["tools"],
        json!([{ "name": "shell", "count": 1, "distinct_paths": false }]),
        "the settled call is counted"
    );
    assert_eq!(patch["sections"][0]["summary"]["all_ok"], true);

    let patch = apply(&mut state, 5, T0 + 300, json!({ "reasoning": "hmm" }));
    consumer.apply(&patch);
    assert_eq!(patch["earliest_dirty"], 2);
    assert_eq!(
        patch["entry_ops"],
        json!([{
            "op": "push",
            "index": 2,
            "entry": {
                "kind": "reasoning",
                "data": { "text": "hmm", "took_ms": null },
                "time": (T0 + 300) / 1000,
                "seq": 5,
                "first_at_ms": T0 + 300,
            },
        }]),
        "the reasoning entry is appended after the tool"
    );
    assert_eq!(patch["sections"][0]["members"], json!([1, 2]));

    let patch = apply(&mut state, 6, T0 + 350, json!({ "text": "hi" }));
    consumer.apply(&patch);
    assert_eq!(
        patch["earliest_dirty"], 2,
        "settling the thought precedes the appended reply"
    );
    let ops = patch["entry_ops"].as_array().expect("entry_ops");
    assert_eq!(ops.len(), 2);
    assert_eq!(
        ops[0],
        json!({ "op": "settle_thought", "index": 2, "took_ms": 50 }),
        "the closing event measures the thought's duration without resending its text"
    );
    assert_eq!(ops[1]["op"], "push");
    assert_eq!(ops[1]["index"], 3);
    assert_eq!(ops[1]["entry"]["data"], "hi");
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
    assert_eq!(view["entries"], json!(consumer.entries));
    assert_eq!(view["sections"], json!(consumer.sections));
    assert_eq!(view["skipped"], 0);
    assert_eq!(view["cost"], Value::Null);
}

#[test]
fn a_streamed_reasoning_append_sends_only_the_delta() {
    let mut state = TranscriptState::new();
    apply(&mut state, 1, T0, json!({ "reasoning": "thinking" }));
    let patch = apply(&mut state, 2, T0 + 10, json!({ "reasoning": " more" }));
    assert_eq!(
        patch["entry_ops"],
        json!([{
            "op": "append_text",
            "index": 0,
            "delta": " more",
        }]),
        "the reasoning entry grows by its delta, not by re-sending the entry"
    );
    assert_eq!(patch["earliest_dirty"], 0);
    assert!(
        !patch.to_string().contains("thinking "),
        "the already-sent reasoning text is not re-sent: {patch}"
    );
    let view = parse(&state.view().expect("view serializes"));
    assert_eq!(
        view["entries"][0]["data"]["text"], "thinking more",
        "the state itself holds the joined text"
    );
}

#[test]
fn a_streamed_tool_output_append_sends_only_its_chunk() {
    let mut state = TranscriptState::new();
    apply(
        &mut state,
        1,
        T0,
        json!({ "tool_start": { "id": "c1", "name": "shell", "args": "{}" } }),
    );
    let patch = apply(
        &mut state,
        2,
        T0 + 10,
        json!({ "tool_output": { "id": "c1", "chunk": "chunk one" } }),
    );
    assert_eq!(patch["earliest_dirty"], 0, "the tool entry sits at index 0");
    assert_eq!(
        patch["entry_ops"],
        json!([{
            "op": "append_result",
            "index": 0,
            "delta": "chunk one",
        }]),
        "tool output crosses as its own chunk, never as the whole result"
    );
    let view = parse(&state.view().expect("view serializes"));
    assert_eq!(view["entries"][0]["data"]["result"], "chunk one");
}

#[test]
fn a_change_in_the_last_section_resends_only_that_section() {
    let mut state = TranscriptState::new();
    apply(&mut state, 1, T0, json!({ "reasoning": "think" }));
    apply(&mut state, 2, T0 + 100, json!({ "text": "reply" }));
    apply(
        &mut state,
        3,
        T0 + 200,
        json!({ "tool_start": { "id": "c1", "name": "shell", "args": "{}" } }),
    );
    let view = parse(&state.view().expect("view serializes"));
    assert_eq!(view["sections"].as_array().expect("sections").len(), 2);

    let patch = apply(
        &mut state,
        4,
        T0 + 300,
        json!({ "tool_end": { "id": "c1", "name": "shell", "result": "ok", "ok": true } }),
    );
    assert_eq!(
        patch["sections_from"], 1,
        "the first section is cached and stays out of the patch"
    );
    let sections = patch["sections"].as_array().expect("sections");
    assert_eq!(sections.len(), 1, "only the changed tail section is sent");
    assert_eq!(sections[0]["head"], 2);
    assert_eq!(
        sections[0]["summary"]["tools"],
        json!([{ "name": "shell", "count": 1, "distinct_paths": false }]),
        "the tail section carries the settled call's count"
    );
    assert!(
        !patch["sections"].to_string().contains(r#""head":0"#),
        "the untouched section is not serialized: {patch}"
    );
}

#[test]
fn a_change_in_an_early_section_resends_it_and_the_sections_after_it() {
    let mut state = TranscriptState::new();
    apply(
        &mut state,
        1,
        T0,
        json!({ "tool_start": { "id": "c1", "name": "shell", "args": "{}" } }),
    );
    apply(&mut state, 2, T0 + 100, json!({ "text": "reply" }));
    apply(&mut state, 3, T0 + 200, json!({ "reasoning": "think" }));
    let view = parse(&state.view().expect("view serializes"));
    assert_eq!(view["sections"].as_array().expect("sections").len(), 2);

    let patch = apply(
        &mut state,
        4,
        T0 + 300,
        json!({ "tool_end": { "id": "c1", "name": "shell", "result": "ok", "ok": true } }),
    );
    assert_eq!(
        patch["sections_from"], 0,
        "the first section that may have changed heads the replaced tail"
    );
    let sections = patch["sections"].as_array().expect("sections");
    assert_eq!(
        sections.len(),
        2,
        "every section after the changed one comes with it"
    );
    assert_eq!(sections[0]["head"], 0);
    assert_eq!(
        sections[0]["summary"]["tools"],
        json!([{ "name": "shell", "count": 1, "distinct_paths": false }]),
        "the changed section carries the settled call's count"
    );
    assert_eq!(sections[1]["head"], 2);
}

#[test]
fn applied_patches_reconstruct_the_full_view_and_a_fold_of_the_same_log() {
    let steps: [(Value, Value); 12] = [
        (
            json!({ "text": "Hel" }),
            json!({ "t": "text", "chunk": "Hel" }),
        ),
        (
            json!({ "text": "lo" }),
            json!({ "t": "text", "chunk": "lo" }),
        ),
        (
            json!({ "reasoning": "think" }),
            json!({ "t": "reasoning", "text": "think" }),
        ),
        (
            json!({ "reasoning": "ing" }),
            json!({ "t": "reasoning", "text": "ing" }),
        ),
        (
            json!({ "text": " done" }),
            json!({ "t": "text", "chunk": " done" }),
        ),
        (
            json!({ "tool_start": { "id": "c1", "name": "shell", "args": r#"{"command":"ls"}"# } }),
            json!({ "t": "tool_start", "id": "c1", "name": "shell", "args": r#"{"command":"ls"}"# }),
        ),
        (
            json!({ "tool_output": { "id": "c1", "chunk": "out1" } }),
            json!({ "t": "tool_output", "id": "c1", "chunk": "out1" }),
        ),
        (
            json!({ "tool_output": { "id": "c1", "chunk": "out2" } }),
            json!({ "t": "tool_output", "id": "c1", "chunk": "out2" }),
        ),
        (
            json!({ "tool_end": { "id": "c1", "name": "shell", "result": "out1out2", "ok": true } }),
            json!({ "t": "tool_end", "id": "c1", "name": "shell", "result": "out1out2", "ok": true }),
        ),
        (
            json!({ "notice": "note" }),
            json!({ "t": "notice", "msg": "note" }),
        ),
        (
            json!({ "steered": "user" }),
            json!({ "t": "steered", "text": "user" }),
        ),
        (
            json!({ "text": "answer" }),
            json!({ "t": "text", "chunk": "answer" }),
        ),
    ];

    let mut state = TranscriptState::new();
    let mut consumer = Consumer::default();
    let mut log = Vec::new();
    for (offset, (body, record)) in steps.into_iter().enumerate() {
        let seq = offset as u64 + 1;
        let at_ms = T0 + offset as i64 * 100;
        let patch = parse(
            &state
                .apply(&event(seq, at_ms, body))
                .expect("event applies"),
        );
        consumer.apply(&patch);
        let mut line = record;
        line["seq"] = json!(seq);
        line["at_ms"] = json!(at_ms);
        log.push(line.to_string());
    }

    let view = parse(&state.view().expect("view serializes"));
    assert_eq!(view["entries"], json!(consumer.entries));
    assert_eq!(view["sections"], json!(consumer.sections));
    assert!(
        !view["sections"].as_array().expect("sections").is_empty(),
        "the sequence produces activity sections to compare"
    );

    let mut folded = TranscriptState::new();
    let folded_view = parse(
        &folded
            .fold(&log.join("\n"), T0)
            .expect("the same log folds"),
    );
    assert_eq!(
        folded_view["entries"], view["entries"],
        "applying every patch equals folding the same log"
    );
    assert_eq!(folded_view["sections"], view["sections"]);
    assert_eq!(folded_view["skipped"], 0);
}

#[test]
fn a_fold_starts_the_section_cache_fresh_for_later_patches() {
    let mut state = TranscriptState::new();
    apply(&mut state, 1, T0, json!({ "reasoning": "think" }));
    let jsonl = [
        format!(
            r#"{{"t":"text","chunk":"hi","seq":2,"at_ms":{}}}"#,
            T0 + 100
        ),
        format!(
            r#"{{"t":"tool_start","id":"c1","name":"shell","args":"{{}}","seq":3,"at_ms":{}}}"#,
            T0 + 200
        ),
    ]
    .join("\n");
    let folded = parse(&state.fold(&jsonl, T0).expect("fold succeeds"));
    assert_eq!(folded["sections"].as_array().expect("sections").len(), 1);

    let patch = apply(&mut state, 4, T0 + 300, json!({ "text": "reply" }));
    assert_eq!(
        patch["sections_from"], 0,
        "the section cache was rebuilt from the folded log"
    );
    let sections = patch["sections"].as_array().expect("sections");
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0]["head"], 1);
    assert_eq!(
        parse(&state.view().expect("view"))["sections"],
        json!(sections),
        "only the folded log's own section exists after the patch"
    );
}

#[test]
fn an_empty_delta_changes_nothing_and_reports_a_null_earliest_dirty() {
    let mut state = TranscriptState::new();
    let patch = apply(&mut state, 1, T0, json!({ "text": "" }));
    assert_eq!(
        patch,
        json!({
            "earliest_dirty": null,
            "entry_ops": [],
            "sections_from": 0,
            "sections": [],
        })
    );
    assert_eq!(
        state.view().expect("view"),
        r#"{"entries":[],"sections":[],"skipped":0,"cost":null}"#
    );

    apply(&mut state, 2, T0 + 10, json!({ "text": "kept" }));
    let patch = apply(&mut state, 3, T0 + 20, json!({ "text": "" }));
    assert_eq!(patch["earliest_dirty"], Value::Null);
    assert_eq!(patch["entry_ops"], json!([]));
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
fn each_section_carries_the_core_summary_line_settled_only() {
    let mut state = TranscriptState::new();
    let patch = apply(&mut state, 1, T0, json!({ "reasoning": "think" }));
    assert_eq!(
        patch["sections"][0]["summary_text"], "",
        "a thought in flight has settled nothing, so the summary is empty"
    );

    let patch = apply(&mut state, 2, T0 + 2_500, json!({ "text": "reply" }));
    assert_eq!(
        patch["sections"][0]["summary_text"], "Thought for 3s",
        "the settled thought's summary line comes from the core"
    );
    let patch = apply(
        &mut state,
        3,
        T0 + 3_000,
        json!({ "tool_start": { "id": "r1", "name": "read", "args": r#"{"path":"a.rs"}"# } }),
    );
    assert_eq!(
        patch["sections"][0]["summary_text"], "",
        "a tool call in flight never reads a progressive verb"
    );

    let patch = apply(
        &mut state,
        4,
        T0 + 3_100,
        json!({ "tool_start": { "id": "r2", "name": "read", "args": r#"{"path":"a.rs"}"# } }),
    );
    assert_eq!(
        patch["sections"][0]["summary_text"], "",
        "a second read in flight still adds nothing"
    );
    apply(
        &mut state,
        5,
        T0 + 3_200,
        json!({ "tool_end": { "id": "r1", "name": "read", "result": "x", "ok": true } }),
    );
    let patch = apply(
        &mut state,
        6,
        T0 + 3_300,
        json!({ "tool_end": { "id": "r2", "name": "read", "result": "x", "ok": true } }),
    );
    assert_eq!(
        patch["sections"][0]["summary_text"], "read 1 file",
        "distinct paths are counted and the verb settles with the call"
    );

    let view = parse(&state.view().expect("view serializes"));
    assert_eq!(
        view["sections"][1]["summary_text"], "read 1 file",
        "the folded view carries the same summary line as the patches"
    );
    assert_eq!(
        view["sections"][0]["summary_text"], "Thought for 3s",
        "the earlier thought section keeps its own settled summary"
    );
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
    // The first section's calls finish; `s2` stays in flight.
    for (seq, id, name) in [
        (7, "s1", "shell"),
        (8, "r1", "read"),
        (9, "r2", "read"),
        (10, "r3", "read"),
    ] {
        apply(
            &mut state,
            seq,
            T0 + 50 + seq as i64,
            json!({ "tool_end": { "id": id, "name": name, "result": "ok", "ok": true } }),
        );
    }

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
    assert_eq!(
        sections[1]["summary"]["tools"],
        json!([]),
        "the call still in flight is not counted"
    );
}

#[test]
fn out_of_range_times_fall_back_to_the_injected_time_and_keep_the_raw_stamp() {
    let huge = i64::MAX;

    let mut state = TranscriptState::new();
    let patch = apply(&mut state, 7, huge, json!({ "text": "future" }));
    assert_eq!(patch["earliest_dirty"], 0);
    assert_eq!(patch["entry_ops"][0]["op"], "push");
    assert_eq!(
        patch["entry_ops"][0]["entry"]["time"], 0,
        "apply falls back to the Unix epoch for an out-of-range at_ms"
    );
    assert_eq!(patch["entry_ops"][0]["entry"]["seq"], 7);
    assert_eq!(patch["entry_ops"][0]["entry"]["first_at_ms"], huge);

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

/// Every patch operation names an entry the state holds: an out-of-range
/// index is refused as a state error whatever the op kind, not only for the
/// two ops that carry the entry.
#[test]
fn a_patch_op_for_an_entry_the_state_does_not_hold_is_refused() {
    let entries: Vec<Entry> = Vec::new();
    for op in [
        EntryOp::Push { index: 0 },
        EntryOp::AppendText {
            index: 0,
            delta: "x".to_string(),
        },
        EntryOp::AppendResult {
            index: 0,
            delta: "x".to_string(),
        },
        EntryOp::SettleThought {
            index: 0,
            took_ms: 5,
        },
        EntryOp::Replace { index: 0 },
    ] {
        let err = match patch_op(&op, &entries) {
            Ok(_) => panic!("{op:?} names an entry the empty state does not hold"),
            Err(err) => err,
        };
        assert!(matches!(err, BridgeError::State(_)), "{op:?}: {err:?}");
    }
}
