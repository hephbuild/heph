//! heph's log filter, applied in the plugin. An event that heph would discard is not formatted and not
//! sent.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError, RwLock};
use tracing::Metadata;
use tracing::level_filters::LevelFilter;
use tracing::subscriber::Interest;
use tracing_log::AsLog;
use tracing_subscriber::filter::Targets;

/// `None` until heph sends a filter. Until then every event is forwarded.
pub(crate) type HostFilter = RwLock<Option<Targets>>;

/// The filter of the whole library, which also has one subscriber.
pub(crate) static HOST_FILTER: HostFilter = RwLock::new(None);

pub(crate) fn would_forward(filter: &HostFilter, meta: &Metadata<'_>) -> bool {
    filter
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .is_none_or(|t| t.would_enable(meta.target(), meta.level()))
}

/// `tracing` caches the interest of each callsite. [`set_filter`] rebuilds that cache, so a filter also
/// applies to a callsite that was hit before the filter arrived.
pub(crate) fn interest(filter: &HostFilter, meta: &Metadata<'_>) -> Interest {
    // tracing-log has one callsite per level, with the placeholder target
    // `log` for every bridged record. Its `LogTracer` calls `enabled` with the
    // record's real target, so do not decide by the placeholder here.
    // tracing-log 0.2 ignores this interest. The check protects against a
    // version that caches it.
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
    // One at a time: `tracing` asks for a callsite's interest and stores it in two steps. With two
    // rebuilds at once, the one with the older filter could be the last to store its answer.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let max = max_level(&targets);
    *slot.write().unwrap_or_else(PoisonError::into_inner) = Some(targets);
    // A dep that logs through `log` checks `log::max_level()` before it calls
    // tracing-log. With this level set, a disabled `log::trace!` costs one compare.
    tracing_log::log::set_max_level(max.as_log());
    // Asks every registered callsite again, so the filter applies to those cached
    // before it arrived. This also updates the global max level.
    tracing_core::callsite::rebuild_interest_cache();
}

/// The filter that heph sent. `Targets` matches as the plugin protocol says: the longest target prefix
/// wins, and without a match the default applies. A prefix that is sent twice keeps the more verbose
/// level, because an extra event is better than a lost one.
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

    /// A filter for one test, so that tests do not share [`HOST_FILTER`].
    ///
    /// All tests still share `tracing`'s cache of the interest of each callsite. While only one
    /// subscriber is registered, `tracing` asks the subscriber of the current thread. A test that sets a
    /// filter on a thread without a subscriber would then turn off the callsites of a test that runs at
    /// the same time. With the two extra subscribers here, `tracing` asks all of them.
    pub(crate) fn own_slot() -> &'static HostFilter {
        static OTHERS: LazyLock<[Dispatch; 2]> =
            LazyLock::new(|| [(); 2].map(|()| Dispatch::new(tracing_subscriber::registry())));
        LazyLock::force(&OTHERS);
        Box::leak(Box::new(RwLock::new(None)))
    }

    /// Counts the events that a filter lets through.
    struct Counts(&'static HostFilter, Arc<AtomicUsize>);

    impl<S: tracing::Subscriber> Layer<S> for Counts {
        fn register_callsite(&self, meta: &'static Metadata<'static>) -> Interest {
            let interest = interest(self.0, meta);
            if meta.target() == "at_once" {
                // Lets the other thread run between this answer and the moment `tracing` stores it.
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

    /// When two filters arrive at the same time, one of them stays, and `tracing`'s cache holds the
    /// answers of that one.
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
