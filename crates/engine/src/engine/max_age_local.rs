//! Whether a local cache entry is too old for its target's `max_age_local`
//! (D17, D27).
//!
//! Age is `max(0, R − written_at)`, where `R` is the root request's start, so
//! an entry written during the run — by this request, another process, or a
//! nested request — reads as age 0 and is fresh. "Future-dated" is measured
//! against the wall clock *now*, not `R`, with a skew allowance: an entry
//! written up to [`FUTURE_SKEW`] ahead of now is fresh, one further ahead is
//! expired. An entry with no `written_at` (written before the column existed,
//! by an older heph, or filled from a remote cache) is expired.

use hplugin::driver::MaxAgeLocal;
use std::time::Duration;

/// How far ahead of the wall clock a `written_at` may be and still count:
/// clocks of processes on one machine agree, but a clock stepped back (NTP, a
/// VM resume) should not expire every entry at once.
pub(crate) const FUTURE_SKEW: Duration = Duration::from_secs(5 * 60);

/// Why an entry is too old for its target's `max_age_local`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Expired {
    /// The entry has no `written_at`.
    NoWriteTime,
    /// `written_at` is more than [`FUTURE_SKEW`] ahead of the wall clock.
    FutureDated { ahead: Duration },
    /// The entry is older than the max age.
    TooOld { age: Duration },
}

/// `Ok(())` when an entry written at `written_at_ms` (unix ms) is still a hit
/// for a target with `max_age`, the root request having started at
/// `request_start_ms` and the wall clock reading `now_ms`.
pub(crate) fn check(
    written_at_ms: Option<i64>,
    request_start_ms: i64,
    now_ms: i64,
    max_age: MaxAgeLocal,
) -> Result<(), Expired> {
    let Some(written) = written_at_ms else {
        return Err(Expired::NoWriteTime);
    };
    // i128: no difference of two i64s overflows it.
    let ahead = i128::from(written) - i128::from(now_ms);
    if ahead > i128::from(skew_ms()) {
        return Err(Expired::FutureDated {
            ahead: millis(ahead),
        });
    }
    let age = (i128::from(request_start_ms) - i128::from(written)).max(0);
    if age > i128::from(max_age.as_millis()) {
        return Err(Expired::TooOld { age: millis(age) });
    }
    Ok(())
}

/// The miss's reason, as the `CacheOutcome` event carries it (D28): what
/// expired the entry, and that `max_age_local` also keeps the target off the
/// remote cache.
pub(crate) fn reason(expired: &Expired, max_age: MaxAgeLocal) -> String {
    let max = hcore::units::format_duration(max_age.duration());
    let why = match expired {
        Expired::NoWriteTime => "the entry has no write time (written by an older heph or \
                                 filled from a remote cache)"
            .to_owned(),
        Expired::FutureDated { ahead } => format!(
            "the entry's write time is {} in the future",
            hcore::units::human_duration(*ahead)
        ),
        Expired::TooOld { age } => {
            format!("the entry is {} old", hcore::units::human_duration(*age))
        }
    };
    format!(
        "expired: max_age_local {max} exceeded, {why}; max_age_local also turns the remote \
         cache off for this target"
    )
}

fn skew_ms() -> u64 {
    u64::try_from(FUTURE_SKEW.as_millis()).unwrap_or(u64::MAX)
}

/// A non-negative i128 millisecond count as a [`Duration`], saturating.
fn millis(ms: i128) -> Duration {
    Duration::from_millis(u64::try_from(ms.max(0)).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600_000;
    const NOW: i64 = 1_800_000_000_000;

    fn max_age(ms: u64) -> MaxAgeLocal {
        MaxAgeLocal::from_millis(ms).expect("non-zero")
    }

    #[test]
    fn max_age_local_expires_by_entry_age() {
        let day = max_age(24 * 3_600_000);
        // Strictly older than the max age expires; exactly at it does not.
        assert_eq!(check(Some(NOW - 24 * HOUR), NOW, NOW, day), Ok(()));
        assert_eq!(
            check(Some(NOW - 24 * HOUR - 1), NOW, NOW, day),
            Err(Expired::TooOld {
                age: Duration::from_millis(24 * 3_600_000 + 1)
            })
        );
        assert_eq!(check(Some(NOW - HOUR), NOW, NOW, day), Ok(()));
    }

    #[test]
    fn an_entry_without_written_at_is_expired_under_max_age_local() {
        assert_eq!(
            check(None, NOW, NOW, max_age(u64::MAX)),
            Err(Expired::NoWriteTime)
        );
    }

    #[test]
    fn a_future_dated_or_remote_filled_entry_is_expired() {
        let hour = max_age(3_600_000);
        let skew = i64::try_from(FUTURE_SKEW.as_millis()).expect("fits");
        // Up to the skew allowance ahead of now reads as age 0: fresh.
        assert_eq!(check(Some(NOW + skew), NOW, NOW, hour), Ok(()));
        // Past it: expired, whatever the max age.
        assert_eq!(
            check(Some(NOW + skew + 1), NOW, NOW, max_age(u64::MAX)),
            Err(Expired::FutureDated {
                ahead: Duration::from_millis(u64::try_from(skew + 1).expect("positive"))
            })
        );
        // A remote fill writes no `written_at`.
        assert_eq!(check(None, NOW, NOW, hour), Err(Expired::NoWriteTime));
    }

    /// An entry written after the request started — by this run, by another
    /// process, or by a nested request — is age 0, however long the run has
    /// gone on.
    #[test]
    fn an_entry_written_after_the_request_started_is_fresh() {
        let minute = max_age(60_000);
        let start = NOW - 10 * HOUR;
        assert_eq!(check(Some(start + 1), start, NOW, minute), Ok(()));
        assert_eq!(check(Some(NOW), start, NOW, minute), Ok(()));
    }

    /// Age runs to the root request's start, not to now: an entry fresh when
    /// the run began stays a hit for the whole run, and one already too old
    /// at the start is expired even if now were earlier.
    #[test]
    fn age_is_measured_from_the_root_request_start() {
        let hour = max_age(3_600_000);
        let written = NOW - 30 * 60_000;
        // Started 30 minutes after the write; now is hours later.
        assert_eq!(
            check(Some(written), written + HOUR / 2, NOW + 5 * HOUR, hour),
            Ok(())
        );
        // Started 2 hours after the write.
        assert_eq!(
            check(Some(written), written + 2 * HOUR, written + 2 * HOUR, hour),
            Err(Expired::TooOld {
                age: Duration::from_millis(2 * 3_600_000)
            })
        );
    }

    #[test]
    fn extreme_values_do_not_overflow() {
        let any = max_age(1);
        assert!(check(Some(i64::MIN), i64::MAX, i64::MAX, any).is_err());
        assert!(check(Some(i64::MAX), i64::MIN, i64::MIN, any).is_err());
        assert_eq!(
            check(Some(i64::MIN), i64::MIN, i64::MIN, any),
            Ok(()),
            "age 0"
        );
    }

    #[test]
    fn the_reason_names_max_age_local_and_the_remote() {
        let r = reason(
            &Expired::TooOld {
                age: Duration::from_millis(90_061_500),
            },
            max_age(24 * 3_600_000),
        );
        assert!(r.contains("max_age_local 1d exceeded"), "{r}");
        assert!(r.contains("1d01h old"), "{r}");
        assert!(r.contains("remote cache off"), "{r}");
    }
}
