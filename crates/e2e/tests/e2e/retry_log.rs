#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! A retried run's log end to end (engine-retry I5, D9): every attempt in
//! the failure slot's `log.txt` under its golden header, bounded; and a pass
//! after retries caches its passing attempt's log only. The writer's own
//! transitions (`end_attempt`, `begin_attempt`, `passing_attempt`) and the
//! slot's copy are unit-tested in `run_log.rs` and `failure_slot.rs` of the
//! engine.
//!
//! Each attempt tells itself apart by a counter file outside the workspace
//! that its script bumps: the fault driver runs a real `bash`, which writes
//! where the test points it.

use heph::engine::fault_driver::{DriverFaults, Fault, FaultDriver};
use heph::engine::{Config, Engine, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use heph::{pluginbuildfile, pluginexec};
use hplugin::error::RetryableKind;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// The bound on anything that could hang.
const BOUND: Duration = Duration::from_secs(120);

/// What the fault driver's mark reads as in a header.
const MARK: &str = "transport: injected";

/// A workspace over one package, `p`, and an engine with the buildfile
/// provider, the `bash` driver and a [`FaultDriver`] named `fault`; and,
/// outside it, the attempts' counter file.
struct Ws {
    engine: Arc<Engine>,
    faults: Arc<DriverFaults>,
    count: tempfile::TempDir,
    // Last: the engine's sandboxes and cache live under it.
    _dir: hcore::fsutil::TempDir,
}

impl Ws {
    /// `//p:t` on the fault driver, running `script` with `retry`.
    /// `{count}` in `script` is the counter file's path.
    fn new(script: &str, retry: &str, faults: DriverFaults) -> anyhow::Result<Self> {
        Self::timed(script, retry, None, faults)
    }

    /// [`new`](Self::new), with the target's `timeout`.
    fn timed(
        script: &str,
        retry: &str,
        timeout: Option<&str>,
        faults: DriverFaults,
    ) -> anyhow::Result<Self> {
        let timeout = timeout.map_or_else(String::new, |t| format!("timeout = {t:?},"));
        let dir = hcore::fsutil::tempdir()?;
        let count = tempfile::tempdir()?;
        let script = script.replace("{count}", &count.path().join("n").display().to_string());
        let pkg = dir.path().join("p");
        std::fs::create_dir_all(&pkg)?;
        std::fs::write(
            pkg.join("BUILD"),
            format!(
                r#"
target(
    name = "t",
    driver = "fault",
    run = "{script}",
    out = "out.txt",
    retry = {retry},
    {timeout}
)
"#
            ),
        )?;
        let faults = Arc::new(faults);
        let engine = engine(dir.path(), &faults)?;
        Ok(Self {
            engine,
            faults,
            count,
            _dir: dir,
        })
    }

    /// Run `//p:t`: its output, or the engine's error.
    async fn run(&self) -> anyhow::Result<String> {
        let rs = self.engine.new_state();
        tokio::time::timeout(
            BOUND,
            Arc::clone(&self.engine).result_addr(
                rs,
                &parse_addr("//p:t").expect("addr"),
                OutputMatcher::All,
                &ResultOptions::default(),
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("//p:t did not finish within {BOUND:?}"))
        .map(|r| crate::common::artifact_string(&r).trim().to_string())
    }

    /// How many attempts ran `bash`, by the counter file.
    fn attempts(&self) -> usize {
        std::fs::read_to_string(self.count.path().join("n"))
            .ok()
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or(0)
    }
}

fn engine(root: &Path, faults: &Arc<DriverFaults>) -> anyhow::Result<Arc<Engine>> {
    let mut e = Engine::new(Config::for_tests(root.to_path_buf()))?;
    let r = root.to_path_buf();
    e.register_provider(move |init| {
        Box::new(pluginbuildfile::Provider::new(
            r,
            init.runtime.clone(),
            Arc::clone(&init.functions),
        ))
    })?;
    e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))?;
    let faults = Arc::clone(faults);
    e.register_managed_driver(move |_| Box::new(FaultDriver::new(Arc::clone(&faults))))?;
    let e = Arc::new(e);
    e.install_exec_runner_host();
    Ok(e)
}

/// `n` retries, back to back.
fn fast(max_retries: usize) -> String {
    format!(r#"{{"max_retries": {max_retries}, "backoff": {{"initial": 0, "max": 0}}}}"#)
}

/// Bump the counter into `$n`: the attempt's number, counted from 1.
const COUNT: &str = "n=$(( $(cat {count} 2>/dev/null || echo 0) + 1 )); echo $n > {count}";

/// A retryable failure, `n` times.
fn transports(n: usize) -> Vec<Fault> {
    vec![Fault::Retryable(RetryableKind::Transport); n]
}

/// The line that closes attempt `n` of `m` (D9's golden header).
fn header(n: usize, m: usize) -> String {
    format!("── attempt {n} of {m}: {MARK} ──\n")
}

/// Three attempts, each failing retryably and printing its own line: the
/// slot's `log.txt` holds all three, in order, each earlier one closed by its
/// header, the final one whole and unheaded.
#[tokio::test]
async fn slot_log_keeps_every_attempt() -> anyhow::Result<()> {
    let ws = Ws::new(
        &format!("{COUNT}; echo attempt-output-$n; echo out-$n > $OUT"),
        &fast(2),
        DriverFaults::new().plan(transports(3)),
    )?;
    let err = ws.run().await.expect_err("every attempt fails");
    assert_eq!(ws.faults.runs(), 3, "{err:#}");
    assert_eq!(ws.attempts(), 3);
    let log = crate::failure_slot::slot_log(&ws.engine, "//p:t").expect("the slot's log.txt");
    assert_eq!(
        log,
        format!(
            "attempt-output-1\n{}attempt-output-2\n{}attempt-output-3\n",
            header(1, 3),
            header(2, 3),
        )
    );
    Ok(())
}

/// Two exec attempts that each print a line and run past a 1s timeout, both
/// stopped within the grace: the first is retried, the second is the final
/// failure. The slot's `log.txt` holds each attempt's line exactly once,
/// the first closed by its `timeout` header.
#[tokio::test]
async fn timed_out_attempt_logged_once() -> anyhow::Result<()> {
    let ws = Ws::timed(
        &format!("{COUNT}; echo attempt-output-$n; sleep 30; echo out-$n > $OUT"),
        &fast(1),
        Some("1s"),
        DriverFaults::new(),
    )?;
    let err = ws.run().await.expect_err("both attempts time out");
    assert_eq!(ws.faults.runs(), 2, "{err:#}");
    assert_eq!(ws.attempts(), 2);
    let log = crate::failure_slot::slot_log(&ws.engine, "//p:t").expect("the slot's log.txt");
    assert_eq!(
        log,
        "attempt-output-1\n── attempt 1 of 2: timeout: 1s ──\nattempt-output-2\n"
    );
    Ok(())
}

/// The lines attempt `n` of the bounded test prints.
const LINES: usize = 3000;

fn big_output(n: usize) -> String {
    let pad = "0".repeat(100);
    (1..=LINES)
        .map(|i| format!("attempt-{n} line {i} {pad}\n"))
        .collect()
}

/// Twelve attempts, each printing about 350 KiB: the final one is whole,
/// the ten before it keep their last 256 KiB (header included) from a line's
/// start, after a `[N bytes dropped]` line, and the first keeps its header
/// alone, after `[log dropped: N bytes]`.
#[tokio::test]
async fn slot_log_is_bounded() -> anyhow::Result<()> {
    const ATTEMPTS: usize = 12;
    const TAIL: usize = 256 * 1024;
    let ws = Ws::new(
        &format!(
            "{COUNT}; pad=$(printf %0100d 0); i=1; while [ $i -le {LINES} ]; do \
             echo attempt-$n line $i $pad; i=$((i+1)); done; echo ok > $OUT"
        ),
        &fast(ATTEMPTS - 1),
        DriverFaults::new().plan(transports(ATTEMPTS)),
    )?;
    let err = ws.run().await.expect_err("every attempt fails");
    assert_eq!(ws.faults.runs(), ATTEMPTS, "{err:#}");
    assert!(big_output(1).len() > TAIL, "each attempt outgrows the tail");
    let log = crate::failure_slot::slot_log(&ws.engine, "//p:t").expect("the slot's log.txt");

    // Split the log at each earlier attempt's header.
    let mut rest = log.as_str();
    let mut earlier = Vec::new();
    for n in 1..ATTEMPTS {
        let h = header(n, ATTEMPTS);
        let (before, after) = rest
            .split_once(&h)
            .unwrap_or_else(|| panic!("no header for attempt {n} in {} bytes", log.len()));
        earlier.push(before);
        rest = after;
    }

    // The oldest: its header alone, and how much it dropped.
    assert_eq!(
        earlier[0],
        format!("[log dropped: {} bytes]\n", big_output(1).len()),
    );
    // The ten most recent earlier ones: a line-aligned tail, its header
    // included within the bound, and the cut said.
    for (i, kept) in earlier.iter().enumerate().skip(1) {
        let n = i + 1;
        let full = big_output(n);
        let (marker, tail) = kept
            .split_once('\n')
            .unwrap_or_else(|| panic!("attempt {n}: no marker line"));
        let dropped: usize = marker
            .strip_prefix('[')
            .and_then(|m| m.strip_suffix(" bytes dropped]"))
            .and_then(|m| m.parse().ok())
            .unwrap_or_else(|| panic!("attempt {n}: marker {marker:?}"));
        assert_eq!(dropped + tail.len(), full.len(), "attempt {n}");
        let (cut, kept_part) = full.split_at_checked(dropped).expect("a char boundary");
        assert_eq!(kept_part, tail, "attempt {n}: the end of its output");
        assert!(
            cut.ends_with('\n'),
            "attempt {n}: the kept part starts a line"
        );
        let kept_len = tail.len() + header(n, ATTEMPTS).len();
        assert!(kept_len <= TAIL, "attempt {n}: {kept_len} bytes kept");
        assert!(
            kept_len > TAIL - 200,
            "attempt {n}: cut at the first line in reach, {kept_len} bytes kept"
        );
    }
    // The final one, whole.
    assert_eq!(rest, big_output(ATTEMPTS));

    let bound =
        header(1, ATTEMPTS).len() + 64 + (ATTEMPTS - 2) * (TAIL + 64) + big_output(ATTEMPTS).len();
    assert!(
        log.len() <= bound,
        "{} bytes, over the bound of {bound}",
        log.len()
    );
    Ok(())
}

/// A pass on the third attempt: the target's output is the passing
/// attempt's, and so is everything the cache keeps of it, its log with no
/// earlier attempt's output or header. A second run hits that entry.
#[tokio::test]
async fn success_caches_only_the_passing_attempt() -> anyhow::Result<()> {
    let ws = Ws::new(
        &format!("{COUNT}; echo attempt-output-$n; echo out-$n > $OUT"),
        &fast(3),
        DriverFaults::new().plan(transports(2)),
    )?;
    let (res, data) = crate::retry::run_retry(&ws.engine, "//p:t").await;
    assert_eq!(crate::common::artifact_string(&*res?).trim(), "out-3");
    assert_eq!(ws.faults.runs(), 3);
    // The record points into the log `heph log` serves for a cached pass,
    // the entry's: the passing attempt from its start, and no earlier one.
    let data = data.expect("a pass after a retry reports it");
    let offsets: Vec<_> = data.attempts_detail.iter().map(|a| a.log_offset).collect();
    assert_eq!(offsets, [None, None, Some(0)]);

    let log = crate::run_log::cached_log(&ws.engine, "//p:t")
        .await?
        .expect("the entry keeps a log");
    assert_eq!(log, "attempt-output-3\n", "the passing attempt's log only");

    // The entry's bytes are searchable as they are, so a needle missing
    // from them is missing from the entry.
    let cache = ws.engine.home.join("cache");
    assert!(
        !crate::failure_slot::files_containing(&cache, "attempt-output-3").is_empty(),
        "the passing attempt's log is in the cache, readable"
    );
    for gone in [
        "attempt-output-1",
        "attempt-output-2",
        "out-1",
        "out-2",
        "── attempt",
    ] {
        assert_eq!(
            crate::failure_slot::files_containing(&cache, gone),
            Vec::<std::path::PathBuf>::new(),
            "{gone:?} reached the cache"
        );
    }

    assert_eq!(ws.run().await?, "out-3", "the cached output");
    assert_eq!(ws.faults.runs(), 3, "a cache hit: no fourth attempt");
    assert_eq!(ws.attempts(), 3);
    Ok(())
}
