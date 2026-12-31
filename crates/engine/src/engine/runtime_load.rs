//! What a tokio runtime is doing, for the stall report and the load harness.
//!
//! A stalled build and a starved runtime look alike from the engine's own
//! counters: both show work open and nothing finishing. Two readings point at
//! the runtime. `queued` counts the tasks ready to run but waiting for a
//! worker. `poll_delay` is how long a ready task waited before it was polled.
//! They are high only when the runtime itself cannot keep up. Low ones prove
//! nothing, because a deadlock has no ready task either.
//!
//! `queued` costs nothing until read. `poll_delay` makes tokio read the clock
//! at every wake and every poll, so it is off unless [`POLL_DELAY_VAR`] asks.
//!
//! This sees only the host's runtime. A loaded plugin's library runs its own,
//! and nothing carries the numbers of that one to heph.
//!
//! Most of tokio's metrics need `--cfg tokio_unstable`. `.cargo/config.toml`
//! sets it, but a `RUSTFLAGS` in the environment replaces that file's flags and
//! must still build heph (`build.rs`). Such a build has the stable readings only.

use std::ops::Range;
use std::time::Duration;
use tokio::runtime::{Builder, RuntimeMetrics};

/// Set to `1` to measure how long ready tasks wait to be polled.
pub const POLL_DELAY_VAR: &str = "HEPH_POLL_DELAY_TRACE";

/// Whether [`POLL_DELAY_VAR`] asks for the measurement.
pub fn poll_delay_wanted() -> bool {
    std::env::var(POLL_DELAY_VAR).as_deref() == Ok("1")
}

/// Make the runtime `builder` builds record its poll delays. Does nothing in a
/// build without `tokio_unstable`.
pub fn record_poll_delay(builder: &mut Builder) -> &mut Builder {
    #[cfg(tokio_unstable)]
    builder
        .enable_metrics_schedule_latency_histogram()
        .metrics_schedule_latency_histogram_configuration(
            tokio::runtime::HistogramConfiguration::log(tokio::runtime::LogHistogram::default()),
        );
    builder
}

/// One reading of a runtime.
#[derive(Debug, Clone)]
pub struct RuntimeLoad {
    pub workers: usize,
    /// Tasks spawned and not finished, most of them waiting on something.
    pub tasks: usize,
    /// Ready tasks no worker has taken: the global queue and every worker's
    /// own. This is a lower bound. Tokio does not count the one task a worker
    /// woke last and keeps for itself, even while that worker is stuck.
    pub queued: usize,
    /// `None` in a build without `tokio_unstable`.
    pub blocking: Option<BlockingLoad>,
    /// `None` when the runtime does not record it ([`record_poll_delay`]).
    pub poll_delay: Option<PollDelay>,
}

/// The runtime's blocking pool.
#[derive(Debug, Clone)]
pub struct BlockingLoad {
    pub threads: usize,
    pub idle: usize,
    /// Jobs waiting for a thread.
    pub queued: usize,
}

impl RuntimeLoad {
    pub fn sample(m: &RuntimeMetrics) -> Self {
        let workers = m.num_workers();
        #[cfg(tokio_unstable)]
        let (local, blocking) = (
            (0..workers).map(|w| m.worker_local_queue_depth(w)).sum(),
            Some(BlockingLoad {
                threads: m.num_blocking_threads(),
                idle: m.num_idle_blocking_threads(),
                queued: m.blocking_queue_depth(),
            }),
        );
        #[cfg(not(tokio_unstable))]
        let (local, blocking) = (0usize, None);
        Self {
            workers,
            tasks: m.num_alive_tasks(),
            queued: m.global_queue_depth().saturating_add(local),
            blocking,
            poll_delay: PollDelay::sample(m),
        }
    }
}

/// How long ready tasks waited for a worker, over the runtime's life so far.
///
/// Each figure is the histogram bucket the value fell in, not the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollDelay {
    pub polls: u64,
    pub p50: Range<Duration>,
    pub p99: Range<Duration>,
    pub max: Range<Duration>,
}

impl PollDelay {
    /// `None` when the runtime does not record it, or has polled nothing.
    #[cfg(not(tokio_unstable))]
    pub fn sample(_: &RuntimeMetrics) -> Option<Self> {
        None
    }

    /// `None` when the runtime does not record it, or has polled nothing.
    #[cfg(tokio_unstable)]
    pub fn sample(m: &RuntimeMetrics) -> Option<Self> {
        if !m.schedule_latency_histogram_enabled() {
            return None;
        }
        let buckets: Vec<(Range<Duration>, u64)> = (0..m.schedule_latency_histogram_num_buckets())
            .map(|b| {
                let count = (0..m.num_workers())
                    .map(|w| m.schedule_latency_histogram_bucket_count(w, b))
                    .sum();
                (m.schedule_latency_histogram_bucket_range(b), count)
            })
            .collect();
        Self::from_buckets(&buckets)
    }

    /// From `(bucket, count)`, shortest delay first.
    #[cfg(any(tokio_unstable, test))]
    fn from_buckets(buckets: &[(Range<Duration>, u64)]) -> Option<Self> {
        let polls: u64 = buckets.iter().map(|(_, n)| n).sum();
        // The bucket holding the `rank`th shortest delay, counted from 1.
        let at = |rank: u64| {
            let mut seen = 0;
            buckets
                .iter()
                .find(|(_, n)| {
                    seen += n;
                    seen >= rank
                })
                .map(|(range, _)| range.clone())
        };
        if polls == 0 {
            return None;
        }
        Some(Self {
            polls,
            p50: at(polls.div_ceil(2))?,
            // `polls - polls / 100` is the 99th percentile's rank, rounded up,
            // with no product to overflow.
            p99: at(polls - polls / 100)?,
            max: at(polls)?,
        })
    }
}

impl std::fmt::Display for PollDelay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "p50 {}, p99 {}, max {} over {} polls",
            bound(&self.p50),
            bound(&self.p99),
            bound(&self.max),
            self.polls
        )
    }
}

/// Print one bound of a bucket: its end, or its start for the last bucket,
/// which has no real end.
fn bound(range: &Range<Duration>) -> String {
    /// Longer than any delay a histogram distinguishes, so only the last
    /// bucket ends past it.
    const OPEN: Duration = Duration::from_secs(24 * 60 * 60);
    if range.end >= OPEN {
        format!(">{:.1?}", range.start)
    } else {
        format!("<{:.1?}", range.end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A delay is reported as the bucket it fell in, and a rare long one
    /// changes only `max`. The last bucket ends at `u64::MAX` nanoseconds,
    /// which must not be printed as a 584-year delay.
    #[test]
    fn percentiles_name_the_bucket_they_fall_in() {
        let open = ms(100)..Duration::from_nanos(u64::MAX);
        let d = PollDelay::from_buckets(&[
            (ms(0)..ms(1), 990),
            (ms(1)..ms(10), 9),
            (ms(10)..ms(100), 0),
            (open.clone(), 1),
        ])
        .expect("polled");
        assert_eq!(
            d,
            PollDelay {
                polls: 1000,
                p50: ms(0)..ms(1),
                p99: ms(0)..ms(1),
                max: open,
            }
        );
        assert_eq!(
            d.to_string(),
            "p50 <1.0ms, p99 <1.0ms, max >100.0ms over 1000 polls"
        );
        // One more slow poll, and the 99th percentile is slow.
        let d = PollDelay::from_buckets(&[(ms(0)..ms(1), 989), (ms(1)..ms(10), 11)]);
        assert_eq!(d.expect("polled").p99, ms(1)..ms(10));
        assert_eq!(PollDelay::from_buckets(&[(ms(0)..ms(1), 0)]), None);
    }

    /// The report must show a worker held by blocking code, with a ready task
    /// waiting behind it. `queued` shows it while it lasts, and the poll delay
    /// shows it afterwards.
    #[cfg(tokio_unstable)]
    #[test]
    fn a_blocked_worker_shows_as_queued_tasks_and_a_long_poll_delay() {
        let rt = record_poll_delay(Builder::new_multi_thread().worker_threads(1))
            .build()
            .expect("runtime");
        let m = rt.metrics();
        let (started_tx, started) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let blocker = rt.spawn(async move {
            started_tx.send(()).expect("send");
            released.recv().expect("release");
        });
        started.recv().expect("the worker is held");
        let behind = rt.spawn(async {});
        std::thread::sleep(ms(50));
        let held = RuntimeLoad::sample(&m);
        assert_eq!((held.workers, held.tasks, held.queued), (1, 2, 1));
        release.send(()).expect("send");
        rt.block_on(async {
            blocker.await.expect("blocker");
            behind.await.expect("behind");
        });
        // Workers publish what they recorded when they park or stop.
        drop(rt);
        let after = RuntimeLoad::sample(&m);
        assert_eq!(after.queued, 0);
        let max = after.poll_delay.expect("recorded").max;
        assert!(max.end >= ms(50), "{max:?}");
    }

    #[test]
    fn a_runtime_that_does_not_record_it_has_no_poll_delay() {
        let rt = Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .expect("runtime");
        rt.block_on(async { tokio::spawn(async {}).await.expect("task") });
        assert!(RuntimeLoad::sample(&rt.metrics()).poll_delay.is_none());
    }
}
