//! What slow lazy fetches delay, and what they do not. A slow download is a
//! named pipe that has no writer yet: the fetch that opens it waits until the
//! test writes.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hplugin_store::{Checksum, Encoding, FileSource, MAX_CONCURRENT_DOWNLOADS};
use sha2::Digest as _;

use super::*;

/// Far more than any step takes, so that a step that never ends is a failure.
const NEVER: Duration = Duration::from_secs(60);

fn variant(bytes: &[u8]) -> Variant {
    Variant {
        encoding: Encoding::Identity,
        executable: false,
        checksum: Checksum::from_digest(sha2::Sha256::digest(bytes).into()),
    }
}

fn fetch(
    fetches: &Arc<AssetFetches>,
    store: &Store,
    bytes: &[u8],
    from: &Path,
) -> BoxFuture<'static, anyhow::Result<Arc<HeldAsset>>> {
    let lazy = Lazy {
        plugin: "p".to_owned(),
        asset: "a".to_owned(),
        from: LazyFrom::File(from.to_owned()),
        backoff: &[],
    };
    fetches.ensure(store, variant(bytes), lazy, Who::default())
}

/// Downloads that wait for the test: each a pipe, and the bytes it is to carry.
struct Slow {
    waiting: Vec<(PathBuf, Vec<u8>)>,
    running: Vec<(std::fs::File, Vec<u8>)>,
}

impl Slow {
    fn new(dir: &Path, count: usize) -> Self {
        let waiting: Vec<_> = (0..count)
            .map(|i| (dir.join(format!("pipe{i}")), format!("{i}").into_bytes()))
            .collect();
        let made = std::process::Command::new("mkfifo")
            .args(waiting.iter().map(|(pipe, _)| pipe))
            .status()
            .expect("run mkfifo");
        assert!(made.success());
        Self {
            waiting,
            running: Vec::new(),
        }
    }

    /// Finds the downloads that have started: a pipe opens for writing,
    /// without waiting, only once a reader has it.
    fn look(&mut self) {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut waiting = Vec::new();
        for (pipe, bytes) in self.waiting.drain(..) {
            match std::fs::File::options()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&pipe)
            {
                Ok(writer) => self.running.push((writer, bytes)),
                Err(err) if err.raw_os_error() == Some(libc::ENXIO) => {
                    waiting.push((pipe, bytes));
                }
                Err(err) => panic!("open {}: {err}", pipe.display()),
            }
        }
        self.waiting = waiting;
    }

    /// Waits until as many run as may, and checks that no more do.
    async fn until_full(&mut self) {
        let full = MAX_CONCURRENT_DOWNLOADS.min(self.waiting.len() + self.running.len());
        while self.running.len() < full {
            tokio::time::sleep(Duration::from_millis(1)).await;
            self.look();
        }
        self.look();
        assert_eq!(self.running.len(), full, "downloads at once");
    }

    /// Ends every download, one after the other.
    async fn finish(&mut self) {
        loop {
            self.until_full().await;
            let Some((mut writer, bytes)) = self.running.pop() else {
                return;
            };
            writer.write_all(&bytes).expect("write to the pipe");
        }
    }
}

/// With more slow downloads than the shared pool has slots, a job of the pool
/// still runs, and so does the fetch of a file the store has. No more than
/// [`MAX_CONCURRENT_DOWNLOADS`] run at once, and all of them end.
#[tokio::test]
async fn slow_downloads_hold_up_nothing_else() {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let store = Store::new(dir.path().join("store"));
    let fetches = Arc::new(AssetFetches::default());

    let stored = b"stored";
    let file = dir.path().join("stored");
    std::fs::write(&file, stored).expect("write");
    // As an earlier heph would store it: this engine's `fetches` does not
    // hold it.
    drop(
        store
            .ensure(&variant(stored), &FileSource::new(&file), &|| false)
            .expect("stored"),
    );

    let mut slow = Slow::new(dir.path(), hcore::blocking::concurrency_limit() + 1);
    let mut downloads = tokio::task::JoinSet::new();
    for (pipe, bytes) in &slow.waiting {
        downloads.spawn(fetch(&fetches, &store, bytes, pipe));
    }
    tokio::time::timeout(NEVER, slow.until_full())
        .await
        .expect("the downloads start");

    let job = tokio::time::timeout(NEVER / 6, hcore::blocking::run(|| ())).await;
    let cached = tokio::time::timeout(NEVER / 6, fetch(&fetches, &store, stored, &file)).await;

    // Before the checks, so that a failed one leaves no thread at a pipe.
    tokio::time::timeout(NEVER, slow.finish())
        .await
        .expect("every download gets its turn");
    while let Some(download) = downloads.join_next().await {
        download.expect("join").expect("download");
    }
    assert!(job.is_ok(), "a job of the pool waits for the downloads");
    cached
        .expect("a file the store has waits for the downloads")
        .expect("stored");
}

/// A panic in a fetch is an error for who waits on it, and frees its turn.
#[tokio::test]
async fn a_panic_is_an_error() {
    for _ in 0..=MAX_CONCURRENT_DOWNLOADS {
        let err = on_own_thread(|| -> anyhow::Result<()> { panic!("a fetch's panic") })
            .await
            .expect_err("a panic");
        assert_eq!(err.to_string(), "the fetch panicked");
    }
}
