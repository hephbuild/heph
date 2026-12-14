//! What retrying did to one execute (engine-retry I2, D8, D13).
//!
//! An attempt that fails for a reason its driver marked [`Retryable`] is run
//! again by the engine, under the target's effective [`RetryPolicy`]. Each
//! attempt acquires and releases everything `execute` takes; the
//! [`RetryState`] here is the one thing carried across attempts. It rides a
//! final failure's error chain (an empty-`Display` context, like the failure
//! slot), and a passing run's [`Executed`](crate::engine::execute::Executed),
//! for the events, `ResultEnd` and the failure record to read.

use hplugin::error::Retryable;
use hplugin::retry::{PolicyState, RetryPolicy};
use std::fmt;

/// How retrying ended for one execute: `retry.outcome` in events and
/// `--json`, spelled by [`as_str`](Self::as_str).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryOutcome {
    /// An attempt after the first passed.
    PassedAfterRetry,
    /// The last attempt's failure was not marked retryable.
    NotRetryable,
    /// Retryable, but neither the target nor its driver declares a policy.
    NoPolicy,
    /// Retryable, but a declaration turned retrying off.
    Disabled,
    /// Retryable, and every attempt the policy allows was spent.
    Exhausted,
    /// The attempt timed out and was abandoned: it may still be running, so
    /// it is never retried (I6).
    Abandoned,
    /// The attempt's process group could not be confirmed empty (I6).
    StillRunning,
    /// The request stopped (cancelled, fail-fast) during an attempt or its
    /// backoff (I7).
    Cancelled,
}

impl RetryOutcome {
    /// The outcome as events and `--json` spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PassedAfterRetry => "passed_after_retry",
            Self::NotRetryable => "not_retryable",
            Self::NoPolicy => "no_policy",
            Self::Disabled => "disabled",
            Self::Exhausted => "exhausted",
            Self::Abandoned => "abandoned",
            Self::StillRunning => "still_running",
            Self::Cancelled => "cancelled",
        }
    }
}

impl fmt::Display for RetryOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One attempt of an execute that was retried, or that failed retryably.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptRecord {
    /// Why the attempt was retryable; `None` for an attempt that passed or
    /// failed for good.
    pub retryable: Option<Retryable>,
    /// From admission to the attempt's verdict: the run, not its waits.
    pub duration_ms: u64,
    /// The wait after this attempt, as actually waited; 0 for the last.
    pub backoff_ms: u64,
    /// How long this attempt's admission waited for its resources.
    pub queue_wait_ms: u64,
}

/// The retry state of one execute: the one thing that lives across its
/// attempts (I2). Empty, allocating nothing, until a failure needs it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RetryState {
    /// The effective policy, resolved the first time a retryable failure
    /// needed it (I4); `None` while every attempt passed or failed for good.
    pub policy: Option<RetryPolicy>,
    /// Every attempt run, in order, once one failed retryably. Empty on a
    /// first-try pass and on a failure that was never retryable.
    pub attempts: Vec<AttemptRecord>,
    /// How it ended, once it has.
    pub outcome: Option<RetryOutcome>,
    /// The first attempt's place in the resource pool's queue (D10): every
    /// later attempt is re-admitted in it.
    pub seq: Option<u64>,
}

impl RetryState {
    /// Attempts run so far ("attempt n of M"'s `n` for the latest).
    pub fn count(&self) -> u32 {
        u32::try_from(self.attempts.len())
            .unwrap_or(u32::MAX)
            .max(1)
    }

    /// "Attempt n of M"'s `M`: the first attempt and every retry the
    /// policy allows; 1 before a policy was resolved.
    pub fn max_attempts(&self) -> u32 {
        self.policy.map_or(1, |p| p.max_attempts())
    }

    /// Whether this state says anything a record should carry: a retryable
    /// failure was decided, which every retry needs. A first-try pass and a
    /// failure that was never retryable carry nothing.
    pub fn is_reportable(&self) -> bool {
        self.policy.is_some()
    }

    /// The hint a final failure carries when it was retryable and nothing
    /// asked for retrying it (I4).
    pub fn hint(&self) -> Option<hcore::diagnostic::Hint> {
        if self.outcome != Some(RetryOutcome::NoPolicy) {
            return None;
        }
        let why = self
            .attempts
            .last()
            .and_then(|a| a.retryable.as_ref())
            .map(|r| match r.detail.as_str() {
                "" => format!(" ({})", r.kind),
                detail => format!(" ({}: {detail})", r.kind),
            })
            .unwrap_or_default();
        Some(hcore::diagnostic::Hint::new(
            hcore::diagnostic::HintKind::Other,
            format!(
                "the failure is retryable{why}: `retry = True` on the target turns retrying on"
            ),
        ))
    }
}

/// Empty: it rides a chain as data, never as words (the record reads it
/// typed).
impl fmt::Display for RetryState {
    fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Ok(())
    }
}

impl std::error::Error for RetryState {}

/// What becomes of a failed attempt (D8).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// The request stopped: the execute ends as cancelled, whatever the
    /// attempt's error says (I7).
    Stopped,
    /// The failure is final, for this reason.
    Final(RetryOutcome),
    /// Run another attempt.
    Retry,
}

/// What [`decide`] knows of a failed attempt.
#[derive(Debug)]
pub(crate) struct Failed<'e> {
    /// The request's stop decided the attempt (see `Engine::execute`).
    pub stopped: bool,
    /// The attempt timed out and was abandoned after its grace.
    pub abandoned: bool,
    /// The driver marked its own run error
    /// [`StillRunning`](hplugin::error::StillRunning): it would have been
    /// retryable, but something the run started may still be running (I6).
    pub still_running: bool,
    /// The mark on the driver's own run error, the engine's timeout mark
    /// included; never one from preparing, staging or presenting (I3).
    pub mark: Option<&'e Retryable>,
    /// An interactive `--shell`: never retried.
    pub shell: bool,
}

/// Decide a failed attempt, in the spec's order (D8): stopped, then
/// abandoned or still running, then retryable, then final. The policy is
/// resolved, through `policy`, only when a failure that is or would have been
/// retryable needs it (I4), and once: a still-running attempt resolves it so
/// its record says "attempt n of M" like any other, and is never retried.
pub(crate) fn decide(
    failed: &Failed<'_>,
    state: &mut RetryState,
    policy: impl FnOnce() -> RetryPolicy,
) -> Verdict {
    if failed.stopped {
        return Verdict::Stopped;
    }
    if failed.abandoned {
        return Verdict::Final(RetryOutcome::Abandoned);
    }
    if failed.still_running {
        state.policy.get_or_insert_with(policy);
        return Verdict::Final(RetryOutcome::StillRunning);
    }
    if failed.mark.is_none() || failed.shell {
        return Verdict::Final(RetryOutcome::NotRetryable);
    }
    let policy = *state.policy.get_or_insert_with(policy);
    match policy.state() {
        PolicyState::NoPolicy => Verdict::Final(RetryOutcome::NoPolicy),
        PolicyState::Disabled => Verdict::Final(RetryOutcome::Disabled),
        PolicyState::Enabled if state.count() < policy.max_attempts() => Verdict::Retry,
        PolicyState::Enabled => Verdict::Final(RetryOutcome::Exhausted),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hplugin::error::RetryableKind;
    use hplugin::provider::RetrySpec;

    fn mark() -> Retryable {
        Retryable::new(RetryableKind::HttpStatus, "503")
    }

    fn failed(mark: Option<&Retryable>) -> Failed<'_> {
        Failed {
            stopped: false,
            abandoned: false,
            still_running: false,
            mark,
            shell: false,
        }
    }

    fn enabled(max_retries: u32) -> RetryPolicy {
        let spec = RetrySpec {
            max_retries: Some(max_retries),
            ..RetrySpec::default()
        };
        RetryPolicy::resolve(Some(&spec), None)
    }

    fn record(state: &mut RetryState) {
        state.attempts.push(AttemptRecord {
            retryable: Some(mark()),
            duration_ms: 0,
            backoff_ms: 0,
            queue_wait_ms: 0,
        });
    }

    /// The order is the spec's: a stop wins over an abandoned, retryable
    /// attempt, and an abandoned one over its mark.
    #[test]
    fn decide_order_is_stop_abandoned_retryable_final() {
        let m = mark();
        let mut state = RetryState::default();
        let stopped = Failed {
            stopped: true,
            abandoned: true,
            ..failed(Some(&m))
        };
        assert_eq!(
            decide(&stopped, &mut state, || enabled(3)),
            Verdict::Stopped
        );
        let abandoned = Failed {
            abandoned: true,
            ..failed(Some(&m))
        };
        assert_eq!(
            decide(&abandoned, &mut state, || enabled(3)),
            Verdict::Final(RetryOutcome::Abandoned)
        );
        assert_eq!(
            decide(&failed(None), &mut state, || enabled(3)),
            Verdict::Final(RetryOutcome::NotRetryable)
        );
        assert!(
            state.policy.is_none(),
            "nothing retryable was decided: the policy is never resolved (I4)"
        );
    }

    /// A still-running attempt is final whatever its policy allows (I6), in
    /// the abandoned slot: after a stop, before a mark and the shell. It
    /// resolves the policy, so its record counts against M like any other.
    #[test]
    fn decide_still_running_is_final_in_the_abandoned_slot() {
        let m = mark();
        let still = |stopped, mark| Failed {
            stopped,
            still_running: true,
            ..failed(mark)
        };
        let mut state = RetryState::default();
        assert_eq!(
            decide(&still(true, Some(&m)), &mut state, || unreachable!(
                "a stop resolves nothing"
            )),
            Verdict::Stopped
        );
        record(&mut state);
        assert_eq!(
            decide(&still(false, Some(&m)), &mut state, || enabled(3)),
            Verdict::Final(RetryOutcome::StillRunning),
            "a policy with retries left never retries a still-running attempt"
        );
        assert_eq!(state.max_attempts(), 4, "the policy was resolved");
        assert!(state.is_reportable());
        let mut unmarked = RetryState::default();
        assert_eq!(
            decide(&still(false, None), &mut unmarked, || RetryPolicy::resolve(
                None, None
            )),
            Verdict::Final(RetryOutcome::StillRunning),
            "still running, not `not_retryable` nor `no_policy`"
        );
        let abandoned = Failed {
            abandoned: true,
            ..still(false, None)
        };
        assert_eq!(
            decide(&abandoned, &mut RetryState::default(), || enabled(3)),
            Verdict::Final(RetryOutcome::Abandoned)
        );
    }

    #[test]
    fn decide_shell_never_retries() {
        let m = mark();
        let shell = Failed {
            shell: true,
            ..failed(Some(&m))
        };
        assert_eq!(
            decide(&shell, &mut RetryState::default(), || enabled(3)),
            Verdict::Final(RetryOutcome::NotRetryable)
        );
    }

    #[test]
    fn decide_policy_states() {
        let m = mark();
        let mut none = RetryState::default();
        assert_eq!(
            decide(&failed(Some(&m)), &mut none, || RetryPolicy::resolve(
                None, None
            )),
            Verdict::Final(RetryOutcome::NoPolicy)
        );
        let off = RetrySpec {
            enabled: Some(false),
            ..RetrySpec::default()
        };
        let mut disabled = RetryState::default();
        assert_eq!(
            decide(&failed(Some(&m)), &mut disabled, || RetryPolicy::resolve(
                Some(&off),
                Some(&RetrySpec::default())
            )),
            Verdict::Final(RetryOutcome::Disabled)
        );
    }

    /// `max_retries: 2` is three attempts: the third failing is exhausted.
    #[test]
    fn decide_exhausts_after_max_attempts() {
        let m = mark();
        let mut state = RetryState::default();
        for _ in 0..2 {
            record(&mut state);
            assert_eq!(
                decide(&failed(Some(&m)), &mut state, || enabled(2)),
                Verdict::Retry
            );
        }
        record(&mut state);
        assert_eq!(
            decide(&failed(Some(&m)), &mut state, || unreachable!(
                "resolved once"
            )),
            Verdict::Final(RetryOutcome::Exhausted)
        );
        assert_eq!(state.max_attempts(), 3);
    }

    #[test]
    fn hint_only_without_a_policy() {
        let mut state = RetryState {
            outcome: Some(RetryOutcome::NoPolicy),
            ..RetryState::default()
        };
        record(&mut state);
        let hint = state.hint().expect("a hint");
        assert!(hint.text.contains("`retry = True`"), "{}", hint.text);
        assert!(hint.text.contains("http_status: 503"), "{}", hint.text);
        state.outcome = Some(RetryOutcome::Exhausted);
        assert_eq!(state.hint(), None);
    }
}
