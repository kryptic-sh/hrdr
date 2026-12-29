//! The anti-loop breaker for verbatim repeats of one tool call.

/// Consecutive identical failures after which the exact same call is refused
/// without executing (small models loop on verbatim retries).
const REPEAT_REFUSE_AFTER: u32 = 2;

/// Consecutive identical calls — **whatever their outcome** — after which the
/// model is told it is repeating itself (see [`RepeatGuard`]).
///
/// Three, not two: the second identical call is often a real check rather than a
/// loop (re-`read` a file after editing it, re-run the test that just failed).
/// The third is where the pattern stops being a check — nothing between call two
/// and call three changed the world, so call three cannot learn anything call two
/// didn't. Opencode picked the same number independently (`session/processor.ts`
/// fires on the last 3 tool parts being identical).
const REPEAT_NUDGE_AFTER: u32 = 3;

/// Anti-loop breaker: tracks the last call (tool + raw args), how many times
/// that *exact same* call has been made in a row, and how many of those in a row
/// failed. Any intervening different call resets both counters, so a legitimate
/// `test → edit → test` cycle never trips anything.
///
/// Two failure modes, two answers:
///
/// - **Failing** verbatim retries are refused outright after
///   [`REPEAT_REFUSE_AFTER`] — the call has nothing to offer and small models
///   will retry it forever.
/// - **Succeeding** identical calls are the quieter wedge: `read` the same file,
///   `grep` the same pattern, re-run a `cargo test` that exits 0. Nothing errors,
///   so nothing notices, and the round budget and cost cap drain at full speed.
///   Those get a nudge on the result after [`REPEAT_NUDGE_AFTER`] and nothing
///   more — refusing a call that works would break real work, and hrdr is
///   autonomous, so there is nobody to ask.
#[derive(Default)]
pub(super) struct RepeatGuard {
    key: Option<u64>,
    /// Consecutive calls with `key`, successes included.
    calls: u32,
    /// Consecutive *failures* with `key`; a success zeroes it but keeps `key`.
    failures: u32,
}

fn call_key(name: &str, raw_args: &str) -> u64 {
    use std::hash::{
        Hash,
        Hasher,
    };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    name.hash(&mut h);
    raw_args.hash(&mut h);
    h.finish()
}

impl RepeatGuard {
    /// The refusal message when this call must not run again (it already
    /// failed [`REPEAT_REFUSE_AFTER`]+ times in a row), else `None`.
    pub(super) fn refusal(&self, name: &str, raw_args: &str) -> Option<String> {
        (self.key == Some(call_key(name, raw_args)) && self.failures >= REPEAT_REFUSE_AFTER).then(
            || {
                format!(
                    "refused without running: this exact {name} call already failed {} \
                     times in a row — change the arguments or the approach; if you're \
                     stuck, stop and tell the user what you tried",
                    self.failures
                )
            },
        )
    }

    /// Record a call's outcome; returns the nudge to append to the result the
    /// model sees, when this call is a repeat worth telling it about.
    ///
    /// `repeatable` is the tool's own opt-out (see
    /// [`Tool::repeatable`](hrdr_tools::Tool::repeatable)): a poll answering the
    /// same question until the answer changes is *supposed* to be identical, so
    /// it never earns the success nudge. It still earns the failure nudge —
    /// polling that keeps erroring is a loop whatever the tool.
    pub(super) fn record(
        &mut self,
        name: &str,
        raw_args: &str,
        ok: bool,
        repeatable: bool,
    ) -> Option<String> {
        let k = call_key(name, raw_args);
        if self.key != Some(k) {
            self.key = Some(k);
            self.calls = 1;
            self.failures = u32::from(!ok);
            return None;
        }
        self.calls += 1;
        if !ok {
            self.failures += 1;
            // Gated on the streak length rather than "this is a repeat" so a
            // success in the middle of the streak still costs a full pair of
            // failures before the nudge returns — the same point the refusal
            // arms at.
            return (self.failures >= REPEAT_REFUSE_AFTER).then(|| {
                format!(
                    "\n[note: this exact call has failed {} times in a row — change the input \
                     or approach instead of retrying it verbatim]",
                    self.failures
                )
            });
        }
        self.failures = 0;
        (!repeatable && self.calls >= REPEAT_NUDGE_AFTER).then(|| {
            format!(
                "\n[note: you have now made this exact {name} call {} times in a row. It \
                 succeeded and nothing changed in between, so making it again cannot tell you \
                 anything new — change approach, or stop and report what you have]",
                self.calls
            )
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn repeat_guard_blocks_verbatim_loops_only() {
        // The failure path, asserted end to end: the success-repeat nudge added
        // later shares `RepeatGuard`'s state, and none of this may shift.
        let mut g = super::RepeatGuard::default();
        // First failure: no nudge, no refusal.
        assert!(g.record("edit", "{a}", false, false).is_none());
        assert!(g.refusal("edit", "{a}").is_none());
        // Second identical failure: nudge; third attempt: refused.
        assert!(g.record("edit", "{a}", false, false).is_some());
        assert!(g.refusal("edit", "{a}").is_some());
        // A different call resets the streak — the same call may run again…
        assert!(g.record("bash", "{fix}", true, false).is_none());
        assert!(g.refusal("edit", "{a}").is_none());
        // …so test → edit → test cycles are never blocked.
        assert!(g.record("bash", "{test}", false, false).is_none());
        assert!(g.record("edit", "{fix2}", true, false).is_none());
        assert!(g.refusal("bash", "{test}").is_none());
        // Success of the previously failing call clears it too.
        assert!(g.record("edit", "{a}", false, false).is_none());
        assert!(g.record("edit", "{a}", true, false).is_none());
        assert!(g.refusal("edit", "{a}").is_none());
        // …and the failure *after* that success starts a fresh streak: one
        // failure is not a loop, so no nudge and no refusal yet.
        assert!(g.record("edit", "{a}", false, false).is_none());
        assert!(g.refusal("edit", "{a}").is_none());
        // Different args = different call.
        assert!(g.record("edit", "{x}", false, false).is_none());
        assert!(g.record("edit", "{y}", false, false).is_none());
        assert!(g.refusal("edit", "{y}").is_none());
        // Escalation still counts up, and the nudge still names the count.
        assert!(g.record("edit", "{y}", false, false).unwrap().contains('2'));
        assert!(g.record("edit", "{y}", false, false).unwrap().contains('3'));
    }

    /// The call that *works* every time and gets nowhere: three identical
    /// `read`s of the same file, or a `cargo test` re-run that keeps exiting 0.
    /// `RepeatGuard` used to reset on success, so only the round *count* cap
    /// noticed — by which point the whole cost cap could be spent too.
    #[test]
    fn repeat_guard_nudges_a_succeeding_call_that_goes_nowhere() {
        let mut g = super::RepeatGuard::default();
        // Two identical succeeding calls stay quiet: a re-read after an edit is
        // a real check, not a loop.
        assert!(g.record("read", "{p}", true, false).is_none());
        assert!(g.record("read", "{p}", true, false).is_none());
        // The third earns the nudge, and every one after it escalates.
        let nudge = g.record("read", "{p}", true, false).unwrap();
        assert!(nudge.contains("3 times in a row"), "{nudge}");
        assert!(nudge.contains("read"), "{nudge}");
        assert!(g.record("read", "{p}", true, false).unwrap().contains('4'));
        // A succeeding repeat is never refused — only failures are.
        assert!(g.refusal("read", "{p}").is_none());
        // Any intervening different call resets the streak.
        assert!(g.record("grep", "{q}", true, false).is_none());
        assert!(g.record("read", "{p}", true, false).is_none());
        assert!(g.record("read", "{p}", true, false).is_none());
    }
}
