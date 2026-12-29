//! heph's log filter as a plugin applies it: what heph would discard is not formatted and not sent.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError, RwLock};
use tracing::Metadata;
use tracing::level_filters::LevelFilter;
use tracing::subscriber::Interest;
use tracing_log::AsLog;
use tracing_subscriber::filter::Targets;

/// `None` until heph sends one: then every event is forwarded.
pub(crate) type HostFilter = RwLock<Option<Targets>>;

/// The library's, as its subscriber is.
pub(crate) static HOST_FILTER: HostFilter = RwLock::new(None);

pub(crate) fn would_forward(filter: &HostFilter, meta: &Metadata<'_>) -> bool {
    filter
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .is_none_or(|t| t.would_enable(meta.target(), meta.level()))
}

/// Interest is cached per callsite; [`set_filter`] rebuilds it, so a filter arriving after a callsite
/// was first hit still applies to it.
pub(crate) fn interest(filter: &HostFilter, meta: &Metadata<'_>) -> Interest {
    // tracing-log's per-level callsites carry target `log` for every bridged
    // record; its `LogTracer` asks `enabled` with the record's real target.
    // tracing-log 0.2 ignores the interest it is given, so this only guards
    // against a version that caches it: never decide by the placeholder.
    if meta.target() == "log" {
        return Interest::sometimes();
    }
    if would_forward(filter, meta) {
        Interest::always()
    } else {
        Interest::never()
    }
}

pub(crate) fn max_level_hint(filter: &HostFilter) -> Option<LevelFilter> {
    filter
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map(max_level)
}

pub(crate) fn set_filter(slot: &HostFilter, targets: Targets) {
    // One at a time: `tracing` asks for a callsite's interest and notes it in two steps, so of two
    // rebuilds at once the one with the older filter could be the last to note it.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let max = max_level(&targets);
    *slot.write().unwrap_or_else(PoisonError::into_inner) = Some(targets);
    // A dep logging through `log` checks `log::max_level()` before reaching
    // tracing-log at all; lower it so a disabled `log::trace!` costs one compare.
    tracing_log::log::set_max_level(max.as_log());
    // Re-ask every registered callsite, so ones cached before the filter arrived
    // pick it up (and the global max level drops with it).
    tracing_core::callsite::rebuild_interest_cache();
}

/// `Targets` match as both interfaces have it: the longest target prefix wins, else the default. A
/// prefix sent twice keeps its more verbose level: forward rather than drop.
pub(crate) fn merged<'a>(
    default: LevelFilter,
    directives: impl IntoIterator<Item = (&'a str, LevelFilter)>,
) -> Targets {
    let mut merged: HashMap<&str, LevelFilter> = HashMap::new();
    for (prefix, level) in directives {
        merged
            .entry(prefix)
            .and_modify(|l| *l = (*l).max(level))
            .or_insert(level);
    }
    Targets::new()
        .with_default(default)
        .with_targets(merged.into_iter().map(|(t, l)| (t.to_string(), l)))
}

/// The most verbose level `targets` admits anywhere.
fn max_level(targets: &Targets) -> LevelFilter {
    targets
        .iter()
        .map(|(_, level)| level)
        .chain(targets.default_level())
        .max()
        .unwrap_or(LevelFilter::OFF)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, LazyLock};
    use tracing::Dispatch;
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

    /// A filter of the test's own, so that tests don't share [`HOST_FILTER`].
    ///
    /// What `tracing` remembers of each line of code is all tests' own, though. While it knows of one
    /// subscriber alone, it asks for that of the thread that it is on: a test that sets a filter where it
    /// has none would tell it that nobody wants the lines of the test beside it. So there are always two
    /// more, and then it asks all.
    pub(crate) fn own_slot() -> &'static HostFilter {
        static OTHERS: LazyLock<[Dispatch; 2]> =
            LazyLock::new(|| [(); 2].map(|()| Dispatch::new(tracing_subscriber::registry())));
        LazyLock::force(&OTHERS);
        Box::leak(Box::new(RwLock::new(None)))
    }

    /// Counts what a filter lets through.
    struct Counts(&'static HostFilter, Arc<AtomicUsize>);

    impl<S: tracing::Subscriber> Layer<S> for Counts {
        fn register_callsite(&self, meta: &'static Metadata<'static>) -> Interest {
            let interest = interest(self.0, meta);
            if meta.target() == "at_once" {
                // The other thread's turn, between the answer and `tracing`'s note of it.
                std::thread::yield_now();
            }
            interest
        }

        fn enabled(&self, meta: &Metadata<'_>, _: Context<'_, S>) -> bool {
            would_forward(self.0, meta)
        }

        fn on_event(&self, _: &tracing::Event<'_>, _: Context<'_, S>) {
            self.1.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Of two that come at the same time one stays, and what `tracing` remembers is what that one says.
    #[test]
    fn filters_that_come_at_once_leave_no_line_with_the_other_ones_answer() {
        let slot = own_slot();
        let count = Arc::<AtomicUsize>::default();
        let counts = Counts(slot, count.clone());
        let subscriber = Dispatch::new(tracing_subscriber::registry().with(counts));
        hcore::blocking::with_default(&subscriber, || {
            let both = Barrier::new(2);
            for round in 0..200 {
                std::thread::scope(|threads| {
                    for level in [LevelFilter::OFF, LevelFilter::TRACE] {
                        let both = &both;
                        threads.spawn(move || {
                            both.wait();
                            set_filter(slot, merged(level, []));
                        });
                    }
                });
                tracing::info!(target: "at_once", "a line");
                let went = count.swap(0, Ordering::SeqCst);
                let stays = slot.read().expect("the filter").clone();
                let wanted = stays.and_then(|stays| stays.default_level());
                let wanted = usize::from(wanted == Some(LevelFilter::TRACE));
                assert_eq!(went, wanted, "round {round}");
            }
        });
    }
}
