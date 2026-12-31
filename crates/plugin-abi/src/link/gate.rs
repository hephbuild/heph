//! Counts the uses of the plugin's port, so that the connection is closed
//! exactly once, when nothing of it is in use (rule "Connections" of
//! `heph_plugin.rules.md`).
//!
//! Each thread counts in its own shard, so uses from many threads do not meet
//! on one cache line.

use super::{Padded, SHARDS, home_shard};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const CLOSING: usize = 1 << (usize::BITS - 1);

pub(super) struct Gate {
    /// Uses that began before closing, per shard, and the `CLOSING` bit.
    shards: [Padded<AtomicUsize>; SHARDS],
    /// Shards that are not drained yet, plus the late uses. 0 is final.
    open: AtomicUsize,
    closing: AtomicBool,
}

/// Where a use was counted. It may end on another thread.
#[derive(Debug, Clone, Copy)]
pub(super) enum Slot {
    Shard(usize),
    Late,
}

impl Gate {
    pub(super) fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| Padded(AtomicUsize::new(0))),
            open: AtomicUsize::new(SHARDS),
            closing: AtomicBool::new(false),
        }
    }

    /// Begins a use, unless closing was asked for.
    pub(super) fn enter(&self) -> Option<Slot> {
        let shard = home_shard();
        let count = &self.shards.get(shard)?.0;
        // Relaxed: the gate publishes nothing to those who enter. That closing
        // sees what a use did comes from `leave`. A compare-and-swap, not an
        // add: a count that went up and down again after `CLOSING` would let
        // two uses believe they were the last.
        count
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n & CLOSING == 0).then_some(n + 1)
            })
            .ok()
            .map(|_| Slot::Shard(shard))
    }

    /// Begins a use, also while closing waits for other uses, but not once
    /// closing is done. It is for ending a reference: the plugin must learn of
    /// that for as long as anything of its port runs.
    pub(super) fn enter_late(&self) -> Option<Slot> {
        self.enter().or_else(|| {
            // Relaxed, as in `enter`.
            self.open
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    (n != 0).then_some(n + 1)
                })
                .ok()
                .map(|_| Slot::Late)
        })
    }

    /// Ends a use. `true`: it was the last, and the caller closes the connection.
    #[must_use]
    pub(super) fn leave(&self, slot: Slot) -> bool {
        match slot {
            Slot::Shard(shard) => {
                let Some(count) = self.shards.get(shard) else {
                    return false;
                };
                // Release: what this use did happens before the close. Acquire:
                // the last one out sees what every other use of its shard did,
                // since all changes of a count are read-modify-writes and so
                // belong to one release sequence. `drained` passes that on.
                count.0.fetch_sub(1, Ordering::AcqRel) == CLOSING | 1 && self.drained()
            }
            Slot::Late => self.drained(),
        }
    }

    /// Stops new uses. `true`: none was running, and the caller closes.
    #[must_use]
    pub(super) fn close(&self) -> bool {
        // Relaxed: it only picks one closer.
        if self.closing.swap(true, Ordering::Relaxed) {
            return false;
        }
        let mut last = false;
        for count in &self.shards {
            // AcqRel, as in `leave`: this may be the last step out of the shard.
            if count.0.fetch_or(CLOSING, Ordering::AcqRel) == 0 {
                last |= self.drained();
            }
        }
        last
    }

    fn drained(&self) -> bool {
        self.open.fetch_sub(1, Ordering::AcqRel) == 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn the_last_one_out_closes_once() {
        let gate = Gate::new();
        let a = gate.enter().expect("open");
        assert!(!gate.close());
        assert!(!gate.close(), "a second close is nothing");
        assert!(gate.enter().is_none(), "no new use");
        let late = gate.enter_late().expect("something still runs");
        assert!(!gate.leave(a));
        assert!(gate.leave(late), "the late one was last");
        assert!(gate.enter_late().is_none());

        let idle = Gate::new();
        assert!(idle.close());
        assert!(idle.enter_late().is_none());
    }

    #[test]
    fn many_threads_close_once() {
        let rounds = if cfg!(miri) { 5 } else { 500 };
        for _ in 0..rounds {
            let gate = Arc::new(Gate::new());
            let closed = Arc::new(AtomicU32::new(0));
            std::thread::scope(|s| {
                for i in 0..6 {
                    let (gate, closed) = (&gate, &closed);
                    s.spawn(move || {
                        for k in 0..50 {
                            let slot = if k % 3 == 0 {
                                gate.enter_late()
                            } else {
                                gate.enter()
                            };
                            let Some(slot) = slot else { break };
                            assert_eq!(closed.load(Ordering::Relaxed), 0, "in use");
                            if i == 0 && k == 10 && gate.close() {
                                panic!("its own use is still open");
                            }
                            if gate.leave(slot) {
                                closed.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    });
                }
            });
            assert_eq!(closed.load(Ordering::Relaxed), 1);
        }
    }
}
