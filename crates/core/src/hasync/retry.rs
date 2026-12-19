//! The backoff arithmetic of a retry: how long to wait before each one.
//!
//! The retry loop itself is the engine's (`execute`): it re-runs a target
//! whose driver marked the failure retryable, and waits [`Backoff::delay`]
//! between attempts with the target's allotment released.

use std::time::Duration;

/// The waits between attempts: `initial` before the first retry, each later
/// one `multiplier` times the one before, never over `max`, and of each the
/// upper half random (jitter, always on), so that callers turned away
/// together do not all come back at the same moment.
///
/// The arithmetic is in `f64`, clamped to `max` before it becomes a
/// [`Duration`] (D15): 100 retries at a multiplier of 1000 is `max`, not an
/// overflow or a panic.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Backoff {
    pub initial: Duration,
    pub max: Duration,
    /// Finite and at least 1; anything else is read as 1.
    pub multiplier: f64,
}

impl Backoff {
    /// The wait before retry `n` (0 for the first), its jitter drawn from
    /// the process's random source.
    pub fn delay(&self, n: u32) -> Duration {
        self.delay_with(n, fastrand::f64)
    }

    /// [`delay`](Self::delay), its jitter drawn from `unit`, a number in
    /// `[0, 1]` (clamped): the seam a test under a paused clock fixes.
    /// `unit` 0 is the lower bound, half the full wait; 1 the full wait.
    pub fn delay_with(&self, n: u32, unit: impl FnOnce() -> f64) -> Duration {
        let full = self.full(n);
        let half = full / 2;
        let u = unit();
        let u = if u.is_nan() { 0.0 } else { u.clamp(0.0, 1.0) };
        // `half * u` is at most `half`, so the sum never passes `full`.
        half + half.mul_f64(u)
    }

    /// The wait before retry `n` with no jitter: the upper bound of
    /// [`delay`](Self::delay).
    pub fn full(&self, n: u32) -> Duration {
        let max = self.max.as_secs_f64();
        let multiplier = if self.multiplier.is_finite() && self.multiplier >= 1.0 {
            self.multiplier
        } else {
            1.0
        };
        let exp = i32::try_from(n).unwrap_or(i32::MAX);
        let full = self.initial.as_secs_f64() * multiplier.powi(exp);
        // Clamped before converting: an infinite or huge product is `max`.
        if full.is_nan() || full >= max {
            return self.max;
        }
        Duration::try_from_secs_f64(full.max(0.0)).unwrap_or(self.max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each wait doubles up to the cap, and is never under half of it.
    #[test]
    fn delays_double_up_to_the_cap_with_jitter_in_the_upper_half() {
        let b = Backoff {
            initial: Duration::from_millis(500),
            max: Duration::from_secs(8),
            multiplier: 2.0,
        };
        for (n, full_ms) in [
            (0, 500),
            (1, 1000),
            (2, 2000),
            (3, 4000),
            (4, 8000),
            (9, 8000),
        ] {
            let full = Duration::from_millis(full_ms);
            for _ in 0..50 {
                let d = b.delay(n);
                assert!(d >= full / 2 && d <= full, "retry {n}: {d:?}");
            }
        }
    }

    /// D15: 100 retries at a huge multiplier, and the largest `n`, are the
    /// cap, not an overflow or a panic.
    #[test]
    fn delay_clamps_to_max_at_100_retries_and_a_large_multiplier() {
        let b = Backoff {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(30),
            multiplier: 1e300,
        };
        for n in [1, 2, 100, u32::MAX] {
            assert_eq!(b.full(n), b.max, "retry {n}");
            assert_eq!(b.delay_with(n, || 1.0), b.max, "retry {n}");
            assert_eq!(b.delay_with(n, || 0.0), b.max / 2, "retry {n}");
        }
        let huge = Backoff {
            initial: Duration::MAX,
            max: Duration::from_secs(8),
            multiplier: 2.0,
        };
        assert_eq!(huge.full(0), huge.max, "an initial over max is max");
    }

    /// A multiplier the parser refuses (not finite, under 1) is read as 1
    /// here rather than poisoning the arithmetic.
    #[test]
    fn delay_reads_a_bad_multiplier_as_one() {
        for multiplier in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.5, -2.0] {
            let b = Backoff {
                initial: Duration::from_millis(500),
                max: Duration::from_secs(8),
                multiplier,
            };
            assert_eq!(b.full(5), Duration::from_millis(500), "{multiplier}");
        }
    }

    /// A zero initial is allowed and waits nothing, whatever the retry.
    #[test]
    fn delay_with_a_zero_initial_is_zero() {
        let b = Backoff {
            initial: Duration::ZERO,
            max: Duration::from_secs(30),
            multiplier: 2.0,
        };
        for n in [0, 1, 50, 100] {
            assert_eq!(b.delay_with(n, || 1.0), Duration::ZERO, "retry {n}");
        }
    }

    /// The jitter seam: the wait is always in the upper half of the full
    /// one, its bounds exact at 0 and 1, and a draw outside `[0, 1]` (or
    /// NaN) is held inside them.
    #[test]
    fn delay_jitter_is_the_upper_half_through_the_seam() {
        let b = Backoff {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(30),
            multiplier: 3.0,
        };
        for (n, full_ms) in [(0, 1000), (1, 3000), (2, 9000), (3, 27000), (4, 30000)] {
            let full = Duration::from_millis(full_ms);
            assert_eq!(b.full(n), full, "retry {n}");
            assert_eq!(b.delay_with(n, || 0.0), full / 2, "retry {n}: lower bound");
            assert_eq!(b.delay_with(n, || 1.0), full, "retry {n}: upper bound");
            assert_eq!(
                b.delay_with(n, || 0.5),
                full / 2 + full / 4,
                "retry {n}: midway"
            );
            for u in [-1.0, 2.0, f64::NAN, f64::INFINITY] {
                let d = b.delay_with(n, || u);
                assert!(d >= full / 2 && d <= full, "retry {n}, draw {u}: {d:?}");
            }
            for _ in 0..50 {
                let d = b.delay(n);
                assert!(d >= full / 2 && d <= full, "retry {n}: {d:?}");
            }
        }
    }
}
