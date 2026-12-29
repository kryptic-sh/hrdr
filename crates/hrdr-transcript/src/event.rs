//! The stamped canonical event the transcript reducer folds.

use crate::PeerIdentity;
use serde::{
    Deserialize,
    Serialize,
};
use std::fmt;

/// The durable id of one sub-agent run's transcript: its `NNN-<slug>` stem,
/// minted from the session's counter at spawn. Unique within a session and
/// stable across restores.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SubagentId(String);

impl SubagentId {
    /// A [`SubagentId`] from its `NNN-<slug>` transcript stem.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The id as its `NNN-<slug>` transcript stem.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SubagentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for SubagentId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<String> for SubagentId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

/// Which agent a transcript entry belongs to: the session's own agent, or one
/// delegated run named by its durable [`SubagentId`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRef {
    /// The session's own agent.
    Main,
    /// A delegated run named by its [`SubagentId`].
    Sub(SubagentId),
}

/// Stable identity of one transcript entry: the agent it belongs to and the
/// sequence number of the event that opened it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EntryKey {
    /// The agent the entry belongs to.
    pub agent: AgentRef,
    /// The sequence number of the event that opened the entry, within `agent`.
    pub seq: u64,
}

/// The owned payload of a canonical transcript event: the payload variants
/// that shape an [`crate::Entry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventBody {
    /// A streamed delta of model "thinking" (reasoning channel).
    Reasoning(String),
    /// A streamed delta of assistant text.
    Text(String),
    /// A tool call is about to run.
    ToolStart {
        id: String,
        name: String,
        args: String,
    },
    /// A chunk of live output streamed by a running tool.
    ToolOutput { id: String, chunk: String },
    /// A tool call finished.
    ToolEnd {
        id: String,
        name: String,
        result: String,
        ok: bool,
    },
    /// An out-of-band notice from the agent, shown as a system line.
    Notice(String),
    /// A peer message delivered into the model's context.
    PeerDelivered { sender: PeerIdentity, text: String },
    /// A relayed peer message observed on this agent's transcript.
    PeerRelayed {
        from: String,
        to: String,
        text: String,
    },
    /// A steering message delivered into the conversation, shown as a user turn.
    Steered(String),
}

/// A canonical transcript event with the sequence and unix-millisecond time
/// stamped where it was produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// Per-agent sequence number, stamped where the event is produced.
    pub seq: u64,
    /// Unix milliseconds at which the event was produced.
    pub at_ms: i64,
    /// What happened.
    pub body: EventBody,
}

/// The stamp a stored line carries, if any. Legacy lines carry neither, and
/// the fold never invents a placeholder for an absent stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct StoredStamp {
    pub seq: Option<u64>,
    pub at_ms: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagent_id_serializes_as_a_bare_string() {
        let id = SubagentId::new("003-edit");
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, r#""003-edit""#);
        assert_eq!(serde_json::from_str::<SubagentId>(&json).unwrap(), id);
    }

    #[test]
    fn agent_ref_round_trips_main_and_sub() {
        for (agent, json) in [
            (AgentRef::Main, r#""main""#),
            (
                AgentRef::Sub(SubagentId::new("000-explore")),
                r#"{"sub":"000-explore"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&agent).unwrap(), json);
            assert_eq!(serde_json::from_str::<AgentRef>(json).unwrap(), agent);
        }
    }

    #[test]
    fn entry_key_round_trips() {
        for (key, json) in [
            (
                EntryKey {
                    agent: AgentRef::Main,
                    seq: 0,
                },
                r#"{"agent":"main","seq":0}"#,
            ),
            (
                EntryKey {
                    agent: AgentRef::Sub(SubagentId::new("003-edit")),
                    seq: 42,
                },
                r#"{"agent":{"sub":"003-edit"},"seq":42}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&key).unwrap(), json);
            assert_eq!(serde_json::from_str::<EntryKey>(json).unwrap(), key);
        }
    }

    #[test]
    fn event_round_trips_with_its_sequence_and_time() {
        let sender = PeerIdentity {
            session_id: "s1".into(),
            session_name: "worker".into(),
            cwd: "/repo".into(),
            agent: "main".into(),
            machine: None,
            fingerprint: None,
            harness: None,
        };
        let bodies = [
            EventBody::Reasoning("hmm".into()),
            EventBody::Text("hi".into()),
            EventBody::ToolStart {
                id: "t1".into(),
                name: "edit".into(),
                args: "{}".into(),
            },
            EventBody::ToolOutput {
                id: "t1".into(),
                chunk: "out".into(),
            },
            EventBody::ToolEnd {
                id: "t1".into(),
                name: "edit".into(),
                result: "ok".into(),
                ok: true,
            },
            EventBody::Notice("note".into()),
            EventBody::PeerDelivered {
                sender,
                text: "in".into(),
            },
            EventBody::PeerRelayed {
                from: "task#1".into(),
                to: "task#2".into(),
                text: "out".into(),
            },
            EventBody::Steered("stop".into()),
        ];
        for body in bodies {
            let event = Event {
                seq: 7,
                at_ms: 1_700_000_000_123,
                body,
            };
            let json = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event);
        }
        let event = Event {
            seq: 7,
            at_ms: 1_000,
            body: EventBody::Text("hi".into()),
        };
        assert_eq!(
            serde_json::to_string(&event).unwrap(),
            r#"{"seq":7,"at_ms":1000,"body":{"text":"hi"}}"#
        );
    }
}
