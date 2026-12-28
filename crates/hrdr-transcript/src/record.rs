//! The durable transcript record: one line of an agent's transcript and the
//! fold back into transcript entries.

use serde::{Deserialize, Serialize};

/// Terminal status of an agent's run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndStatus {
    Ok,
    Failed,
    Panicked,
    Cancelled,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// What one line of an agent's transcript records; the line adds the time
/// (`Line`). A complete, serializable projection of that agent's `AgentEvent`
/// stream — tool calls keep their full args and results — plus the
/// `Start`/`End`/`Error` framing needed for orphan detection, and the session's
/// running cost ([`Record::Cost`]). Serialized with a `t` discriminator so a
/// reader can dispatch on the record kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Record {
    Start {
        model: String,
        label: String,
        prompt: String,
        /// Unix timestamp (seconds) of the last moment the agent itself did
        /// something (started, erred, ended) — never a filesystem event. `0`
        /// means absent (legacy files written before timestamps existed).
        #[serde(default, skip_serializing_if = "is_zero")]
        ts: u64,
    },
    Reasoning {
        text: String,
    },
    Text {
        chunk: String,
    },
    ToolStart {
        id: String,
        name: String,
        args: String,
    },
    ToolOutput {
        id: String,
        chunk: String,
    },
    ToolEnd {
        id: String,
        name: String,
        result: String,
        ok: bool,
    },
    Notice {
        msg: String,
    },
    PeerDelivered {
        sender: crate::PeerIdentity,
        text: String,
    },
    PeerRelayed {
        from: String,
        to: String,
        text: String,
    },
    Steered {
        text: String,
    },
    Error {
        msg: String,
        /// Unix timestamp (seconds) of the last moment the agent itself did
        /// something (started, erred, ended) — never a filesystem event. `0`
        /// means absent (legacy files written before timestamps existed).
        #[serde(default, skip_serializing_if = "is_zero")]
        ts: u64,
    },
    End {
        status: EndStatus,
        /// Byte length of the sub-agent's trimmed text output at the terminal
        /// point — the same measure on the blocking and background paths, so runs
        /// are comparable. `0` on `Panicked`/`Cancelled`, where the output was
        /// never collected. A size hint only; it gates nothing.
        bytes: usize,
        /// Unix timestamp (seconds) of the last moment the agent itself did
        /// something (started, erred, ended) — never a filesystem event. `0`
        /// means absent (legacy files written before timestamps existed).
        #[serde(default, skip_serializing_if = "is_zero")]
        ts: u64,
    },
    /// The session's estimated spend so far: the shared counter every model
    /// call by any agent in the session adds to. Only the session's own
    /// transcript carries it, one line each time a call changes the figure
    /// (`AgentRegistry::record`), so the file holds the total as of the last
    /// call that reached the disk — including calls made after the session
    /// `.json` was last saved. Folds to no transcript entry.
    ///
    /// The counter is read under the transcript writer's lock, so the lines
    /// land in counter order and the last one is the total; a reader takes the
    /// last.
    Cost(TranscriptCost),
}

/// One line as `TranscriptLog` writes it: a [`Record`]'s own fields, then the
/// time. Readers parse the `Record` alone and ignore `at_ms`, so a line without
/// it, from an older build, folds the same.
#[derive(Serialize)]
pub struct Line<'a> {
    /// The record carried by the line.
    #[serde(flatten)]
    pub record: &'a Record,
    /// Unix time (milliseconds) at which the log was handed the record: for a
    /// coalesced line, its first delta. Wall-clock time, so it can step back
    /// when the clock is set. An event the registry held back has the time it
    /// was released to the log, not the time it happened: a notice that arrived
    /// mid-thought, or a parked call's `ToolEnd` waiting for a later call with
    /// its id (`AgentRegistry::record_parked_tool_end`), possibly much later.
    pub at_ms: u64,
}

/// Micro-dollars in a dollar: [`TranscriptCost`]'s unit.
const MICRO_USD_PER_USD: f64 = 1_000_000.0;

/// The session's spend as a transcript records it (a `Record::Cost` line).
///
/// Whole micro-dollars rather than an `f64`: a decimal float does not always
/// survive a JSON round trip bit for bit, and an integer does. A micro-dollar
/// is far below what any cost display shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TranscriptCost {
    pub cost_micro_usd: u64,
    /// The total is only a floor: some call was unpriced and left out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_partial: bool,
}

impl TranscriptCost {
    /// The record of a total in USD, rounded to the micro-dollar.
    pub fn from_usd(cost_usd: f64, cost_partial: bool) -> Self {
        Self {
            // `as` saturates: a negative or NaN total, which no counter holds,
            // records as zero.
            cost_micro_usd: (cost_usd * MICRO_USD_PER_USD).round() as u64,
            cost_partial,
        }
    }

    /// The recorded total in USD.
    pub fn cost_usd(self) -> f64 {
        self.cost_micro_usd as f64 / MICRO_USD_PER_USD
    }
}

impl Record {
    /// This record as the transcript event the shared reducer expects, if it
    /// carries transcript content — borrowed, not cloned. The read side of the
    /// sub-agent transcript.
    ///
    /// `Start` opens the folded transcript with the task as a user turn
    /// (`Steered`), matching the live path (`delegation/worker.rs` records the prompt as
    /// a `Steered` event before the run). `End` is pure framing and folds to
    /// nothing. `Error` also folds to `None` here, because its notice carries
    /// the [`crate::ERROR_NOTICE_MARKER`] built onto the stored bare
    /// text — an owned `String` that a borrowing event cannot hold — so its
    /// caller folds it separately through `error_notice` (see `fold_lines`).
    pub fn as_transcript(&self) -> Option<crate::TranscriptEvent<'_, crate::PeerIdentity>> {
        use crate::TranscriptEvent;
        match self {
            Record::Start { prompt, .. } => Some(TranscriptEvent::Steered(prompt)),
            Record::Reasoning { text } => Some(TranscriptEvent::Reasoning(text)),
            Record::Text { chunk } => Some(TranscriptEvent::Text(chunk)),
            Record::ToolStart { id, name, args } => {
                Some(TranscriptEvent::ToolStart { id, name, args })
            }
            Record::ToolOutput { id, chunk } => Some(TranscriptEvent::ToolOutput { id, chunk }),
            Record::ToolEnd {
                id,
                name,
                result,
                ok,
            } => Some(TranscriptEvent::ToolEnd {
                id,
                name,
                result,
                ok: *ok,
            }),
            Record::Notice { msg } => Some(TranscriptEvent::Notice(msg)),
            Record::PeerDelivered { sender, text } => {
                Some(TranscriptEvent::PeerDelivered { sender, text })
            }
            Record::PeerRelayed { from, to, text } => {
                Some(TranscriptEvent::PeerRelayed { from, to, text })
            }
            Record::Steered { text } => Some(TranscriptEvent::Steered(text)),
            // The durable `Error` stores the bare failure text; the marker is
            // put on where the record folds into a notice, so replay draws it
            // as an error exactly like the live one. That build is an owned
            // `String`, which a borrowing event cannot hold: the caller
            // (fold_lines) folds this case itself.
            Record::Error { .. } | Record::End { .. } | Record::Cost(_) => None,
        }
    }

    /// Unix timestamp (seconds) of this interaction record, if recorded (`ts > 0`).
    pub fn timestamp(&self) -> Option<u64> {
        match *self {
            Record::Start { ts, .. } | Record::Error { ts, .. } | Record::End { ts, .. }
                if ts > 0 =>
            {
                Some(ts)
            }
            _ => None,
        }
    }
}

/// The notice text a [`Record::Error`] folds to: the stored text with the
/// error marker on it, so replay draws it as an error like the live notice —
/// unless the text already carries the marker, which then keeps just the one.
pub fn error_notice(msg: &str) -> String {
    if msg.starts_with(crate::ERROR_NOTICE_MARKER) {
        msg.to_string()
    } else {
        format!("{}{msg}", crate::ERROR_NOTICE_MARKER)
    }
}

/// Append `next` onto the open streamed record `open`, if they are the same
/// stream. Only the three delta kinds coalesce, and only onto their own kind —
/// [`crate::apply_event`] folds each by pushing onto the entry it already has
/// open, so N consecutive deltas and one record holding their concatenation
/// reconstruct the identical transcript. `ToolOutput` additionally has to match
/// on `id`: two tools' output interleaved into one record would fold onto the
/// wrong call.
///
/// Everything else returns `false` and is therefore a boundary — which covers
/// the ones that matter on their own: reasoning giving way to output (different
/// kinds), and a tool call opening or closing mid-stream.
pub fn merge(open: &mut Record, next: &Record) -> bool {
    match (open, next) {
        (Record::Reasoning { text }, Record::Reasoning { text: more }) => {
            text.push_str(more);
            true
        }
        (Record::Text { chunk }, Record::Text { chunk: more }) => {
            chunk.push_str(more);
            true
        }
        (
            Record::ToolOutput { id, chunk },
            Record::ToolOutput {
                id: next_id,
                chunk: more,
            },
        ) if id == next_id => {
            chunk.push_str(more);
            true
        }
        _ => false,
    }
}

/// The coalesced payload a streamed record carries, for the size threshold.
/// `None` for a record that is not a delta and so is never buffered.
pub fn delta_len(rec: &Record) -> Option<usize> {
    match rec {
        Record::Reasoning { text } => Some(text.len()),
        Record::Text { chunk } | Record::ToolOutput { chunk, .. } => Some(chunk.len()),
        _ => None,
    }
}

/// Fold non-empty JSONL lines into transcript entries: each line is parsed as a
/// [`Record`] (unparseable lines are counted as skipped), and records fold
/// through [`crate::apply_event`], with [`Record::Error`]'s marker applied
/// here. Returns the folded entries, the skipped count, and the last
/// [`TranscriptCost`] seen.
pub fn fold_lines(
    lines: impl Iterator<Item = String>,
) -> (Vec<crate::Entry>, usize, Option<TranscriptCost>) {
    let mut entries = Vec::new();
    let mut skipped = 0usize;
    let mut cost = None;
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Record>(&line) else {
            skipped += 1;
            continue;
        };
        if let Record::Cost(c) = rec {
            cost = Some(c);
            continue;
        }
        // Each record folds through the shared event reducer. `Record::Error`
        // stores bare text that the marker is added to here, so its notice is
        // owned and cannot come out of `as_transcript`.
        if let Record::Error { msg, .. } = &rec {
            let notice = error_notice(msg);
            crate::apply_event::<crate::PeerIdentity>(
                &mut entries,
                &crate::TranscriptEvent::Notice(&notice),
            );
            continue;
        }
        if let Some(ev) = rec.as_transcript() {
            crate::apply_event(&mut entries, &ev);
        }
    }
    (entries, skipped, cost)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_serializes_with_t_tag_and_snake_case() {
        let start = Record::Start {
            model: "m".into(),
            label: "l".into(),
            prompt: "p".into(),
            ts: 0,
        };
        let s = serde_json::to_string(&start).unwrap();
        assert!(s.contains(r#""t":"start""#), "got {s}");
        assert!(!s.contains(r#""ts""#), "zero ts is omitted: {s}");
        // Round-trips.
        assert_eq!(serde_json::from_str::<Record>(&s).unwrap(), start);
        // A log written by an older build carried a `kind` here and no `ts`.
        // Unknown fields are ignored and missing `ts` defaults to 0, so those
        // runs still read back rather than being skipped as unparsable lines.
        let legacy = r#"{"t":"start","model":"m","label":"l","kind":"background","prompt":"p"}"#;
        assert_eq!(serde_json::from_str::<Record>(legacy).unwrap(), start);

        // A tool call keeps its full args on the wire (the whole point of the
        // complete projection).
        let tool = Record::ToolStart {
            id: "t1".into(),
            name: "edit".into(),
            args: r#"{"path":"src/main.rs"}"#.into(),
        };
        let s = serde_json::to_string(&tool).unwrap();
        assert!(s.contains(r#""t":"tool_start""#), "got {s}");
        assert!(s.contains("src/main.rs"), "args survive serialization: {s}");
        assert_eq!(serde_json::from_str::<Record>(&s).unwrap(), tool);

        let end = Record::End {
            status: EndStatus::Panicked,
            bytes: 3,
            ts: 0,
        };
        let s = serde_json::to_string(&end).unwrap();
        assert!(
            s.contains(r#""t":"end""#) && s.contains(r#""status":"panicked""#),
            "got {s}"
        );
        assert!(!s.contains(r#""ts""#), "zero ts is omitted: {s}");
    }

    #[test]
    fn record_timestamps_serialize_nonzero_omit_zero_and_parse_legacy() {
        let start = Record::Start {
            model: "m".into(),
            label: "l".into(),
            prompt: "p".into(),
            ts: 1_700_000_001,
        };
        let s = serde_json::to_string(&start).unwrap();
        assert!(s.contains(r#""ts":1700000001"#), "got {s}");
        assert_eq!(serde_json::from_str::<Record>(&s).unwrap(), start);
        assert_eq!(start.timestamp(), Some(1_700_000_001));

        let err = Record::Error {
            msg: "boom".into(),
            ts: 1_700_000_002,
        };
        let s = serde_json::to_string(&err).unwrap();
        assert!(s.contains(r#""ts":1700000002"#), "got {s}");
        assert_eq!(serde_json::from_str::<Record>(&s).unwrap(), err);
        assert_eq!(err.timestamp(), Some(1_700_000_002));

        let end = Record::End {
            status: EndStatus::Ok,
            bytes: 42,
            ts: 1_700_000_003,
        };
        let s = serde_json::to_string(&end).unwrap();
        assert!(s.contains(r#""ts":1700000003"#), "got {s}");
        assert_eq!(serde_json::from_str::<Record>(&s).unwrap(), end);
        assert_eq!(end.timestamp(), Some(1_700_000_003));

        // Zero timestamps are omitted and report None.
        let err_zero = Record::Error {
            msg: "old".into(),
            ts: 0,
        };
        let s_zero = serde_json::to_string(&err_zero).unwrap();
        assert!(!s_zero.contains(r#""ts""#), "got {s_zero}");
        assert_eq!(err_zero.timestamp(), None);
        let legacy_err = r#"{"t":"error","msg":"old"}"#;
        assert_eq!(
            serde_json::from_str::<Record>(legacy_err).unwrap(),
            err_zero
        );
        let legacy_end = r#"{"t":"end","status":"ok","bytes":0}"#;
        assert_eq!(
            serde_json::from_str::<Record>(legacy_end).unwrap(),
            Record::End {
                status: EndStatus::Ok,
                bytes: 0,
                ts: 0,
            }
        );
        assert_eq!(Record::Text { chunk: "hi".into() }.timestamp(), None);
    }

    /// A `Record` line is a durable contract: every variant, with and without its
    /// optional fields, reads back and writes out byte for byte as the checked-in
    /// lines, so a transcript written by any build stays readable by every other.
    #[test]
    fn record_lines_round_trip_byte_for_byte() {
        let sender = crate::PeerIdentity {
            session_id: "s1".into(),
            session_name: "worker".into(),
            cwd: "/repo".into(),
            agent: "main".into(),
            machine: None,
            fingerprint: None,
            harness: None,
        };
        let full_sender = crate::PeerIdentity {
            machine: Some("box".into()),
            fingerprint: Some("ab12".into()),
            harness: Some(crate::Harness::Claude),
            ..sender.clone()
        };
        let built = [
            Record::Start {
                model: "m".into(),
                label: "l".into(),
                prompt: "p".into(),
                ts: 0,
            },
            Record::Start {
                model: "m".into(),
                label: "l".into(),
                prompt: "p".into(),
                ts: 1_700_000_001,
            },
            Record::Reasoning { text: "hmm".into() },
            Record::Text {
                chunk: "hello \"quoted\" ✓\n".into(),
            },
            Record::ToolStart {
                id: "t1".into(),
                name: "edit".into(),
                args: r#"{"path":"src/main.rs"}"#.into(),
            },
            Record::ToolOutput {
                id: "t1".into(),
                chunk: "out".into(),
            },
            Record::ToolEnd {
                id: "t1".into(),
                name: "edit".into(),
                result: "ok".into(),
                ok: true,
            },
            Record::ToolEnd {
                id: "t2".into(),
                name: "shell".into(),
                result: "boom".into(),
                ok: false,
            },
            Record::Notice {
                msg: "retrying".into(),
            },
            Record::PeerDelivered {
                sender,
                text: "hi".into(),
            },
            Record::PeerDelivered {
                sender: full_sender,
                text: "hi".into(),
            },
            Record::PeerRelayed {
                from: "task#1".into(),
                to: "task#2".into(),
                text: "check line 42".into(),
            },
            Record::Steered {
                text: "stop".into(),
            },
            Record::Error {
                msg: "old".into(),
                ts: 0,
            },
            Record::Error {
                msg: "boom".into(),
                ts: 1_700_000_002,
            },
            Record::End {
                status: EndStatus::Ok,
                bytes: 0,
                ts: 0,
            },
            Record::End {
                status: EndStatus::Failed,
                bytes: 3,
                ts: 1_700_000_003,
            },
            Record::End {
                status: EndStatus::Panicked,
                bytes: 0,
                ts: 0,
            },
            Record::End {
                status: EndStatus::Cancelled,
                bytes: 0,
                ts: 0,
            },
            Record::Cost(TranscriptCost::default()),
            Record::Cost(TranscriptCost::from_usd(0.75, true)),
        ];
        let lines: Vec<&str> = include_str!("golden_records.jsonl").lines().collect();
        assert_eq!(
            lines.len(),
            built.len(),
            "one fixture line per built record"
        );
        for (line, record) in lines.iter().zip(&built) {
            assert_eq!(&serde_json::to_string(record).unwrap(), line);
            let parsed: Record = serde_json::from_str(line).unwrap();
            assert_eq!(&parsed, record);
            assert_eq!(&serde_json::to_string(&parsed).unwrap(), line);
        }
    }
}
