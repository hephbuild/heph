//! The terminal bell for an approval request: "ding ding", two rings
//! [`GAP`] apart. Many terminals fold two bells written back to back into
//! one, so the second waits for a later tick. The first carries the
//! desktop notification (`super::notify`).

use std::time::{Duration, Instant};

/// Between the two rings.
pub(crate) const GAP: Duration = Duration::from_millis(250);

/// The bell byte (`BEL`, `^G`).
pub(crate) const BEL: &[u8] = b"\x07";

/// What a tick writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ring {
    Quiet,
    /// The first of a pair: the notification, then a [`BEL`].
    First,
    /// The second: a [`BEL`] alone.
    Second,
}

/// When the second ring of the last request is due, if it has not rung.
#[derive(Debug, Default)]
pub(crate) struct Bell {
    second: Option<Instant>,
}

impl Bell {
    /// What to write at `now`; `requested`: a request arrived since the last
    /// tick. A request rings at once and again [`GAP`] later. One that
    /// arrives before that second ring is part of the same pair, so a burst
    /// of requests rings twice and notifies once, not once per request.
    pub(crate) fn tick(&mut self, requested: bool, now: Instant) -> Ring {
        if requested && self.second.is_none() {
            self.second = Some(now + GAP);
            return Ring::First;
        }
        match self.second {
            Some(due) if now >= due => {
                self.second = None;
                Ring::Second
            }
            _ => Ring::Quiet,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `Bell` writes over ticks `TICK` apart, a request arriving at the
    /// ticks in `requests`: each ring with the tick number it rang at.
    fn rings(requests: &[u32], ticks: u32) -> Vec<(u32, Ring)> {
        const TICK: Duration = Duration::from_millis(80);
        let t0 = Instant::now();
        let mut bell = Bell::default();
        (0..ticks)
            .map(|i| (i, bell.tick(requests.contains(&i), t0 + TICK * i)))
            .filter(|&(_, r)| r != Ring::Quiet)
            .collect()
    }

    #[test]
    fn rings_twice_a_gap_apart() {
        use Ring::{First, Second};
        /// Name, the ticks a request arrives at, the rings.
        type Case = (&'static str, &'static [u32], &'static [(u32, Ring)]);
        let cases: &[Case] = &[
            ("no request", &[], &[]),
            // 250 ms after tick 1 (80 ms) is 330 ms: tick 5 (400 ms) is
            // the first at or past it.
            ("one request", &[1], &[(1, First), (5, Second)]),
            (
                "two far apart",
                &[1, 10],
                &[(1, First), (5, Second), (10, First), (14, Second)],
            ),
            // The others arrive before the first's second ring: one pair.
            ("a burst", &[1, 2, 3], &[(1, First), (5, Second)]),
            // One arriving on the tick the second ring is due rides it.
            ("on the second ring", &[1, 5], &[(1, First), (5, Second)]),
        ];
        for (name, requests, want) in cases {
            assert_eq!(rings(requests, 20), *want, "{name}");
        }
    }
}
