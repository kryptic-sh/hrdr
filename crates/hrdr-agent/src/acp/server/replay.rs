//! `session/load` history replay: a saved session's transcript as the
//! `session/update`s a live turn would have sent.

use std::path::PathBuf;

use super::translate::{
    OutgoingUpdate,
    UpdateTranslator,
};
use crate::Event;

/// The `session/update`s a `session/load` replays for a saved session: the main
/// agent's saved records translated as if they were streaming, so the client
/// rebuilds the same display-clean text and tool call transitions a live turn
/// sends.
///
/// Only the persisted records are read: nothing is re-run and no model is
/// called. A record that carries no displayable content — the framing, cost and
/// retry lines — is skipped, and a tool call the transcript left open is
/// settled as failed rather than left reading as still running. Notices are
/// skipped as well: an ACP notice is a live event, not history.
pub(super) fn replay_updates(
    records: &[hrdr_transcript::Record],
    cwd: PathBuf,
    unix_style_paths: bool,
) -> Vec<OutgoingUpdate> {
    let mut translator = UpdateTranslator::new(cwd, unix_style_paths);
    let mut updates = Vec::new();
    for record in records {
        // The translation reads only the event body, so the record's own
        // `seq`/`at_ms` stamp plays no part.
        let Some(body) = record.as_transcript() else {
            continue;
        };
        updates.extend(translator.push_record(&Event {
            seq: 0,
            at_ms: 0,
            body,
        }));
    }
    updates.extend(translator.flush());
    updates.extend(translator.settle_open_tools());
    updates
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrdr_transcript::{
        EndStatus,
        Record,
        TranscriptCost,
    };
    use serde_json::json;

    fn text_message(updates: &[OutgoingUpdate]) -> String {
        updates
            .iter()
            .filter_map(|update| match update {
                OutgoingUpdate::Message(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn started() -> Record {
        Record::Start {
            model: "mock-model".to_string(),
            label: "l".to_string(),
            prompt: "hello".to_string(),
            attachments: Vec::new(),
            ts: 1,
        }
    }

    fn ended() -> Record {
        Record::End {
            status: EndStatus::Ok,
            bytes: 0,
            ts: 2,
        }
    }

    #[test]
    fn saved_text_and_reasoning_replay_as_message_and_thought_chunks() {
        let records = vec![
            started(),
            Record::Reasoning {
                text: "thinking".to_string(),
            },
            Record::Text {
                chunk: "answer".to_string(),
            },
            ended(),
        ];
        let updates = replay_updates(&records, PathBuf::from("/repo"), true);
        let thoughts: Vec<&str> = updates
            .iter()
            .filter_map(|update| match update {
                OutgoingUpdate::Thought(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(thoughts, vec!["thinking"]);
        assert_eq!(text_message(&updates), "answer");
    }

    #[test]
    fn a_replayed_tool_call_keeps_its_start_and_end_without_re_running() {
        let records = vec![
            Record::ToolStart {
                id: "call_1".to_string(),
                name: "read".to_string(),
                args: r#"{"path":"src/lib.rs"}"#.to_string(),
            },
            Record::ToolEnd {
                id: "call_1".to_string(),
                name: "read".to_string(),
                result: "file body".to_string(),
                ok: true,
            },
        ];
        let updates = replay_updates(&records, PathBuf::from("/repo"), true);
        assert_eq!(updates.len(), 2, "{updates:?}");
        match &updates[0] {
            OutgoingUpdate::ToolCall(call) => {
                assert_eq!(call.tool_call_id, "call_1");
                assert_eq!(call.title, "read src/lib.rs");
                assert_eq!(call.status, "in_progress");
                assert_eq!(call.locations, vec![json!({ "path": "/repo/src/lib.rs" })]);
            }
            other => panic!("expected a tool_call, got {other:?}"),
        }
        match &updates[1] {
            OutgoingUpdate::ToolCallUpdate(patch) => {
                assert_eq!(patch.tool_call_id, "call_1");
                assert_eq!(patch.status, Some("completed"));
                assert_eq!(
                    patch.content.as_ref().expect("content")[0]["content"]["text"],
                    json!("file body")
                );
            }
            other => panic!("expected a tool_call_update, got {other:?}"),
        }
    }

    /// A transcript left with a tool call open (a torn or interrupted session)
    /// must not replay as a call that still runs.
    #[test]
    fn a_tool_call_left_open_in_the_transcript_is_settled_as_failed() {
        let records = vec![Record::ToolStart {
            id: "call_1".to_string(),
            name: "shell".to_string(),
            args: r#"{"command":"sleep 100"}"#.to_string(),
        }];
        let updates = replay_updates(&records, PathBuf::from("/repo"), true);
        assert_eq!(updates.len(), 2, "{updates:?}");
        match &updates[1] {
            OutgoingUpdate::ToolCallUpdate(patch) => {
                assert_eq!(patch.tool_call_id, "call_1");
                assert_eq!(patch.status, Some("failed"));
            }
            other => panic!("expected a settling tool_call_update, got {other:?}"),
        }
    }

    #[test]
    fn framing_cost_and_error_records_replay_nothing() {
        let records = vec![
            started(),
            Record::Cost(TranscriptCost {
                cost_micro_usd: 1_000,
                cost_partial: false,
            }),
            Record::Error {
                msg: "provider down".to_string(),
                ts: 2,
            },
            ended(),
        ];
        assert!(replay_updates(&records, PathBuf::from("/repo"), true).is_empty());
    }
}
