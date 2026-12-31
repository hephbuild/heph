//! Where a variant's bytes come from, and the process-wide bound on how many
//! downloads run at once.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context as _;

/// Where an asset variant's bytes are fetched from. A source only streams the
/// bytes. The store verifies them and limits their size.
pub trait Source: Send + Sync {
    /// The name of the asset in errors: a url with any credentials redacted.
    fn describe(&self) -> String;

    /// Streams the bytes into `out`. A source may poll `cancelled`. A write to
    /// `out` fails once `cancelled` is set, or once the size limit is passed.
    /// The source must then stop and return that error.
    fn fetch(
        &self,
        out: &mut (dyn Write + Send),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<()>;
}

/// The wait before each retry of a download that had a transient failure (see
/// [`hfetch::is_transient`]) before any byte arrived. This gives four attempts
/// over about 7s, enough for a short burst of 5xx from a release host.
pub const DOWNLOAD_BACKOFF: &[Duration] = &[
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// Gets the progress of one [`download`], on the thread that runs it.
pub trait Watch: Sync {
    /// A try starts: nothing has arrived, and no size is known.
    fn trying(&self);
    /// The size the server announced.
    fn total(&self, bytes: u64);
    /// `bytes` more were written.
    fn wrote(&self, bytes: u64);
    /// Try `attempt` (from 1) failed with `err`; the next starts after `wait`.
    fn retrying(&self, attempt: usize, wait: Duration, err: &anyhow::Error);
}

impl Watch for hfetch::progress::Download<'_> {
    fn trying(&self) {
        self.restart();
    }

    fn total(&self, bytes: u64) {
        self.set_total(bytes);
    }

    fn wrote(&self, bytes: u64) {
        Self::wrote(self, bytes);
    }

    fn retrying(&self, attempt: usize, wait: Duration, err: &anyhow::Error) {
        Self::retrying(self, attempt, wait, err);
    }
}

/// GETs `url` into `out`. heph downloads all files of plugins with this, at
/// start-up and on demand. It uses [`hfetch::Fetcher`], which limits the connect
/// and read times but not the total time. The fetcher has its own runtime, so
/// call this on a thread that has none.
///
/// A transient failure before any byte was written is retried after each wait
/// in `backoff`. Once bytes are in `out`, a failure is final, and the store
/// starts its next attempt from the beginning. `cancelled` ends a wait within
/// 50ms. It ends a transfer through `out`, whose next write fails.
pub fn download(
    url: &str,
    backoff: &[Duration],
    out: &mut (dyn Write + Send),
    cancelled: &(dyn Fn() -> bool + Sync),
    watch: &dyn Watch,
) -> anyhow::Result<()> {
    let fetcher = hfetch::Fetcher::default();
    let mut waits = backoff.iter();
    let mut attempt = 1usize;
    loop {
        watch.trying();
        let mut written = Watched {
            inner: &mut *out,
            watch,
            any: false,
        };
        let got = fetcher.get(url, &mut written, |len| watch.total(len));
        let err = match got {
            Ok(_) => return Ok(()),
            Err(err) => err,
        };
        if written.any || !hfetch::is_transient(&err) || cancelled() {
            return Err(err);
        }
        let Some(wait) = waits.next() else {
            return Err(err.context(format!(
                "download {}: gave up after {attempt} attempts",
                hfetch::redact_url(url)
            )));
        };
        watch.retrying(attempt, *wait, &err);
        wait_unless(*wait, cancelled)?;
        attempt += 1;
    }
}

/// Sleeps for `wait`, or until `cancelled` is set.
fn wait_unless(wait: Duration, cancelled: &(dyn Fn() -> bool + Sync)) -> anyhow::Result<()> {
    let start = Instant::now();
    loop {
        if cancelled() {
            return Err(hplugin::error::CancelledError.into());
        }
        let left = wait.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(CANCEL_POLL));
    }
}

/// Tells `watch` how many bytes reach the store's writer, and records whether
/// any did. A download is retried only while none did.
struct Watched<'a> {
    inner: &'a mut (dyn Write + Send),
    watch: &'a dyn Watch,
    any: bool,
}

impl Write for Watched<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.any |= n > 0;
        self.watch.wrote(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// A source that reads a file on this machine: a `file://` mirror, or the
/// fixture of a test. The store verifies and decodes it like any download.
#[derive(Clone, Debug)]
pub struct FileSource {
    path: PathBuf,
}

impl FileSource {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl Source for FileSource {
    fn describe(&self) -> String {
        self.path.display().to_string()
    }

    fn fetch(
        &self,
        out: &mut (dyn Write + Send),
        _cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<()> {
        let mut f = std::fs::File::open(&self.path)
            .with_context(|| format!("open {}", self.path.display()))?;
        std::io::copy(&mut f, out).with_context(|| format!("read {}", self.path.display()))?;
        Ok(())
    }
}

/// How many downloads may run at once in the whole process. Start-up fetches
/// and lazy fetches count together.
pub const MAX_CONCURRENT_DOWNLOADS: usize = 8;

/// A counting gate on downloads. [`DownloadGate::global`] is the one every
/// store shares unless a test injects its own.
#[derive(Debug)]
pub struct DownloadGate {
    capacity: usize,
    running: Mutex<usize>,
    freed: Condvar,
}

/// How often a wait (for a download slot, or before a retry) re-checks its
/// cancellation.
const CANCEL_POLL: Duration = Duration::from_millis(50);

impl DownloadGate {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            running: Mutex::new(0),
            freed: Condvar::new(),
        }
    }

    /// The process-wide gate of [`MAX_CONCURRENT_DOWNLOADS`].
    pub fn global() -> Arc<Self> {
        static GLOBAL: OnceLock<Arc<DownloadGate>> = OnceLock::new();
        Arc::clone(GLOBAL.get_or_init(|| Arc::new(Self::new(MAX_CONCURRENT_DOWNLOADS))))
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Waits for a slot. Fails with [`hplugin::error::CancelledError`] once
    /// `cancelled` is set. The slot is free again when the permit is dropped.
    pub(crate) fn acquire(
        &self,
        cancelled: &dyn Fn() -> bool,
    ) -> anyhow::Result<DownloadPermit<'_>> {
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if cancelled() {
                return Err(hplugin::error::CancelledError.into());
            }
            if *running < self.capacity {
                *running += 1;
                return Ok(DownloadPermit { gate: self });
            }
            running = self
                .freed
                .wait_timeout(running, CANCEL_POLL)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// One running download's slot in a [`DownloadGate`].
pub(crate) struct DownloadPermit<'g> {
    gate: &'g DownloadGate,
}

impl Drop for DownloadPermit<'_> {
    fn drop(&mut self) {
        let mut running = self.gate.running.lock().unwrap_or_else(|e| e.into_inner());
        *running = running.saturating_sub(1);
        drop(running);
        self.gate.freed.notify_one();
    }
}
