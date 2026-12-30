//! A one-line indicator for downloads that run before the TUI owns the
//! terminal: a self-upgrade, or a plugin named by `.hephconfig`.
//!
//! A [`DownloadUi`] draws one line on stderr for every download it tracks,
//! redraws it in place, and wipes it once the last one ends, so nothing is left
//! on screen:
//!
//! ```text
//! ⠹ downloading plugin go (+1 more) 3.1 MiB/8.0 MiB
//! ```
//!
//! When stderr is not a terminal it draws nothing: each download and each retry
//! is logged instead, so a CI log gets one line apiece and no cursor codes.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

const FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// How often the line is redrawn while a download is live.
const TICK: Duration = Duration::from_millis(80);

/// Clears the current terminal line and returns the cursor to its start.
const WIPE: &str = "\r\x1b[K";

/// The indicator for a group of downloads that may run in parallel. Dropping
/// it stops the redraw and wipes the line.
pub struct DownloadUi {
    shared: Arc<Shared>,
    /// Started by the first download, so a run that downloads nothing starts
    /// no thread.
    painter: OnceLock<JoinHandle<()>>,
}

impl std::fmt::Debug for DownloadUi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DownloadUi")
            .field("draws", &self.shared.screen.is_some())
            .field("live", &lock(&self.shared.live).len())
            .finish()
    }
}

struct Shared {
    /// Where the line is drawn; `None` logs instead.
    screen: Option<Mutex<Screen>>,
    live: Mutex<Vec<Arc<Track>>>,
    done: AtomicBool,
}

struct Screen {
    out: Box<dyn Write + Send>,
    frame: usize,
    /// Whether a line is on screen that the next draw or wipe must clear.
    drawn: bool,
}

#[derive(Debug)]
struct Track {
    label: String,
    downloaded: AtomicU64,
    /// 0 until the server announces a length.
    total: AtomicU64,
    /// Shown after the bytes, such as a pending retry.
    note: Mutex<Option<String>>,
}

/// One download's state, read for one redraw.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    label: String,
    downloaded: u64,
    total: u64,
    note: Option<String>,
}

impl DownloadUi {
    /// Draws on stderr when it is a terminal, and logs otherwise.
    pub fn stderr() -> Self {
        let out = std::io::stderr()
            .is_terminal()
            .then(|| Box::new(std::io::stderr()) as Box<dyn Write + Send>);
        Self::new(out)
    }

    /// Draws on `out`, or logs when it is `None`.
    pub fn new(out: Option<Box<dyn Write + Send>>) -> Self {
        Self {
            shared: Arc::new(Shared {
                screen: out.map(|out| {
                    Mutex::new(Screen {
                        out,
                        frame: 0,
                        drawn: false,
                    })
                }),
                live: Mutex::new(Vec::new()),
                done: AtomicBool::new(false),
            }),
            painter: OnceLock::new(),
        }
    }

    /// Track a download named `label` (`heph v1.2.3`, `plugin go`) until the
    /// returned handle drops. The line shows it at once.
    pub fn start(&self, label: impl Into<String>) -> Download<'_> {
        let track = Arc::new(Track {
            label: label.into(),
            downloaded: AtomicU64::new(0),
            total: AtomicU64::new(0),
            note: Mutex::new(None),
        });
        if self.shared.screen.is_none() {
            tracing::info!("downloading {}", track.label);
        } else {
            lock(&self.shared.live).push(Arc::clone(&track));
            self.shared.draw();
            self.painter.get_or_init(|| {
                let shared = Arc::clone(&self.shared);
                std::thread::spawn(move || shared.paint_until_done())
            });
        }
        Download { ui: self, track }
    }
}

impl Drop for DownloadUi {
    fn drop(&mut self) {
        self.shared.done.store(true, Ordering::SeqCst);
        if let Some(painter) = self.painter.take() {
            painter.thread().unpark();
            drop(painter.join());
        }
    }
}

impl Shared {
    fn paint_until_done(&self) {
        while !self.done.load(Ordering::SeqCst) {
            std::thread::park_timeout(TICK);
            self.draw();
        }
        if let Some(screen) = &self.screen {
            lock(screen).wipe();
        }
    }

    /// Redraw the line from the live downloads, or wipe it when there are none.
    fn draw(&self) {
        let Some(screen) = &self.screen else {
            return;
        };
        let live: Vec<Snapshot> = lock(&self.live).iter().map(|t| t.snapshot()).collect();
        let mut screen = lock(screen);
        if live.is_empty() || self.done.load(Ordering::SeqCst) {
            screen.wipe();
            return;
        }
        let glyph = FRAMES.get(screen.frame % FRAMES.len()).unwrap_or(&"");
        screen.frame = screen.frame.wrapping_add(1);
        let line = status_line(glyph, &live);
        // A draw that fails (stderr closed) loses only the indicator.
        drop(write!(screen.out, "\r{line}\x1b[K"));
        drop(screen.out.flush());
        screen.drawn = true;
    }
}

impl Screen {
    fn wipe(&mut self) {
        if std::mem::take(&mut self.drawn) {
            drop(self.out.write_all(WIPE.as_bytes()));
            drop(self.out.flush());
        }
    }
}

impl Track {
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            label: self.label.clone(),
            downloaded: self.downloaded.load(Ordering::Relaxed),
            total: self.total.load(Ordering::Relaxed),
            note: lock(&self.note).clone(),
        }
    }
}

/// One tracked download. Dropping it takes it off the line.
#[derive(Debug)]
pub struct Download<'a> {
    ui: &'a DownloadUi,
    track: Arc<Track>,
}

impl Download<'_> {
    /// The body's announced length; pass it as [`Fetcher::get`]'s
    /// `on_content_length`.
    ///
    /// [`Fetcher::get`]: crate::Fetcher::get
    pub fn set_total(&self, len: u64) {
        self.track.total.store(len, Ordering::Relaxed);
    }

    /// `bytes` more arrived, for a caller that counts them itself rather than
    /// through [`count`](Self::count).
    pub fn wrote(&self, bytes: u64) {
        self.track.downloaded.fetch_add(bytes, Ordering::Relaxed);
    }

    /// `inner`, counting each byte written into this download's progress.
    pub fn count<'w, W: Write + Send + ?Sized>(
        &'w self,
        inner: &'w mut W,
    ) -> impl Write + Send + 'w {
        Counting {
            inner,
            track: &self.track,
        }
    }

    /// Attempt `attempt` failed with `err`, and the next starts after `wait`.
    /// The line says so until the next attempt [`restart`](Self::restart)s; a
    /// log gets a warning.
    pub fn retrying(&self, attempt: usize, wait: Duration, err: &anyhow::Error) {
        if self.ui.shared.screen.is_none() {
            tracing::warn!(
                download = self.track.label,
                attempt,
                retry_in_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
                error = format!("{err:#}"),
                "download failed, retrying"
            );
            return;
        }
        let why =
            crate::http_status(err).map_or_else(|| "failed".to_owned(), |s| format!("HTTP {s}"));
        *lock(&self.track.note) =
            Some(format!("{why}, retrying in {}s", wait.as_secs_f64().ceil()));
        self.ui.shared.draw();
    }

    /// A new attempt: the bytes count from zero again and any note is cleared.
    pub fn restart(&self) {
        self.track.downloaded.store(0, Ordering::Relaxed);
        self.track.total.store(0, Ordering::Relaxed);
        *lock(&self.track.note) = None;
    }
}

impl Drop for Download<'_> {
    fn drop(&mut self) {
        let mut live = lock(&self.ui.shared.live);
        live.retain(|t| !Arc::ptr_eq(t, &self.track));
        drop(live);
        self.ui.shared.draw();
    }
}

struct Counting<'w, W: ?Sized> {
    inner: &'w mut W,
    track: &'w Track,
}

impl<W: Write + ?Sized> Write for Counting<'_, W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(data)?;
        self.track.downloaded.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// The line's text, without cursor codes: the first download's label, how many
/// others run beside it, the bytes of all of them, and the first note.
fn status_line(glyph: &str, live: &[Snapshot]) -> String {
    let Some(first) = live.first() else {
        return String::new();
    };
    let mut line = format!("{glyph} downloading {}", first.label);
    if live.len() > 1 {
        line.push_str(&format!(" (+{} more)", live.len() - 1));
    }
    let downloaded: u64 = live.iter().map(|s| s.downloaded).sum();
    line.push(' ');
    line.push_str(&fmt_bytes(downloaded));
    // A total is shown only when every download announced one: a partial sum
    // would read as the whole.
    if live.iter().all(|s| s.total > 0) {
        let total: u64 = live.iter().map(|s| s.total).sum();
        line.push('/');
        line.push_str(&fmt_bytes(total));
    }
    if let Some(note) = live.iter().find_map(|s| s.note.as_deref()) {
        line.push_str(" · ");
        line.push_str(note);
    }
    line
}

/// A byte count for the line.
fn fmt_bytes(n: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    let bytes = n as f64;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{:.0} KiB", bytes / KIB)
    } else {
        format!("{n} B")
    }
}

/// The indicator must keep drawing after a thread panicked holding a lock: the
/// state behind each one is a few counters, valid at every step.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::{DownloadUi, Snapshot, WIPE, fmt_bytes, status_line};
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    /// A terminal stand-in: everything drawn, readable afterwards.
    #[derive(Clone, Default)]
    struct Screen(Arc<Mutex<Vec<u8>>>);

    impl Write for Screen {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            super::lock(&self.0).extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Screen {
        fn text(&self) -> String {
            String::from_utf8_lossy(&super::lock(&self.0)).into_owned()
        }
    }

    fn snap(label: &str, downloaded: u64, total: u64) -> Snapshot {
        Snapshot {
            label: label.to_owned(),
            downloaded,
            total,
            note: None,
        }
    }

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn fmt_bytes_scales_by_unit() {
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(2048), "2 KiB");
        assert_eq!(fmt_bytes(3 * MIB + 100 * 1024), "3.1 MiB");
    }

    #[test]
    fn one_download_shows_its_total_when_known() {
        assert_eq!(
            status_line("⠹", &[snap("heph v1.2.3", MIB, 8 * MIB)]),
            "⠹ downloading heph v1.2.3 1.0 MiB/8.0 MiB"
        );
    }

    #[test]
    fn one_download_without_a_length_shows_what_arrived() {
        assert_eq!(
            status_line("⠋", &[snap("heph v2.0.0", 4096, 0)]),
            "⠋ downloading heph v2.0.0 4 KiB"
        );
    }

    #[test]
    fn parallel_downloads_sum_their_bytes_and_count_the_rest() {
        let live = [
            snap("plugin go", MIB, 8 * MIB),
            snap("plugin registry", 2 * MIB, 8 * MIB),
            snap("plugin ci", 0, 0),
        ];
        // One length is unknown, so no total: a partial one would read as all.
        assert_eq!(
            status_line("⠹", &live),
            "⠹ downloading plugin go (+2 more) 3.0 MiB"
        );
        assert_eq!(
            status_line("⠹", &live[..2]),
            "⠹ downloading plugin go (+1 more) 3.0 MiB/16.0 MiB"
        );
    }

    #[test]
    fn a_pending_retry_is_on_the_line() {
        let mut retry = snap("plugin registry", 0, 0);
        retry.note = Some("HTTP 503, retrying in 2s".to_owned());
        assert_eq!(
            status_line("⠹", &[snap("plugin go", 0, 0), retry]),
            "⠹ downloading plugin go (+1 more) 0 B · HTTP 503, retrying in 2s"
        );
    }

    /// The line appears as soon as a download starts, counts the bytes written
    /// through it, and is wiped once the indicator drops.
    #[test]
    fn draws_while_live_and_leaves_nothing_behind() {
        let screen = Screen::default();
        let ui = DownloadUi::new(Some(Box::new(screen.clone())));
        let dl = ui.start("plugin go");
        assert!(
            screen.text().contains("downloading plugin go 0 B"),
            "drawn at start: {:?}",
            screen.text()
        );

        dl.set_total(4096);
        let mut sink = Vec::new();
        dl.count(&mut sink).write_all(&[0; 2048]).expect("write");
        assert_eq!(sink.len(), 2048);
        assert_eq!(dl.track.snapshot().downloaded, 2048);
        ui.shared.draw();
        assert!(
            screen.text().contains("downloading plugin go 2 KiB/4 KiB"),
            "{:?}",
            screen.text()
        );

        let err = anyhow::anyhow!("connection refused");
        dl.retrying(1, std::time::Duration::from_millis(1500), &err);
        assert!(
            screen.text().contains("failed, retrying in 2s"),
            "{:?}",
            screen.text()
        );
        dl.restart();
        assert_eq!(
            dl.track.snapshot(),
            super::Snapshot {
                label: "plugin go".to_owned(),
                downloaded: 0,
                total: 0,
                note: None,
            }
        );

        drop(dl);
        drop(ui);
        assert!(
            screen.text().ends_with(WIPE),
            "the line must be wiped: {:?}",
            screen.text()
        );
    }

    /// Off a terminal nothing is drawn and no thread starts.
    #[test]
    fn draws_nothing_without_a_terminal() {
        let ui = DownloadUi::new(None);
        let dl = ui.start("plugin go");
        dl.count(&mut Vec::new()).write_all(b"x").expect("write");
        drop(dl);
        assert!(ui.painter.get().is_none());
    }

    /// A run that downloads nothing draws nothing and starts no thread.
    #[test]
    fn an_unused_indicator_draws_nothing() {
        let screen = Screen::default();
        drop(DownloadUi::new(Some(Box::new(screen.clone()))));
        assert_eq!(screen.text(), "");
    }
}
