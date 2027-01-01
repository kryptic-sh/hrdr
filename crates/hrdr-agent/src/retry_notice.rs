//! The retry an agent is waiting out: what it announced, and how a frontend
//! counts that wait down.
//!
//! One wording for every frontend. `AgentEvent::Retry` carries these fields,
//! a frontend that prints lines shows [`RetryNotice::message`], and one with a
//! ticking row shows [`RetryNotice::countdown`] as the wait runs out — nothing
//! else spells "retrying in …" out.

use std::time::{
    Duration,
    Instant,
};

use hrdr_llm::RetryAttempt;

/// One retry an agent is waiting out: what failed, how long it waits, and
/// which attempt comes next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryNotice {
    /// What failed, in a few words: `rate limited (HTTP 429)`,
    /// `network error at http://127.0.0.1:8080/v1`, `stream interrupted`.
    pub cause: String,
    /// The whole wait the agent announced; the retry is attempted when it ends.
    pub delay: Duration,
    /// 1-based number of the attempt this retry is about to make: `2` for the
    /// first retry, `max_attempts` for the last one the budget allows.
    pub attempt: usize,
    /// The whole attempt budget, so the line can say `2/10`.
    pub max_attempts: usize,
}

impl RetryNotice {
    /// The retry a [`RetryBudget`](hrdr_llm::RetryBudget) has just decided to
    /// wait out, caused by `cause`.
    pub fn new(cause: impl Into<String>, attempt: RetryAttempt) -> Self {
        Self {
            cause: cause.into(),
            delay: attempt.delay,
            attempt: attempt.attempt,
            max_attempts: attempt.max_attempts,
        }
    }

    /// The line for a frontend with no clock: the whole announced wait.
    pub fn message(&self) -> String {
        format!(
            "{} — retrying in {} (attempt {}/{})",
            self.cause,
            delay_label(self.delay),
            self.attempt,
            self.max_attempts
        )
    }

    /// The same line with `remaining` of the wait left — what a frontend that
    /// counts down draws as its clock moves.
    pub fn countdown(&self, remaining: Duration) -> String {
        format!("{} — {}", self.cause, self.wait_label(remaining))
    }

    /// The wait alone, without what failed: what a narrow row keeps once the
    /// cause has to go.
    pub fn wait_label(&self, remaining: Duration) -> String {
        format!(
            "retrying in {} (attempt {}/{})",
            countdown_label(remaining),
            self.attempt,
            self.max_attempts
        )
    }
}

/// A retry an agent announced, held by a frontend that counts the wait down on
/// its own clock.
///
/// The wait began when the agent recorded the event, so the state carries that
/// moment instead of a remaining count nothing would refresh: every read
/// subtracts it from the clock the caller passes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryWait {
    /// What the agent announced.
    pub notice: RetryNotice,
    /// When the wait began, on this process's monotonic clock.
    pub started: Instant,
}

impl RetryWait {
    /// The wait still to run at `now`, saturating at zero once the announced
    /// wait has elapsed.
    pub fn remaining(&self, now: Instant) -> Duration {
        self.notice
            .delay
            .saturating_sub(now.saturating_duration_since(self.started))
    }
}

/// The announced wait on a line that is not counting down: whole seconds, as
/// the backoff schedule is written, or [`format_duration`]'s milliseconds below
/// one second, so a server's sub-second hint (`250ms`, `0.4s`) does not read as
/// `0s`.
fn delay_label(delay: Duration) -> String {
    if delay < Duration::from_secs(1) {
        crate::turn_loop::format_duration(delay)
    } else {
        format!("{:.0}s", delay.as_secs_f64())
    }
}

/// A wait left on a countdown, in whole seconds rounded up: a ticking row reads
/// `31s` … `1s` and never flickers through milliseconds in its last second.
fn countdown_label(remaining: Duration) -> String {
    let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
    format!("{seconds}s")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(delay: Duration) -> RetryNotice {
        RetryNotice::new(
            "rate limited (HTTP 429)",
            RetryAttempt {
                delay,
                attempt: 2,
                max_attempts: 10,
            },
        )
    }

    /// The line for a frontend with no clock is the one a retry always printed:
    /// the whole announced wait, in milliseconds below a second so a sub-second
    /// hint does not read as `0s`.
    #[test]
    fn a_retry_line_names_the_whole_wait_it_was_announced_with() {
        let ms = Duration::from_millis;
        assert_eq!(
            notice(ms(250)).message(),
            "rate limited (HTTP 429) — retrying in 250ms (attempt 2/10)"
        );
        assert_eq!(
            notice(ms(5_312)).message(),
            "rate limited (HTTP 429) — retrying in 5s (attempt 2/10)"
        );
        assert_eq!(
            notice(Duration::from_secs(60)).message(),
            "rate limited (HTTP 429) — retrying in 60s (attempt 2/10)"
        );
    }

    /// Counting down is a read of the clock, not a value stored once: the same
    /// wait reads shorter the later it is asked, and never goes below zero.
    #[test]
    fn the_wait_reads_shorter_as_the_clock_moves_and_stops_at_zero() {
        let t0 = Instant::now();
        let wait = RetryWait {
            notice: notice(Duration::from_secs(31)),
            started: t0,
        };
        for (elapsed, left) in [(0, 31), (1, 30), (19, 12), (30, 1), (31, 0), (90, 0)] {
            assert_eq!(
                wait.remaining(t0 + Duration::from_secs(elapsed)),
                Duration::from_secs(left),
                "after {elapsed}s"
            );
        }
    }

    /// The countdown reads whole seconds rounded up, so a row showing `31s`
    /// holds that second and the last one reads `1s` rather than flickering
    /// through milliseconds. The wait alone drops what failed.
    #[test]
    fn a_countdown_reads_whole_seconds_rounded_up() {
        let wait = notice(Duration::from_secs(31));
        let ms = Duration::from_millis;
        for (left_ms, expected) in [
            (
                31_000u64,
                "rate limited (HTTP 429) — retrying in 31s (attempt 2/10)",
            ),
            (
                30_001,
                "rate limited (HTTP 429) — retrying in 31s (attempt 2/10)",
            ),
            (
                29_999,
                "rate limited (HTTP 429) — retrying in 30s (attempt 2/10)",
            ),
            (
                12_000,
                "rate limited (HTTP 429) — retrying in 12s (attempt 2/10)",
            ),
            (
                400,
                "rate limited (HTTP 429) — retrying in 1s (attempt 2/10)",
            ),
        ] {
            assert_eq!(wait.countdown(ms(left_ms)), expected, "{left_ms}ms left");
        }
        assert_eq!(
            wait.wait_label(ms(11_500)),
            "retrying in 12s (attempt 2/10)",
            "the wait alone stays readable when the row is too narrow for the cause"
        );
    }
}
