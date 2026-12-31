//! The engine's wall clock. It stamps both the `written_at` of a local cache
//! entry and the start of a root request, so `max_age_local` measures an age on
//! one clock.
//!
//! It is [`SystemTime::now`] in a binary. Under `test-support` it carries an
//! offset that a test moves forward ([`WallClock::advance`]), so a test can age
//! an entry past its max age without waiting.

#[cfg(any(test, feature = "test-support"))]
use std::time::Duration;
use std::time::SystemTime;

/// See the module docs. One per engine, shared by its local cache.
#[derive(Debug, Default)]
pub struct WallClock {
    /// Milliseconds added to the system time; only a test moves it.
    #[cfg(any(test, feature = "test-support"))]
    offset_ms: std::sync::atomic::AtomicU64,
}

impl WallClock {
    pub fn now(&self) -> SystemTime {
        let now = SystemTime::now();
        #[cfg(any(test, feature = "test-support"))]
        let now =
            now + Duration::from_millis(self.offset_ms.load(std::sync::atomic::Ordering::Acquire));
        now
    }

    /// [`now`](Self::now) as unix milliseconds.
    pub fn now_ms(&self) -> i64 {
        unix_ms(self.now())
    }

    /// Move this clock `by` forward. Test-only.
    #[cfg(any(test, feature = "test-support"))]
    pub fn advance(&self, by: Duration) {
        let ms = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
        self.offset_ms
            .fetch_add(ms, std::sync::atomic::Ordering::AcqRel);
    }
}

/// `t` as signed milliseconds since the unix epoch, saturating: what the
/// cache's `written_at` column stores.
pub fn unix_ms(t: SystemTime) -> i64 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_millis())
            .map(|ms| -ms)
            .unwrap_or(i64::MIN),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advance_moves_now_forward() {
        let clock = WallClock::default();
        let before = clock.now_ms();
        clock.advance(Duration::from_secs(3600));
        assert!(clock.now_ms() - before >= 3_600_000);
    }

    #[test]
    fn unix_ms_is_signed() {
        assert_eq!(unix_ms(SystemTime::UNIX_EPOCH), 0);
        assert_eq!(
            unix_ms(SystemTime::UNIX_EPOCH - Duration::from_millis(5)),
            -5
        );
    }
}
