//! The events the transcript reducer folds.

/// One event that shapes a transcript, borrowed from whatever produced it (a
/// live agent's event, or a record read back from a log), so folding it copies
/// only what lands in an [`crate::Entry`].
///
/// `S` is the sender of a peer delivery. The reducer never reads it; it is
/// carried so the event says everything its producer did.
#[derive(Debug)]
pub enum TranscriptEvent<'a, S> {
    /// A streamed delta of model "thinking" (reasoning channel).
    Reasoning(&'a str),
    /// A streamed delta of assistant text.
    Text(&'a str),
    /// A tool call is about to run.
    ToolStart {
        id: &'a str,
        name: &'a str,
        args: &'a str,
    },
    /// A chunk of live output streamed by a running tool.
    ToolOutput { id: &'a str, chunk: &'a str },
    /// A tool call finished.
    ToolEnd {
        id: &'a str,
        name: &'a str,
        result: &'a str,
        ok: bool,
    },
    /// An out-of-band notice from the agent, shown as a system line.
    Notice(&'a str),
    /// A peer message delivered into the model's context.
    PeerDelivered { sender: &'a S, text: &'a str },
    /// A relayed peer message observed on this agent's transcript.
    PeerRelayed {
        from: &'a str,
        to: &'a str,
        text: &'a str,
    },
    /// A steering message delivered into the conversation, shown as a user turn.
    Steered(&'a str),
}
