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
    /// Why an attempt that would have been retried was not: its driver's
    /// [`StillRunning`](hplugin::error::StillRunning) detail (I6). The
    /// attempt's `detail` in records, events and `--json`.
    pub still_running: Option<String>,
    /// From admission to the attempt's verdict: the run, not its waits.
    pub duration_ms: u64,
    /// The wait after this attempt, as actually waited; 0 for the last.
    pub backoff_ms: u64,
    /// How long this attempt's admission waited for its resources.
    pub queue_wait_ms: u64,
    /// Where the attempt's output starts in the run's log, in bytes: in the
    /// failure slot's `log.txt` once a final failure filled it (which may
    /// have dropped part of an earlier attempt, D9), in the live log (`heph
    /// log`) otherwise. `None` for a run with no live log (`--shell`,
    /// credential material).
    pub log_offset: Option<u64>,
}

/// The line that closes a retried attempt in the run's log (D9), fixed and
/// golden-tested: `── attempt n of M: <kind>: <detail> ──`, `M` counting
/// the first attempt and every retry the policy allows. An empty detail
/// leaves out its `: `; a detail is one line, so a line break or other
/// control character in it reads as a space, and it is cut at
/// [`HEADER_DETAIL_CAP`] bytes.
pub(crate) fn attempt_header(n: u32, max_attempts: u32, mark: &Retryable) -> String {
    let mut detail: String = mark
        .detail
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if detail.len() > HEADER_DETAIL_CAP {
        let mut cut = HEADER_DETAIL_CAP;
        while !detail.is_char_boundary(cut) {
            cut = cut.saturating_sub(1);
        }
        detail.truncate(cut);
        detail.push('…');
    }
    let detail = detail.trim();
    if detail.is_empty() {
        format!("── attempt {n} of {max_attempts}: {} ──\n", mark.kind)
    } else {
        format!(
            "── attempt {n} of {max_attempts}: {}: {detail} ──\n",
            mark.kind
        )
    }
}

/// The most of a detail an attempt header shows, in bytes.
pub(crate) const HEADER_DETAIL_CAP: usize = 512;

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

    /// What records, events and `--json` say of it (D13): plain strings,
    /// every attempt run, oldest first. The record's bound trims them
    /// (`failure_record::bound`); this keeps them whole.
    pub fn data(&self) -> hcore::failure::RetryData {
        hcore::failure::RetryData {
            outcome: self
                .outcome
                .map_or_else(String::new, |o| o.as_str().to_owned()),
            attempts: u32::try_from(self.attempts.len()).unwrap_or(u32::MAX),
            max_attempts: self.max_attempts(),
            attempts_detail: self
                .attempts
                .iter()
                .map(|a| hcore::failure::AttemptData {
                    kind: a.retryable.as_ref().map(|r| r.kind.as_str().to_owned()),
                    detail: match (&a.retryable, &a.still_running) {
                        (Some(r), _) => r.detail.clone(),
                        (None, Some(detail)) => detail.clone(),
                        (None, None) => String::new(),
                    },
                    duration_ms: a.duration_ms,
                    backoff_ms: a.backoff_ms,
                    queue_wait_ms: a.queue_wait_ms,
                    log_offset: a.log_offset,
                })
                .collect(),
        }
    }

    /// The hint a final failure carries when it was retryable and nothing
    /// asked for retrying it (I4), or when it would have been retried but
    /// something its run started may still be running (I6).
    pub fn hint(&self) -> Option<hcore::diagnostic::Hint> {
        let last = self.attempts.last();
        let text = match self.outcome? {
            RetryOutcome::NoPolicy => {
                let why = last
                    .and_then(|a| a.retryable.as_ref())
                    .map(|r| match r.detail.as_str() {
                        "" => format!(" ({})", r.kind),
                        detail => format!(" ({}: {detail})", r.kind),
                    })
                    .unwrap_or_default();
                format!(
                    "the failure is marked retryable by the driver{why}: `retry = True` on the \
                     target turns retrying on"
                )
            }
            // The remedy is the driver's to give, in its detail: only it
            // knows what could have confirmed its processes gone.
            RetryOutcome::StillRunning => {
                let why = last
                    .and_then(|a| a.still_running.as_deref())
                    .filter(|d| !d.is_empty())
                    .map(|d| format!(": {d}"))
                    .unwrap_or_default();
                format!(
                    "the failure would have been retried, but processes from the failed attempt \
                     may still be running{why}"
                )
            }
            RetryOutcome::PassedAfterRetry
            | RetryOutcome::NotRetryable
            | RetryOutcome::Disabled
            | RetryOutcome::Exhausted
            | RetryOutcome::Abandoned
            | RetryOutcome::Cancelled => return None,
        };
        Some(hcore::diagnostic::Hint::new(
            hcore::diagnostic::HintKind::Other,
            text,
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
/// retryable needs it (I4), and once: an abandoned or still-running attempt
/// resolves it so its record says "attempt n of M" like any other, and is
/// never retried.
pub(crate) fn decide(
    failed: &Failed<'_>,
    state: &mut RetryState,
    policy: impl FnOnce() -> RetryPolicy,
) -> Verdict {
    verdict(failed, state.count(), &mut state.policy, policy)
}

/// [`decide`]'s core, over what it reads of the [`RetryState`]: `attempt`,
/// the failed attempt's number (1 for the first), and the policy's slot,
/// filled through `resolve` when the failure needs it. The run's wrapper
/// calls it on a copy of the slot, before the attempt's records exist, to
/// know whether the attempt it tells of will be retried (`RunEnd.retrying`).
pub(crate) fn verdict(
    failed: &Failed<'_>,
    attempt: u32,
    policy: &mut Option<RetryPolicy>,
    resolve: impl FnOnce() -> RetryPolicy,
) -> Verdict {
    if failed.stopped {
        return Verdict::Stopped;
    }
    // Both would have been retryable: the policy is resolved so the record
    // says "attempt n of M", as for any retryable failure.
    if failed.abandoned {
        policy.get_or_insert_with(resolve);
        return Verdict::Final(RetryOutcome::Abandoned);
    }
    if failed.still_running {
        policy.get_or_insert_with(resolve);
        return Verdict::Final(RetryOutcome::StillRunning);
    }
    if failed.mark.is_none() || failed.shell {
        return Verdict::Final(RetryOutcome::NotRetryable);
    }
    let policy = *policy.get_or_insert_with(resolve);
    match policy.state() {
        PolicyState::NoPolicy => Verdict::Final(RetryOutcome::NoPolicy),
        PolicyState::Disabled => Verdict::Final(RetryOutcome::Disabled),
        PolicyState::Enabled if attempt < policy.max_attempts() => Verdict::Retry,
        PolicyState::Enabled => Verdict::Final(RetryOutcome::Exhausted),
    }
}

/// What the run's wrapper needs to tell whether a failed attempt will be
/// retried (`RunEnd.retrying`), handed in before the attempt runs: the same
/// inputs [`decide`] reads afterwards, so the two cannot disagree. Only for
/// a run that may be retried at all; the policy is still resolved only by a
/// failure that needs it (I4).
#[derive(Debug, Clone)]
pub(crate) struct RetryOutlook {
    /// This attempt's number: 1 for the first.
    pub attempt: u32,
    /// The policy, once an earlier attempt resolved it.
    pub policy: Option<RetryPolicy>,
    /// The target's own declaration, which the policy resolves from with the
    /// driver's (`TargetDef.retry`).
    pub target: Option<hplugin::provider::RetrySpec>,
}

impl RetryOutlook {
    /// Whether the failed attempt `failed` will be run again.
    pub fn retrying(
        &self,
        failed: &Failed<'_>,
        driver: Option<&hplugin::provider::RetrySpec>,
    ) -> bool {
        let mut policy = self.policy;
        verdict(failed, self.attempt, &mut policy, || {
            RetryPolicy::resolve(self.target.as_ref(), driver)
        }) == Verdict::Retry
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
            still_running: None,
            duration_ms: 0,
            backoff_ms: 0,
            queue_wait_ms: 0,
            log_offset: None,
        });
    }

    /// D9: the header is a fixed format, read by people and tools alike.
    #[test]
    fn attempt_header_golden() {
        use hplugin::error::RetryableKind;
        let cases = [
            (
                1,
                4,
                Retryable::new(RetryableKind::HttpStatus, "429"),
                "── attempt 1 of 4: http_status: 429 ──\n",
            ),
            (
                2,
                3,
                Retryable::new(RetryableKind::Timeout, ""),
                "── attempt 2 of 3: timeout ──\n",
            ),
            (
                3,
                101,
                Retryable::new(RetryableKind::LogMatch, "line one\nline\ttwo\r"),
                "── attempt 3 of 101: log_match: line one line two ──\n",
            ),
            (
                1,
                2,
                Retryable::new(RetryableKind::Transport, "  "),
                "── attempt 1 of 2: transport ──\n",
            ),
        ];
        for (n, m, mark, want) in cases {
            assert_eq!(attempt_header(n, m, &mark), want);
        }
        // A long detail is cut on a char boundary, and the header stays one
        // line.
        let long = Retryable::new(RetryableKind::Other, "é".repeat(HEADER_DETAIL_CAP));
        let h = attempt_header(1, 2, &long);
        assert!(h.starts_with("── attempt 1 of 2: other: é"), "{h}");
        assert!(h.ends_with("… ──\n"), "{h}");
        assert_eq!(h.matches('\n').count(), 1);
        assert!(h.len() < HEADER_DETAIL_CAP + 64);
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
        assert_eq!(
            decide(&failed(None), &mut state, || enabled(3)),
            Verdict::Final(RetryOutcome::NotRetryable)
        );
        assert!(
            state.policy.is_none(),
            "nothing retryable was decided: the policy is never resolved (I4)"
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
            state.max_attempts(),
            4,
            "an abandoned attempt would have been retryable: the policy is resolved, so its \
             record says 1 of M"
        );
        assert!(state.is_reportable());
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

    /// A user cancel of a first attempt whose driver could not confirm its
    /// group gone (exec marks it `StillRunning`): a stop, nothing resolved,
    /// so the failure carries no retry block (`with_retry` attaches only a
    /// reportable state), marked retryable or not.
    #[test]
    fn decide_cancelled_still_running_first_attempt_reports_nothing() {
        let m = mark();
        for mark in [None, Some(&m)] {
            let cancelled = Failed {
                stopped: true,
                still_running: true,
                ..failed(mark)
            };
            let mut state = RetryState::default();
            assert_eq!(
                decide(&cancelled, &mut state, || unreachable!(
                    "a stop resolves no policy"
                )),
                Verdict::Stopped
            );
            assert_eq!(state.policy, None, "{mark:?}");
            assert!(!state.is_reportable(), "{mark:?}");
        }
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

    /// `RunEnd.retrying` is told from the outlook before the attempt's
    /// record exists; it agrees with what `decide` then decides, attempt by
    /// attempt, and never resolves a policy the state then lacks.
    #[test]
    fn outlook_agrees_with_decide() {
        let m = mark();
        let spec = RetrySpec {
            max_retries: Some(2),
            ..RetrySpec::default()
        };
        let mut state = RetryState::default();
        loop {
            let outlook = RetryOutlook {
                attempt: u32::try_from(state.attempts.len()).expect("n") + 1,
                policy: state.policy,
                target: Some(spec.clone()),
            };
            let told = outlook.retrying(&failed(Some(&m)), None);
            record(&mut state);
            let verdict = decide(&failed(Some(&m)), &mut state, || {
                RetryPolicy::resolve(Some(&spec), None)
            });
            assert_eq!(told, verdict == Verdict::Retry, "attempt {}", state.count());
            if verdict != Verdict::Retry {
                assert_eq!(verdict, Verdict::Final(RetryOutcome::Exhausted));
                assert_eq!(state.count(), 3);
                break;
            }
        }
        let none = RetryOutlook {
            attempt: 1,
            policy: None,
            target: None,
        };
        assert!(
            !none.retrying(&failed(Some(&m)), None),
            "no policy declared"
        );
        assert!(
            !none.retrying(&failed(None), Some(&spec)),
            "nothing retryable"
        );
    }

    #[test]
    fn data_spells_the_state() {
        let mut state = RetryState {
            policy: Some(enabled(3)),
            outcome: Some(RetryOutcome::PassedAfterRetry),
            ..RetryState::default()
        };
        record(&mut state);
        state.attempts.push(AttemptRecord {
            retryable: None,
            still_running: None,
            duration_ms: 7,
            backoff_ms: 0,
            queue_wait_ms: 2,
            log_offset: Some(42),
        });
        let data = state.data();
        assert_eq!(data.outcome, "passed_after_retry");
        assert_eq!((data.attempts, data.max_attempts), (2, 4));
        assert!(data.retried());
        let [first, last] = data.attempts_detail.as_slice() else {
            panic!("two attempts: {data:?}");
        };
        assert_eq!(
            (first.kind.as_deref(), first.detail.as_str()),
            (Some("http_status"), "503")
        );
        assert_eq!((last.kind.as_deref(), last.detail.as_str()), (None, ""));
        assert_eq!((last.duration_ms, last.queue_wait_ms), (7, 2));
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
        assert!(
            hint.text
                .contains("marked retryable by the driver (http_status: 503)"),
            "{}",
            hint.text
        );
        state.outcome = Some(RetryOutcome::Exhausted);
        assert_eq!(state.hint(), None);
    }

    /// A still-running attempt's record carries why it was not retried, as
    /// its detail, and its failure a hint quoting it: the driver's detail
    /// says what would let heph retry it.
    #[test]
    fn still_running_detail_reaches_the_record_and_a_hint() {
        let why = "`retry_on_log` matched `flaky`, but the runner does not report whether the \
                   target's processes have exited: use a session runner, which does, or drop \
                   the runner";
        let state = RetryState {
            policy: Some(enabled(3)),
            outcome: Some(RetryOutcome::StillRunning),
            attempts: vec![AttemptRecord {
                retryable: None,
                still_running: Some(why.to_owned()),
                duration_ms: 0,
                backoff_ms: 0,
                queue_wait_ms: 0,
                log_offset: None,
            }],
            ..RetryState::default()
        };
        let data = state.data();
        assert_eq!(data.outcome, "still_running");
        let [only] = data.attempts_detail.as_slice() else {
            panic!("one attempt: {data:?}");
        };
        assert_eq!((only.kind.as_deref(), only.detail.as_str()), (None, why));
        let hint = state.hint().expect("a hint");
        assert_eq!(
            hint.text,
            format!(
                "the failure would have been retried, but processes from the failed attempt may \
                 still be running: {why}"
            )
        );
    }
}
