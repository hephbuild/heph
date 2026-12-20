//! Where a variant's bytes come from, and the process-wide bound on how many
//! downloads run at once.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use anyhow::Context as _;

/// Where an asset variant's bytes are fetched from. The store verifies and
/// caps what is written; a source only streams.
pub trait Source: Send + Sync {
    /// What errors name the asset by: a url with any credentials redacted.
    fn describe(&self) -> String;

    /// Stream the bytes into `out`. `cancelled` may be polled; `out` also
    /// fails its writes once it is set, or once the cap is passed, and the
    /// source returns that error rather than carrying on.
    fn fetch(
        &self,
        out: &mut (dyn Write + Send),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<()>;
}

/// A variant fetched by GET from a url, through [`hfetch::Fetcher`]: connect
/// and read bounds, no total one, on a runtime of its own, so it runs on a
/// thread that has none.
#[derive(Clone, Debug)]
pub struct HttpSource {
    url: String,
    fetcher: hfetch::Fetcher,
}

impl HttpSource {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            fetcher: hfetch::Fetcher::default(),
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Source for HttpSource {
    fn describe(&self) -> String {
        hfetch::redact_url(&self.url).into_owned()
    }

    fn fetch(
        &self,
        out: &mut (dyn Write + Send),
        _cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<()> {
        // Cancellation reaches the transfer through `out`, whose next write
        // fails once it is set; that error ends the request.
        self.fetcher.get(&self.url, &mut WriteRef(out), |_| {})?;
        Ok(())
    }
}

/// `&mut dyn Write` as a sized `Write + Send`, for an API taking
/// `&mut (impl Write + Send)`.
struct WriteRef<'a>(&'a mut (dyn Write + Send));

impl Write for WriteRef<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// A variant whose bytes are a file on this machine: a `file://` mirror, or
/// a test's fixture. Verified and decoded as any download is.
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

/// How many downloads may run at once across the whole process, start-up
/// and lazy fetches together (D28).
pub const MAX_CONCURRENT_DOWNLOADS: usize = 8;

/// A counting gate on downloads. [`DownloadGate::global`] is the one every
/// store shares unless a test injects its own.
#[derive(Debug)]
pub struct DownloadGate {
    capacity: usize,
    running: Mutex<usize>,
    freed: Condvar,
}

/// How often a waiter re-checks its cancellation.
const GATE_POLL: Duration = Duration::from_millis(50);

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

    /// Wait for a slot, giving up with [`hplugin::error::CancelledError`] once
    /// `cancelled` is set. The slot is freed when the permit drops.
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
                .wait_timeout(running, GATE_POLL)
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
