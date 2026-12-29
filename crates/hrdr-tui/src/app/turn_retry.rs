//! Starting a failed turn again, on the history as it stands, when the provider
//! was at fault: after growing pauses, or once the main agent has switched.
//!
//! Every wake-up puts its message into the history before the request, so a
//! failed turn leaves the message there and nobody to answer it.

use std::time::{
    Duration,
    Instant,
    SystemTime,
    UNIX_EPOCH,
};

use hrdr_agent::hub::{
    HUB_FAILED_TURN_NOTE_PREFIX,
    HubRunState,
};
use hrdr_agent::{
    FailedTurn,
    TurnFailure,
};

use super::{
    App,
    Entry,
};

/// The pauses after the first failures in a row; [`LONGEST_PAUSE`] after that.
/// The client has retried for minutes by then where retrying at once can help.
const FIRST_PAUSES: [Duration; 3] = [
    Duration::from_secs(5 * 60),
    Duration::from_secs(10 * 60),
    Duration::from_secs(20 * 60),
];

const LONGEST_PAUSE: Duration = Duration::from_secs(30 * 60);

/// How often in a row the timer starts a turn that never finishes. Each try costs a
/// request with the whole history, or ten where the client retries, or several where
/// the model answers some of them.
const MAX_TRIES: u32 = 12;

/// The failed turns since the last success, a message from the user, a stop or a
/// switch, and when the next try is due.
#[derive(Default)]
pub(super) struct TurnRetry {
    failures: Option<Failures>,
    /// Whether the running turn started with no switch under way, so on the agent as
    /// it was before any switch that ends meanwhile.
    before_switch: bool,
    /// A switch landed after that turn had let go of the agent, but before its end was
    /// handled. A failure it reports then is of the agent that was left.
    switched_early: bool,
}

struct Failures {
    /// Why the last one failed.
    last: TurnFailure,
    /// How many turns failed, for whatever reason. Only told to the user.
    attempts: u32,
    /// How many of those the timer has started. An answered request does not reset it:
    /// a turn that gets one on every try and then fails would never end.
    tries: u32,
    /// Whether the user has been told that the timer has given up.
    end_told: bool,
    /// `None` when the last turn failed for another reason, or the model has
    /// answered a request since.
    outage: Option<Outage>,
    due: Option<Instant>,
}

/// An unbroken run of the provider's failures, which the pauses go by.
struct Outage {
    failures: usize,
}

impl Outage {
    /// The pause after its last failure.
    fn pause(&self) -> Duration {
        FIRST_PAUSES
            .get(self.failures.saturating_sub(1))
            .copied()
            .unwrap_or(LONGEST_PAUSE)
    }
}

impl TurnRetry {
    /// A turn failed at `now`. Returns the pause until it is tried again, `None`
    /// when time alone does not start it.
    fn failed(&mut self, now: Instant, failure: TurnFailure) -> Option<Duration> {
        self.before_switch = false;
        let failures = self.failures.get_or_insert(Failures {
            last: failure,
            attempts: 0,
            tries: 0,
            end_told: false,
            outage: None,
            due: None,
        });
        failures.last = failure;
        failures.attempts += 1;
        if failure != TurnFailure::Provider {
            failures.outage = None;
            failures.due = None;
            return None;
        }
        let outage = failures.outage.get_or_insert(Outage { failures: 0 });
        outage.failures += 1;
        let pause = (failures.tries < MAX_TRIES).then(|| outage.pause());
        failures.due = pause.map(|pause| now + pause);
        pause
    }

    /// Forget the failures: what follows is a new attempt.
    fn clear(&mut self) {
        self.failures = None;
        self.switched_early = false;
    }

    /// A turn started, whoever asked for it. The failures still count.
    fn started(&mut self, switch_in_flight: bool) {
        self.before_switch = !switch_in_flight;
        self.switched_early = false;
        if let Some(failures) = &mut self.failures {
            failures.due = None;
        }
    }

    /// The timer starts the turn.
    fn tried(&mut self) {
        if let Some(failures) = &mut self.failures {
            failures.tries += 1;
        }
    }

    /// The model answered a request, so the provider is back, however the turn ends.
    fn answered(&mut self) {
        if let Some(failures) = &mut self.failures {
            failures.outage = None;
        }
    }

    /// The agent switched: count anew, and try once at `now` a turn that a provider
    /// or a key failed.
    fn switched(&mut self, now: Instant) {
        self.failures = self
            .failures
            .take()
            .filter(|failures| failures.last != TurnFailure::Other)
            .map(|failures| Failures {
                attempts: 0,
                tries: 0,
                end_told: false,
                outage: None,
                due: Some(now),
                ..failures
            });
    }

    /// Put off a try that is due by `now`. Returns its new pause, `None` when there is
    /// no such try.
    fn postpone_overdue(&mut self, now: Instant) -> Option<Duration> {
        let failures = self.failures.as_mut()?;
        failures.due.filter(|due| *due <= now)?;
        let pause = failures
            .outage
            .as_ref()
            .map_or(FIRST_PAUSES[0], Outage::pause);
        failures.due = Some(now + pause);
        Some(pause)
    }

    fn due(&self) -> Option<Instant> {
        self.failures.as_ref()?.due
    }

    /// Whether to say that the timer has given up. Once: a turn that an event starts
    /// later can fail as well.
    fn tell_end(&mut self) -> bool {
        self.failures
            .as_mut()
            .is_some_and(|failures| !std::mem::replace(&mut failures.end_told, true))
    }

    fn attempts(&self) -> u32 {
        self.failures
            .as_ref()
            .map_or(0, |failures| failures.attempts)
    }

    /// Why the last turn failed, when the provider or the key was at fault.
    fn waits_for(&self) -> Option<TurnFailure> {
        self.failures
            .as_ref()
            .map(|failures| failures.last)
            .filter(|failure| *failure != TurnFailure::Other)
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

impl App {
    /// The turn that just ended failed: record it, and arm the next try where one
    /// can help. Before the turn-end save, which writes the record.
    pub(super) fn note_turn_failed(&mut self, error: &str, failure: TurnFailure) {
        let pause = self.turn_retry.failed(Instant::now(), failure);
        let failed_at_ms = unix_ms();
        self.state_mut().failed_turn = Some(FailedTurn {
            error: error.to_string(),
            failed_at_ms,
            attempts: self.turn_retry.attempts(),
            next_try_at_ms: pause.map(|pause| failed_at_ms + pause.as_millis() as u64),
        });
        if std::mem::take(&mut self.turn_retry.switched_early) {
            // What would be said below is done already.
            self.retry_turn_after_switch();
            return;
        }
        match failure {
            TurnFailure::Provider if pause.is_none() && self.turn_retry.tell_end() => {
                self.push_entry(Entry::system(format!(
                    "This turn was tried again {MAX_TRIES} times and never finished, so the timer \
                     no longer starts it. A message, an event or a model switch does."
                )));
            }
            TurnFailure::Credentials => self.push_entry(Entry::system(
                "The key or login was refused. `/login` or a switch of the model starts this turn \
                 again.",
            )),
            TurnFailure::Provider | TurnFailure::Other => {}
        }
    }

    /// The turn that just ended succeeded.
    pub(super) fn note_turn_succeeded(&mut self) {
        self.turn_retry.clear();
        self.state_mut().failed_turn = None;
    }

    /// The model answered a request of the main agent.
    pub(super) fn note_model_answered(&mut self) {
        self.turn_retry.answered();
    }

    /// A turn is starting, so none is due.
    pub(super) fn note_turn_started(&mut self) {
        let switch_in_flight = self.switch_in_flight();
        self.turn_retry.started(switch_in_flight);
        self.unset_next_try();
    }

    /// Forget the failed turns and what is due: the user took over, or the session
    /// is being left. The record of the failure stays in the file.
    pub(super) fn forget_failed_turns(&mut self) {
        self.turn_retry.clear();
        if self.unset_next_try() && self.state().id.is_some() {
            self.enqueue_save();
        }
        self.withdraw_failed_turn_note();
    }

    /// Forget the failed turns with the session they belong to, whose state is about
    /// to be replaced.
    pub(super) fn drop_turn_retry(&mut self) {
        self.turn_retry.clear();
    }

    /// The user stops what holds the failed turn back. A stop starts nothing, so a try
    /// whose time has passed meanwhile gets a new pause.
    pub(super) fn postpone_overdue_retry(&mut self) {
        let Some(pause) = self.turn_retry.postpone_overdue(Instant::now()) else {
            return;
        };
        if let Some(failed) = &mut self.state_mut().failed_turn {
            failed.next_try_at_ms = Some(unix_ms() + pause.as_millis() as u64);
        }
        if self.state().id.is_some() {
            self.enqueue_save();
        }
    }

    /// Let the time of the next try have passed.
    #[cfg(test)]
    pub(super) fn pass_the_next_try_for_test(&mut self) {
        let failures = self
            .turn_retry
            .failures
            .as_mut()
            .expect("a failed turn waits");
        failures.due = Some(Instant::now());
        self.state_mut()
            .failed_turn
            .as_mut()
            .unwrap()
            .next_try_at_ms = Some(1);
    }

    /// Whether the saved record named a next try, which it no longer does.
    fn unset_next_try(&mut self) -> bool {
        self.state_mut()
            .failed_turn
            .as_mut()
            .and_then(|failed| failed.next_try_at_ms.take())
            .is_some()
    }

    /// The main agent runs on another model or key: try the failed turn once, unless
    /// the new agent would be sent nothing. The record stays then, as nothing was
    /// answered.
    pub(super) fn retry_turn_after_switch(&mut self) {
        if self.turn_unsettled() && self.turn_retry.before_switch {
            self.turn_retry.switched_early = true;
            return;
        }
        // The switch has released the agent. Should something else hold it, the turn
        // is tried: only an ACP agent can be sent nothing.
        let answers = self
            .agent
            .try_lock()
            .is_none_or(|agent| agent.answers_without_a_message());
        if answers {
            self.turn_retry.switched(Instant::now());
        } else {
            self.forget_failed_turns();
        }
        // The file names the time of before the switch.
        if self.unset_next_try() && self.state().id.is_some() {
            self.enqueue_save();
        }
    }

    /// Whether a failed turn is going to be started again by itself.
    pub(crate) fn turn_retry_armed(&self) -> bool {
        self.turn_retry.due().is_some()
    }

    /// Whether the last turn failed on the provider or the key and nothing has
    /// changed since: what hrdr would ask the model on its own account waits.
    pub(crate) fn waits_for_provider(&self) -> bool {
        self.turn_retry.waits_for().is_some()
    }

    /// Leave the failed turn alone, on the timer or not: a later switch does not
    /// start it either. `false` when none waits.
    pub(super) fn stop_turn_retry(&mut self) -> bool {
        if !self.waits_for_provider() {
            return false;
        }
        self.forget_failed_turns();
        self.push_entry(Entry::system("The failed turn is not tried again."));
        true
    }

    /// Whether something holds a due try back. A message or a queued command that
    /// waits starts the turn itself, and a switch decides what the turn runs on. A
    /// running `!command` starts none, so it holds nothing.
    fn turn_retry_blocked(&self) -> bool {
        self.running()
            || self.compacting()
            || self.turn_handle.is_some()
            || self.flush_in_flight
            || self.should_quit
            || !self.mailbox.is_empty()
            || self.queued_commands() > 0
            || self.held_startup_input.is_some()
            || self.choice_open()
            || self.switch_in_flight()
    }

    /// Whether the user is asked for something that is refused while a turn runs, or
    /// comes too late for it: a session, a model, an effort or a login, or how to
    /// resume.
    fn choice_open(&self) -> bool {
        self.pending_jailed_resume.is_some()
            || self.pending_fork.is_some()
            || self.session_selector.is_some()
            || self.model_selector.is_some()
            || self.effort_selector.is_some()
            || self.login_modal.is_some()
    }

    /// Start the failed turn again once it is due.
    pub(crate) fn maybe_retry_turn_at(&mut self, now: Instant) {
        if self.turn_retry_deadline().is_some_and(|due| due <= now) {
            self.turn_retry.tried();
            self.launch_turn();
        }
    }

    /// When the run loop has to wake for the next try. Not while something holds it
    /// back: a time that has passed would wake the loop again at once.
    pub(crate) fn turn_retry_deadline(&self) -> Option<Instant> {
        self.turn_retry.due().filter(|_| !self.turn_retry_blocked())
    }

    /// When the next try is, in local time.
    fn next_try_at(&self) -> Option<jiff::ZonedDateTime> {
        let at_ms = self.state().failed_turn.as_ref()?.next_try_at_ms?;
        let at = jiff::Timestamp::from_millisecond(i64::try_from(at_ms).ok()?).ok()?;
        Some(at.to_zoned_datetime(jiff::tz::TimeZone::system()))
    }

    /// What the hub is told while a failed turn waits. With the UTC offset, as the
    /// page may be read in another time zone.
    pub(super) fn failed_turn_note(&self) -> Option<String> {
        // A flush is idle only until it starts the next turn.
        if self.current_hub_run_state() != HubRunState::Idle || self.flush_in_flight {
            return None;
        }
        let failure = self.turn_retry.waits_for()?;
        let what = if self.turn_retry_armed() {
            self.next_try_at().map_or_else(
                // A switch made it due at once, and something still holds it.
                || "about to be tried again".to_string(),
                |at| at.strftime("next try %H:%M (UTC%:z)").to_string(),
            )
        } else {
            match failure {
                TurnFailure::Credentials => "waits for /login or another model",
                TurnFailure::Provider | TurnFailure::Other => "not tried again by itself",
            }
            .to_string()
        };
        Some(format!("{HUB_FAILED_TURN_NOTE_PREFIX} {what}"))
    }

    /// What the screen says while a failed turn waits.
    pub(crate) fn turn_retry_label(&self) -> Option<String> {
        if self.running() || self.compacting() {
            return None;
        }
        let failure = self.turn_retry.waits_for()?;
        if self.turn_retry_armed() {
            return Some(self.next_try_at().map_or_else(
                // A switch made it due at once, and something still holds it.
                || "Turn failed · about to be tried again".to_string(),
                |at| {
                    // Esc is for a running `!command` first.
                    let stop = if self.user_command_running() {
                        ""
                    } else {
                        " · Esc twice stops it"
                    };
                    format!("Turn failed · next try {}{stop}", at.strftime("%H:%M"))
                },
            ));
        }
        Some(
            match failure {
                TurnFailure::Credentials => "Turn failed · /login or /model tries it again",
                TurnFailure::Provider | TurnFailure::Other => {
                    "Turn failed · not tried again by itself"
                }
            }
            .to_string(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    /// Fail at `now` and let the timer start the next try. Returns the pause before it,
    /// `None` when there is none.
    fn fail_and_try(retry: &mut TurnRetry, now: &mut Instant) -> Option<u64> {
        let pause = retry.failed(*now, TurnFailure::Provider)?;
        assert_eq!(retry.due(), Some(*now + pause));
        *now += pause;
        retry.tried();
        retry.started(false);
        Some(pause.as_secs() / 60)
    }

    #[test]
    fn the_pauses_grow_and_the_timer_ends_after_twelve_tries() {
        let mut retry = TurnRetry::default();
        let mut now = Instant::now();
        let pauses: Vec<u64> = std::iter::from_fn(|| fail_and_try(&mut retry, &mut now))
            .take(100)
            .collect();
        assert_eq!(pauses, [5, 10, 20, 30, 30, 30, 30, 30, 30, 30, 30, 30]);

        // An event may still start a turn. Its failure arms nothing either.
        assert_eq!(retry.failed(now, TurnFailure::Provider), None);
        assert_eq!(retry.waits_for(), Some(TurnFailure::Provider));
        // A turn that finishes, a message from the user and a stop all clear it.
        retry.clear();
        assert_eq!(
            retry.failed(now, TurnFailure::Provider),
            Some(5 * MINUTE),
            "it counts anew after that"
        );
    }

    #[test]
    fn an_answered_request_does_not_reset_the_tries() {
        let mut retry = TurnRetry::default();
        let mut now = Instant::now();
        let mut pauses = Vec::new();
        while let Some(pause) = fail_and_try(&mut retry, &mut now) {
            retry.answered();
            pauses.push(pause);
            assert!(pauses.len() < 100, "it ends");
        }
        assert_eq!(pauses, [5; MAX_TRIES as usize]);
    }

    #[test]
    fn only_the_timers_own_tries_count() {
        let mut retry = TurnRetry::default();
        let now = Instant::now();
        for _ in 0..100 {
            // An event started it.
            retry.started(false);
            assert!(retry.failed(now, TurnFailure::Provider).is_some());
        }
        assert_eq!(retry.attempts(), 100);
    }

    #[test]
    fn a_failure_of_another_kind_does_not_reset_the_tries_but_a_switch_does() {
        let mut retry = TurnRetry::default();
        let mut now = Instant::now();
        while fail_and_try(&mut retry, &mut now).is_some() {
            retry.failed(now, TurnFailure::Other);
            retry.started(false);
        }
        assert_eq!(retry.failures.as_ref().unwrap().tries, MAX_TRIES);
        retry.switched(now);
        assert_eq!(retry.due(), Some(now));
        assert!(retry.failed(now, TurnFailure::Provider).is_some());
    }

    #[test]
    fn only_a_providers_failure_arms_the_timer() {
        let now = Instant::now();
        for failure in [TurnFailure::Credentials, TurnFailure::Other] {
            let mut retry = TurnRetry::default();
            assert!(retry.failed(now, TurnFailure::Provider).is_some());
            assert_eq!(retry.failed(now, failure), None, "{failure:?}");
            assert_eq!(retry.due(), None, "the earlier time is gone: {failure:?}");
        }
    }

    #[test]
    fn an_answer_ends_the_outage_also_when_the_turn_fails_later() {
        let mut retry = TurnRetry::default();
        let first = Instant::now();
        retry.failed(first, TurnFailure::Provider);
        retry.started(false);
        retry.answered();
        assert_eq!(
            retry.failed(first + 60 * MINUTE, TurnFailure::Provider),
            Some(5 * MINUTE),
            "good requests are no outage"
        );
        assert_eq!(retry.attempts(), 2, "no turn has succeeded yet");
    }

    #[test]
    fn only_the_providers_failures_make_an_outage() {
        for failure in [TurnFailure::Other, TurnFailure::Credentials] {
            let mut retry = TurnRetry::default();
            let first = Instant::now();
            retry.failed(first, TurnFailure::Provider);
            retry.failed(first, failure);
            assert_eq!(
                retry.failed(first + 60 * MINUTE, TurnFailure::Provider),
                Some(5 * MINUTE),
                "{failure:?}"
            );
            assert_eq!(retry.attempts(), 3);
        }
    }

    #[test]
    fn only_a_try_whose_time_has_passed_is_put_off_by_the_same_pause() {
        let now = Instant::now();
        let mut retry = TurnRetry::default();
        assert_eq!(retry.postpone_overdue(now), None);
        retry.failed(now, TurnFailure::Provider);
        retry.failed(now, TurnFailure::Provider);
        assert_eq!(retry.postpone_overdue(now), None, "not due yet");
        assert_eq!(retry.due(), Some(now + 10 * MINUTE));
        let late = now + 15 * MINUTE;
        assert_eq!(retry.postpone_overdue(late), Some(10 * MINUTE));
        assert_eq!(retry.due(), Some(late + 10 * MINUTE));
        assert_eq!(
            retry.failed(late, TurnFailure::Provider),
            Some(20 * MINUTE),
            "and is no failure"
        );
    }

    #[test]
    fn a_turn_that_starts_keeps_the_count() {
        let mut retry = TurnRetry::default();
        let now = Instant::now();
        retry.failed(now, TurnFailure::Provider);
        retry.started(false);
        assert_eq!(retry.due(), None);
        assert_eq!(retry.failed(now, TurnFailure::Provider), Some(10 * MINUTE));
    }

    #[test]
    fn a_switch_tries_once_what_a_provider_or_a_key_failed() {
        let now = Instant::now();
        for (failure, due) in [
            (TurnFailure::Provider, Some(now)),
            (TurnFailure::Credentials, Some(now)),
            (TurnFailure::Other, None),
        ] {
            let mut retry = TurnRetry::default();
            retry.failed(now, failure);
            retry.switched(now);
            assert_eq!(retry.due(), due, "{failure:?}");
        }
        let mut healthy = TurnRetry::default();
        healthy.switched(now);
        assert_eq!(healthy.due(), None, "nothing to try");
    }
}
