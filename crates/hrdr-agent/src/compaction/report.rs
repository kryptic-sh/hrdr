//! What one compaction did and cost, and the notice that says so.

use hrdr_llm::CompactionReason;

use super::ShrinkStage;

/// What one compaction did, and what it cost.
///
/// The cache figures are the whole point of compacting against the live prefix
/// (see [`Agent::compact`](crate::Agent::compact)) and a cache hit cannot be
/// unit-tested — it needs a real provider and two sequential requests. So the
/// mechanism reports on itself: every compaction puts its cache-read fraction
/// in the transcript, and a run where that stays near zero says the change
/// stopped working on the first compaction rather than at the end of a billing
/// period.
#[derive(Debug, Clone, Copy)]
pub struct CompactionReport {
    /// What triggered this compaction.
    pub reason: CompactionReason,
    /// History length before and after. Equal means nothing was compacted.
    pub before: usize,
    pub after: usize,
    /// Estimated prompt tokens the next turn would send after this
    /// compaction — the compacted system prompt + summary + preserved tail,
    /// plus the `tools[]` block, on the same ~4 bytes/token basis as every
    /// local figure. This is what the context gauge should show once the
    /// history has been rewritten: the previous reading described the
    /// pre-compaction history and must not be kept, and a cleared gauge
    /// claimed the context was empty. `0` on a no-op compaction, which the
    /// frontend ignores (the existing reading is still accurate).
    pub context_after: u32,
    /// Prompt tokens the summarization request was billed for, and how many of
    /// them the provider served from its cache. `None` means the provider
    /// reported no cache figure at all — which is not the same as zero, and
    /// must not be rendered as one.
    pub prompt_tokens: u32,
    pub cached_prompt_tokens: Option<u32>,
    /// The summary's own output tokens — unchanged by prefix caching, and the
    /// honest denominator for "what did this cost".
    pub output_tokens: u32,
    /// Estimated cost of the summarization call, when the model is priced.
    pub cost_usd: Option<f64>,
    /// Which rung of the shrink ladder produced the summary, and how many
    /// requests it took to get there.
    ///
    /// These are what make [`cached_prompt_tokens`](Self::cached_prompt_tokens)
    /// readable. Below [`ShrinkStage::Full`] a near-zero cache fraction is the
    /// shrink working as designed; after a retry a near-total one may be the
    /// identical previous request warming the cache rather than the live
    /// session's prefix matching. Without them the same number means opposite
    /// things and there is no way to tell which.
    pub stage: ShrinkStage,
    pub attempts: usize,
}

impl CompactionReport {
    /// The report for a compaction that had nothing to summarize.
    pub(super) fn nothing_to_do(reason: CompactionReason, messages: usize) -> Self {
        Self {
            reason,
            before: messages,
            after: messages,
            context_after: 0,
            prompt_tokens: 0,
            cached_prompt_tokens: None,
            output_tokens: 0,
            cost_usd: None,
            stage: ShrinkStage::Full,
            attempts: 0,
        }
    }

    /// Whether this compaction actually shrank the history.
    pub fn shrank(&self) -> bool {
        self.after < self.before
    }

    /// The transcript line for this compaction — one renderer for every caller,
    /// so a `/compact`, a proactive pass and an overflow rescue cannot describe
    /// the same numbers in three drifting ways.
    ///
    /// The cost figures describe the summarization request ONLY. Compaction
    /// rewrites the history and refreshes the system prompt, so the turn after
    /// it starts cold no matter what this says.
    pub fn notice(&self) -> String {
        if !self.shrank() {
            return "nothing to compact yet".to_string();
        }
        let mut line = format!(
            "{} {} → {} messages",
            self.reason.as_str(),
            self.before,
            self.after
        );
        // What it took to get the summary, when that was not the plain case —
        // and it is not decoration: each of these changes how the cache
        // fraction below should be read.
        let mut how: Vec<String> = Vec::new();
        if self.attempts > 1 {
            how.push(format!("{} attempts", self.attempts));
        }
        if self.stage.rewrites_the_prompt() {
            how.push(format!("{} stage", self.stage.label()));
        }
        if !how.is_empty() {
            line.push_str(&format!(" · {}", how.join(", ")));
        }
        // Everything past here describes the summarization request and nothing
        // else, so it says so. Unscoped, "90% from cache" reads as a claim about
        // the session — while in fact the turn AFTER a compaction starts cold,
        // because compaction rewrites the history and refreshes the system
        // prompt. The figures are joined by commas rather than the `·` used
        // above, so the scope covers all of them rather than only the first.
        // The scoped block goes on its own line: the clause above can already
        // carry " · 2 attempts · full-history stage", and one long line wraps
        // awkwardly in the transcript.
        line.push('\n');
        line.push_str("summary call: ");
        match self.cached_prompt_tokens {
            Some(cached) if self.prompt_tokens > 0 => {
                let percent = f64::from(cached) / f64::from(self.prompt_tokens) * 100.0;
                line.push_str(&format!(
                    "{} prompt tokens, {percent:.0}% from cache",
                    self.prompt_tokens
                ));
            }
            // Absent and zero mean opposite things, and one of them looks like
            // this whole mechanism failed. Say which it is.
            _ => line.push_str(&format!(
                "{} prompt tokens, cache not reported",
                self.prompt_tokens
            )),
        }
        line.push_str(&format!(", {} output", self.output_tokens));
        if let Some(cost) = self.cost_usd {
            line.push_str(&format!(", ${cost:.4}"));
        }
        line
    }
}
