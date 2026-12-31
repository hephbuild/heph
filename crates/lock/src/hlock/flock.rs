//! Filesystem lock backend built on `flock(2)`.
//!
//! `flock` locks are advisory. They belong to the *open file description* and
//! are not recursive within a process: a second lock on the same fd only
//! converts the mode. So all in-process guards of an [`FLockState`] share one
//! fd, and a reference count decides when to release the lock. `flock` itself
//! provides the exclusion between processes.
//!
//! ## Cancellable blocking acquire
//!
//! A cancellation token cannot interrupt a plain `flock` wait, so a cancelled
//! wait would leak a blocked thread. The blocking acquire polls with `LOCK_NB`
//! instead, and checks the token on each iteration. The async backoff between
//! polls doubles from 1ms to [`MAX_BACKOFF`]. A waiter can therefore wake up to
//! `MAX_BACKOFF` late, which is acceptable for coarse build locks.
//!
//! ## Delete on unlock
//!
//! The release of an *exclusive* lock unlinks the lock file, so that it does not
//! stay on disk. This is racy on its own. A waiter can win the lock on the
//! unlinked inode while a new process locks a new file at the same path, and
//! then there are two holders. Two invariants prevent this:
//!
//! 1. The unlink happens *while the lock is still held* (before `LOCK_UN`), so
//!    the removed inode is exactly the one being released.
//! 2. Every fresh acquire calls `stat` on the path after it takes the lock. If
//!    the inode of the locked fd is not the one at the path, the file was
//!    unlinked: the acquire releases the lock and retries.
//!
//! Only the release of an exclusive lock deletes the file. The release of a read
//! lock never does, because a reader in another process can still hold its lock
//! on the inode. A new writer would then lock a new file at the same path beside
//! that reader. A writer holds the lock only when there are no readers, so its
//! delete never removes the inode of a live holder.

use crate::hlock::traits::{Ctoken, Lock, RWLock};
use anyhow::{Context, Result};
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hplugin::error::CancelledError;
use libc::c_int;
use parking_lot::Mutex;
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const MAX_BACKOFF: Duration = Duration::from_millis(100);

/// Limit on the re-open attempts when a fresh acquire keeps locking stale
/// (unlinked) inodes. Each attempt means that a releaser deleted the file in the
/// short time between our open and our lock, so a few are enough in practice.
/// Past the limit, the caller's backoff retries.
const STALE_RETRIES: usize = 16;

#[derive(Debug)]
struct FdState {
    /// Open while any in-process guard is held; closed (releasing the lock)
    /// when `readers == 0 && !writer`.
    file: Option<File>,
    readers: usize,
    writer: bool,
    /// Whether the warning about [`STALE_RETRIES`] was logged since the last
    /// successful acquire. `poll_acquire` calls `try_lock_fresh` on each backoff
    /// round, so a permanently stale path reaches the limit about ten times a
    /// second. The first time logs at `warn!`, the repeats at `debug!`.
    stale_warned: bool,
    /// Test-only: number of remaining [`FLockState::fd_matches_path`] calls that
    /// must report "stale" regardless of the real inodes.
    ///
    /// A real stale inode needs a releaser to `unlink` between our `open` and our
    /// `flock`. Nothing in-process can schedule that, and a test that races for
    /// it could pass without reaching it. The field is in `FdState` so that it
    /// is only reachable under the `fd` mutex.
    #[cfg(test)]
    force_stale: usize,
}

#[derive(Debug)]
struct FLockState {
    path: PathBuf,
    fd: Mutex<FdState>,
}

impl FLockState {
    fn new(path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            path,
            fd: Mutex::new(FdState {
                file: None,
                readers: 0,
                writer: false,
                stale_warned: false,
                #[cfg(test)]
                force_stale: 0,
            }),
        })
    }

    /// Open the lock file if not already open, returning its raw fd.
    fn ensure_open(&self, st: &mut FdState) -> Result<RawFd> {
        if st.file.is_none() {
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&self.path)
                .with_context(|| format!("opening flock file {}", self.path.display()))?;
            st.file = Some(f);
        }
        Ok(st.file.as_ref().expect("just opened").as_raw_fd())
    }

    /// Drop the fd when no guard is held, releasing the OS lock.
    fn maybe_close(&self, st: &mut FdState) {
        if st.readers == 0 && !st.writer {
            self.discard_fd(st);
        }
    }

    /// Unconditionally release the OS lock and close the fd. Used both to drop
    /// the fd when no guard remains and to abandon a stale (unlinked) fd before
    /// re-opening.
    fn discard_fd(&self, st: &mut FdState) {
        if let Some(f) = &st.file {
            // For clarity only: the close below also releases the lock.
            // SAFETY: `f` owns a valid open fd for the duration of this call.
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        }
        st.file = None;
    }

    /// Whether the open fd still names the inode at `path`. `false` means that a
    /// releaser unlinked the file between our open and our lock. We then hold a
    /// lock on a dead inode and must re-open.
    fn fd_matches_path(&self, st: &mut FdState) -> Result<bool> {
        // The test injection is *inside* this function, before the real
        // comparison, so that the retry tests fail if this body always returns
        // `Ok(true)`.
        #[cfg(test)]
        if st.force_stale > 0 {
            st.force_stale -= 1;
            return Ok(false);
        }
        let f = st.file.as_ref().context("fd must be open to validate")?;
        let fd_meta = f.metadata().context("fstat-ing held lock fd")?;
        match std::fs::metadata(&self.path) {
            Ok(path_meta) => {
                Ok(path_meta.dev() == fd_meta.dev() && path_meta.ino() == fd_meta.ino())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(anyhow::Error::new(e))
                .with_context(|| format!("stat-ing lock file {}", self.path.display())),
        }
    }

    /// Open the file, take a non-blocking `flock(op)` and check the inode. Retry
    /// when the inode is stale (unlinked). Only valid when no in-process guard is
    /// held. `Ok(true)` leaves the fd open and locked. `Ok(false)` means that the
    /// lock would block, or that every retry was stale, and the fd is closed.
    fn try_lock_fresh(&self, st: &mut FdState, op: c_int) -> Result<bool> {
        for _ in 0..STALE_RETRIES {
            let fd = self.ensure_open(st)?;
            if !flock_nb(fd, op)? {
                // This fd acquired nothing, so close it without a `LOCK_UN`. That
                // syscall would be wasted on *every* failed poll of a contended
                // acquire.
                st.file = None;
                return Ok(false);
            }
            if self.fd_matches_path(st)? {
                st.stale_warned = false;
                return Ok(true);
            }
            // A releaser already unlinked this file. Drop it and retry with a
            // fresh open, which creates the path again.
            self.discard_fd(st);
        }
        // This reports would-block on purpose, because staleness is normally
        // transient. The blocking callers retry forever, and the `try_*` callers
        // report "busy". Without the log, a path that is *permanently* stale
        // would retry forever with no sign of it.
        //
        // Only the first time warns. `poll_acquire` calls this on each backoff
        // round, so a permanently stale path would otherwise warn about ten times
        // a second per addr until the run ends.
        if st.stale_warned {
            tracing::debug!(
                path = %self.path.display(),
                retries = STALE_RETRIES,
                "lock file still being unlinked under us"
            );
        } else {
            st.stale_warned = true;
            tracing::warn!(
                path = %self.path.display(),
                retries = STALE_RETRIES,
                "lock file kept being unlinked under us; reporting it busy"
            );
        }
        Ok(false)
    }

    /// Non-blocking shared-lock attempt. `Ok(true)` on acquire (readers
    /// incremented), `Ok(false)` if held elsewhere.
    fn try_acquire_read(&self) -> Result<bool> {
        let mut st = self.fd.lock();
        if st.writer {
            return Ok(false);
        }
        if st.readers > 0 {
            st.readers += 1;
            return Ok(true);
        }
        if self.try_lock_fresh(&mut st, libc::LOCK_SH)? {
            st.readers = 1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Non-blocking exclusive-lock attempt.
    fn try_acquire_write(&self) -> Result<bool> {
        let mut st = self.fd.lock();
        if st.writer || st.readers > 0 {
            return Ok(false);
        }
        if self.try_lock_fresh(&mut st, libc::LOCK_EX)? {
            st.writer = true;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Overwrite the lock file's contents through the already-open lock fd. Only
    /// valid while a guard is held, because the fd is open exactly then.
    ///
    /// **Truncate first, then write.** The order decides what a reader in another
    /// process can see in between. If the write came first, the end of a longer
    /// old payload would stay in place, and the mix of new and old bytes can look
    /// like a complete payload. With the truncate first, a reader sees only a
    /// strict prefix of the new payload, which a framed reader can always reject.
    /// `result_lock::read_pid` depends on this order.
    ///
    /// The write is positioned (`pwrite`). Every in-process guard shares this open
    /// file description, and a seek here would move the offset for all of them. It
    /// also saves the `lseek`.
    ///
    /// Both errors name the lock file. The caller holds only a guard, so with
    /// several addrs in flight it cannot tell which lock an `ENOSPC` or `EIO`
    /// belongs to.
    fn write_contents(&self, bytes: &[u8]) -> Result<()> {
        let st = self.fd.lock();
        let f = st
            .file
            .as_ref()
            .context("write_contents requires a held lock (fd open)")?;
        f.set_len(0)
            .with_context(|| format!("emptying lock file {}", self.path.display()))?;
        f.write_all_at(bytes, 0)
            .with_context(|| format!("writing contents of lock file {}", self.path.display()))?;
        Ok(())
    }

    fn release_read(&self) {
        let mut st = self.fd.lock();
        debug_assert!(st.readers > 0, "read guard released without a read lock");
        st.readers = st.readers.saturating_sub(1);
        self.maybe_close(&mut st);
    }

    fn release_write(&self) {
        let mut st = self.fd.lock();
        st.writer = false;
        // Delete the lock file *while still holding the exclusive lock*. A waiter
        // that then locks this inode fails its inode check and re-opens, and a
        // fresh acquire creates a new file. A missing file is fine.
        //
        // Do not change this order: no test can catch it. An unlink after
        // `LOCK_UN` brings back the race with two holders that the module doc
        // describes, but it leaves the same end state, so every test still passes.
        if st.file.is_some() {
            match std::fs::remove_file(&self.path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::debug!(error = %e, path = %self.path.display(), "removing lock file on unlock")
                }
            }
        }
        self.maybe_close(&mut st);
    }

    #[cfg(test)]
    fn counts(&self) -> (usize, bool, bool) {
        let st = self.fd.lock();
        (st.readers, st.writer, st.file.is_some())
    }

    /// `(dev, ino)` of the currently held fd, or `None` when none is open.
    /// Tests assert on this and not on [`fd_matches_path`](Self::fd_matches_path),
    /// which is the check under test: they would pass even if it always returned
    /// `Ok(true)`.
    #[cfg(test)]
    fn held_ids(&self) -> Option<(u64, u64)> {
        let st = self.fd.lock();
        let meta = st
            .file
            .as_ref()?
            .metadata()
            .expect("fstat-ing held lock fd");
        Some((meta.dev(), meta.ino()))
    }

    /// Make the next `n` inode checks report "stale". See
    /// [`FdState::force_stale`].
    #[cfg(test)]
    fn inject_stale(&self, n: usize) {
        self.fd.lock().force_stale = n;
    }

    /// See [`FdState::stale_warned`]. It only chooses between `warn!` and
    /// `debug!`, so a test without a `tracing` subscriber can observe it only
    /// here.
    #[cfg(test)]
    fn stale_warned(&self) -> bool {
        self.fd.lock().stale_warned
    }

    /// How many injected stale checks are not yet consumed.
    #[cfg(test)]
    fn pending_stale(&self) -> usize {
        self.fd.lock().force_stale
    }

    /// Current offset of the open file description, which every in-process guard
    /// shares. [`write_contents`](Self::write_contents) must not move it.
    #[cfg(test)]
    fn stream_pos(&self) -> u64 {
        let st = self.fd.lock();
        let mut f = st
            .file
            .as_ref()
            .expect("fd must be open to read its offset");
        std::io::Seek::stream_position(&mut f).expect("stream_position on lock fd")
    }
}

/// Issue a non-blocking `flock`. `Ok(true)` on success, `Ok(false)` on
/// would-block, retrying on `EINTR`.
fn flock_nb(fd: RawFd, op: c_int) -> Result<bool> {
    loop {
        // SAFETY: `fd` is a valid open fd held alive by the caller's `FdState`.
        let r = unsafe { libc::flock(fd, op | libc::LOCK_NB) };
        if r == 0 {
            return Ok(true);
        }
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            Some(code) if code == libc::EWOULDBLOCK => return Ok(false),
            Some(code) if code == libc::EINTR => continue,
            _ => return Err(anyhow::Error::new(e).context("flock syscall failed")),
        }
    }
}

/// Poll `attempt` with async backoff until it succeeds or the token cancels.
async fn poll_acquire(
    ctoken: &(dyn Cancellable + Send + Sync),
    what: &'static str,
    mut attempt: impl FnMut() -> Result<bool>,
) -> Result<()> {
    let mut backoff = Duration::from_millis(1);
    loop {
        if ctoken.is_cancelled() {
            return Err(anyhow::Error::new(CancelledError)).context(what);
        }
        if attempt().context(what)? {
            return Ok(());
        }
        tokio::select! {
            biased;
            () = ctoken.cancelled() => return Err(anyhow::Error::new(CancelledError)).context(what),
            () = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Filesystem exclusive lock over a lock file.
#[derive(Clone, Debug)]
pub struct FLock {
    state: Arc<FLockState>,
}

impl FLock {
    /// Create a lock backed by `path`. The file is created lazily on first
    /// acquisition.
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            state: FLockState::new(path.as_ref().to_path_buf()),
        }
    }

    /// Whether *some* open file description currently holds an exclusive lock on
    /// `path`. This only probes: it never creates the file, never waits, and
    /// leaves no lock behind.
    ///
    /// The probe is a `flock(LOCK_SH | LOCK_NB)` on a fresh fd. `EWOULDBLOCK`
    /// means that an exclusive holder exists. Success means that there was none at
    /// that instant. The answer is about the *lock*, not about a process. So it
    /// stays right when a pid is reused, when a zombie still answers
    /// `kill(pid, 0)`, and when another user owns the holder.
    ///
    /// A missing file is "not held". An unlinked inode can still carry a lock, but
    /// [`release_write`](FLockState::release_write) unlinks *before* `LOCK_UN`. So
    /// without a path, a holder is already releasing, or it never created the
    /// file.
    ///
    /// On a local filesystem a `flock` lock belongs to the open file description,
    /// so a lock that this process holds through another fd reads as held. Over
    /// NFS, Linux emulates `flock` with `fcntl` locks, which are per process, and
    /// such a lock would read as not held. macOS does not emulate. This module
    /// does not promise exclusion between processes on NFS.
    ///
    /// The answer is a snapshot: the holder may release right after the probe. Use
    /// it for diagnostics only. To decide who may proceed, use [`try_lock`].
    ///
    /// [`try_lock`]: Lock::try_lock
    pub fn is_path_held(path: impl AsRef<Path>) -> Result<bool> {
        let path = path.as_ref();
        let f = match OpenOptions::new().read(true).open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(anyhow::Error::new(e))
                    .with_context(|| format!("opening lock file {} to probe", path.display()));
            }
        };
        let held = !flock_nb(f.as_raw_fd(), libc::LOCK_SH)
            .with_context(|| format!("probing lock file {}", path.display()))?;
        if !held {
            // The probe took the shared lock, so release it. For this short time a
            // concurrent `LOCK_EX|LOCK_NB` can report busy, which costs its caller
            // one backoff round.
            // SAFETY: `f` owns a valid open fd for the duration of this call.
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        }
        Ok(held)
    }
}

/// Filesystem reader/writer lock over a lock file.
#[derive(Clone, Debug)]
pub struct FRWLock {
    state: Arc<FLockState>,
}

impl FRWLock {
    /// Create a reader/writer lock backed by `path`.
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            state: FLockState::new(path.as_ref().to_path_buf()),
        }
    }

    /// Whether *some* open file description holds `path` in **either** mode: a
    /// writer, or one or more readers. [`FLock::is_path_held`] cannot see readers,
    /// because its `LOCK_SH` probe coexists with them. This one probes with
    /// `LOCK_EX | LOCK_NB`, which any holder refuses.
    ///
    /// The rest of the contract is the same. It never creates the file, a missing
    /// file is "not held", and the answer is a snapshot for diagnostics only. The
    /// probe holds `LOCK_EX` for a short time, so a concurrent non-blocking
    /// acquire can report busy once, which costs it one backoff round.
    pub fn is_path_locked(path: impl AsRef<Path>) -> Result<bool> {
        let path = path.as_ref();
        let f = match OpenOptions::new().read(true).open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(anyhow::Error::new(e))
                    .with_context(|| format!("opening lock file {} to probe", path.display()));
            }
        };
        let locked = !flock_nb(f.as_raw_fd(), libc::LOCK_EX)
            .with_context(|| format!("probing lock file {}", path.display()))?;
        if !locked {
            // SAFETY: `f` owns a valid open fd for the duration of this call.
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        }
        Ok(locked)
    }
}

/// Shared read guard; releases the read lock on drop.
#[derive(Debug)]
pub struct FReadGuard {
    state: Arc<FLockState>,
}

impl Drop for FReadGuard {
    fn drop(&mut self) {
        self.state.release_read();
    }
}

/// Exclusive write guard; releases the write lock on drop.
#[derive(Debug)]
pub struct FWriteGuard {
    state: Arc<FLockState>,
}

impl FWriteGuard {
    /// Overwrite the lock file's contents through the held lock fd, without
    /// opening the path again. The guard is exclusive, so no other writer races
    /// this.
    pub fn write_contents(&self, bytes: &[u8]) -> Result<()> {
        self.state.write_contents(bytes)
    }
}

impl Drop for FWriteGuard {
    fn drop(&mut self) {
        self.state.release_write();
    }
}

#[async_trait]
impl Lock for FLock {
    type Guard = FWriteGuard;

    async fn lock(&self, ctoken: Ctoken<'_>) -> Result<FWriteGuard> {
        let state = Arc::clone(&self.state);
        poll_acquire(ctoken, "acquiring file lock", || state.try_acquire_write()).await?;
        Ok(FWriteGuard {
            state: Arc::clone(&self.state),
        })
    }

    fn try_lock(&self) -> Result<Option<FWriteGuard>> {
        Ok(self.state.try_acquire_write()?.then(|| FWriteGuard {
            state: Arc::clone(&self.state),
        }))
    }
}

#[async_trait]
impl RWLock for FRWLock {
    type ReadGuard = FReadGuard;
    type WriteGuard = FWriteGuard;

    async fn read(&self, ctoken: Ctoken<'_>) -> Result<FReadGuard> {
        let state = Arc::clone(&self.state);
        poll_acquire(ctoken, "acquiring file read lock", || {
            state.try_acquire_read()
        })
        .await?;
        Ok(FReadGuard {
            state: Arc::clone(&self.state),
        })
    }

    async fn write(&self, ctoken: Ctoken<'_>) -> Result<FWriteGuard> {
        let state = Arc::clone(&self.state);
        poll_acquire(ctoken, "acquiring file write lock", || {
            state.try_acquire_write()
        })
        .await?;
        Ok(FWriteGuard {
            state: Arc::clone(&self.state),
        })
    }

    fn try_read(&self) -> Result<Option<FReadGuard>> {
        Ok(self.state.try_acquire_read()?.then(|| FReadGuard {
            state: Arc::clone(&self.state),
        }))
    }

    fn try_write(&self) -> Result<Option<FWriteGuard>> {
        Ok(self.state.try_acquire_write()?.then(|| FWriteGuard {
            state: Arc::clone(&self.state),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use std::time::Duration;

    fn ct() -> StdCancellationToken {
        StdCancellationToken::new()
    }

    #[tokio::test]
    async fn in_process_read_count_keeps_fd_until_last_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let l = FRWLock::new(dir.path().join("lock"));

        let r1 = l.read(&ct()).await.unwrap();
        let r2 = l.read(&ct()).await.unwrap();
        assert_eq!(l.state.counts().0, 2, "two in-process readers");
        // A writer on the SAME instance is blocked while readers are held.
        assert!(l.try_write().unwrap().is_none());

        drop(r1);
        assert_eq!(l.state.counts().0, 1);
        drop(r2);
        let (readers, writer, fd_open) = l.state.counts();
        assert_eq!((readers, writer, fd_open), (0, false, false), "fd closed");

        assert!(
            l.try_write().unwrap().is_some(),
            "writer after readers drain"
        );
    }

    #[tokio::test]
    async fn cross_instance_contention() {
        // Two independent instances on the same path model two processes:
        // each has its own open file description, so flock contends.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");
        let a = FRWLock::new(&path);
        let b = FRWLock::new(&path);

        let held = a.read(&ct()).await.unwrap();
        assert!(b.try_write().unwrap().is_none(), "EX blocked by other SH");
        assert!(
            b.try_read().unwrap().is_some(),
            "SH shared across instances"
        );

        drop(held);
        assert!(b.try_write().unwrap().is_some(), "EX ok after SH released");
    }

    #[tokio::test]
    async fn cross_instance_shared_read_is_blocked_by_a_writer() {
        // Only this test takes the would-block return of `try_lock_fresh` on the
        // *read* path. If the refused fd stayed open there, it would stay open
        // for the lifetime of the instance.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");
        let a = FRWLock::new(&path);
        let b = FRWLock::new(&path);

        let held = a.try_write().unwrap().expect("free lock acquires");
        assert!(b.try_read().unwrap().is_none(), "SH blocked by other EX");
        let (readers, writer, fd_open) = b.state.counts();
        assert_eq!(
            (readers, writer, fd_open),
            (0, false, false),
            "a refused read must leave no fd behind"
        );

        drop(held);
        assert!(b.try_read().unwrap().is_some(), "SH ok after EX released");
    }

    #[tokio::test]
    async fn write_contents_persists_and_truncates_through_held_fd() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");
        let l = FLock::new(&path);

        let g = l.lock(&ct()).await.unwrap();
        g.write_contents(b"123456").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"123456");

        // A shorter payload truncates the trailing bytes of the longer one.
        g.write_contents(b"42").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"42");
        drop(g);
    }

    #[tokio::test]
    async fn write_contents_targets_the_held_inode_not_the_path() {
        // The test puts a decoy file at the path, and a write that opens the path
        // again would reach the decoy. It also checks that the bytes reached the
        // held inode, so a `write_contents` that writes nothing cannot pass.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");
        let l = FLock::new(&path);

        let g = l.lock(&ct()).await.unwrap();
        // A second handle on the *held* inode, opened before the unlink, so that
        // the test can read it when the path names a different file.
        let held_inode = std::fs::File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"decoy").unwrap();

        g.write_contents(b"held").unwrap();

        let mut buf = [0u8; 4];
        held_inode
            .read_exact_at(&mut buf, 0)
            .expect("payload landed on the held inode");
        assert_eq!(&buf, b"held", "write_contents must write the held inode");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"decoy",
            "write_contents must not re-open the lock path"
        );
        drop(g);
    }

    #[tokio::test]
    async fn write_contents_leaves_the_shared_file_offset_untouched() {
        // Every in-process guard on this lock shares the open file description, so
        // the write must be positioned (`pwrite`). A `rewind` and a `write_all`
        // would leave the offset at the payload length and silently move the next
        // read of any other guard.
        let dir = tempfile::tempdir().expect("tempdir");
        let l = FLock::new(dir.path().join("lock"));

        let g = l.lock(&ct()).await.unwrap();
        assert_eq!(l.state.stream_pos(), 0, "a fresh fd starts at offset 0");

        g.write_contents(b"42").unwrap();
        assert_eq!(
            l.state.stream_pos(),
            0,
            "write_contents must not move the shared file offset"
        );
        drop(g);
    }

    #[test]
    fn write_contents_error_names_the_lock_file() {
        // Callers of `write_contents` hold only a guard and have no path to log.
        // Without the path in the error, an ENOSPC or EIO with several addrs in
        // flight does not say which lock failed.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");
        std::fs::write(&path, b"x").unwrap();

        let state = FLockState::new(path.clone());
        // A read-only file description fails on the first syscall that changes
        // the file. Which of the two syscalls that is depends on their order, so
        // the assertion checks only the path, which both errors carry.
        state.fd.lock().file = Some(std::fs::File::open(&path).unwrap());

        let err = state
            .write_contents(b"42")
            .expect_err("a read-only description cannot be modified");
        assert!(
            format!("{err}").contains(&path.display().to_string()),
            "error must name the lock file, got: {err}"
        );
    }

    #[tokio::test]
    async fn write_unlock_deletes_lock_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");
        let l = FLock::new(&path);

        let g = l.lock(&ct()).await.unwrap();
        assert!(path.exists(), "lock file present while held");
        drop(g);
        assert!(!path.exists(), "lock file removed on unlock");
    }

    #[tokio::test]
    async fn read_unlock_keeps_lock_file() {
        // The release of a read lock must NOT delete the file: a reader in another
        // process could still hold the inode, and a new writer would then lock a
        // new file at the same path at the same time.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");
        let l = FRWLock::new(&path);

        let r = l.read(&ct()).await.unwrap();
        assert!(path.exists());
        drop(r);
        assert!(path.exists(), "read release leaves the lock file in place");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serializes_across_instances_after_delete() {
        // After a holder deletes the file on release, an independent instance
        // (modeling another process) re-creates and locks it cleanly.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");
        let a = FLock::new(&path);
        let b = FLock::new(&path);

        {
            let _g = a.lock(&ct()).await.unwrap();
            assert!(path.exists());
        }
        assert!(!path.exists(), "deleted on release");

        let g = b.lock(&ct()).await.unwrap();
        assert!(path.exists(), "re-created by fresh acquire");
        let (readers, writer, fd_open) = b.state.counts();
        assert_eq!((readers, writer, fd_open), (0, true, true));
        drop(g);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn stale_locked_inode_is_discarded_and_the_live_file_reacquired() {
        // A releaser unlinked the file between our `open` and our `flock`, so our
        // lock is on a dead inode while a different one is at the path.
        //
        // Nothing in-process can schedule an unlink between `ensure_open` and
        // `flock_nb`. But `ensure_open` returns an `st.file` that is already open,
        // so the test puts the dead file there to reach the same state. This runs
        // the real inode comparison, without injection. A swap at the path before
        // `lock()` is not enough: `lock()` would open the new file, and the retry
        // would never run.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");
        let l = FLock::new(&path);

        let dead = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        let dead_ids = {
            let m = dead.metadata().unwrap();
            (m.dev(), m.ino())
        };
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"live").unwrap();
        l.state.fd.lock().file = Some(dead);

        let g = l.lock(&ct()).await.unwrap();

        let live = std::fs::metadata(&path).unwrap();
        assert_ne!(
            l.state.held_ids(),
            Some(dead_ids),
            "the dead inode must not survive the acquire"
        );
        assert_eq!(
            l.state.held_ids(),
            Some((live.dev(), live.ino())),
            "the retry must end up holding the file at the path"
        );
        drop(g);
    }

    #[tokio::test]
    async fn stale_retries_are_exhausted_rather_than_looping_forever() {
        // One stale iteration fewer than `STALE_RETRIES` still acquires. The full
        // number gives up as *would-block*, so the caller's backoff retries and
        // reports no error.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");

        let survives = FLock::new(&path);
        survives.state.inject_stale(STALE_RETRIES - 1);
        let g = survives
            .try_lock()
            .unwrap()
            .expect("one fewer than the budget still acquires");
        assert_eq!(survives.state.pending_stale(), 0, "all retries consumed");
        assert!(
            !survives.state.stale_warned(),
            "an acquire that succeeded never exhausted anything"
        );
        drop(g);

        let exhausts = FLock::new(&path);
        exhausts.state.inject_stale(STALE_RETRIES);
        assert!(
            exhausts.try_lock().unwrap().is_none(),
            "the full budget gives up"
        );
        assert_eq!(exhausts.state.pending_stale(), 0, "all retries consumed");
        assert!(
            exhausts.state.stale_warned(),
            "exhaustion latches, so the next round logs at debug instead of warn"
        );
        let (readers, writer, fd_open) = exhausts.state.counts();
        assert_eq!(
            (readers, writer, fd_open),
            (0, false, false),
            "giving up must leave no lock and no fd behind"
        );

        // When the path is not stale any more, the same instance acquires. That
        // also resets `stale_warned`, so a *later* series of stale retries warns
        // again instead of logging at debug for the rest of the process.
        let g = exhausts
            .try_lock()
            .unwrap()
            .expect("acquires once it clears");
        assert!(
            !exhausts.state.stale_warned(),
            "a successful acquire re-arms the warning"
        );
        drop(g);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn permanent_staleness_spins_cancellably_without_stranding_the_fd() {
        // `poll_acquire` retries a stale path forever, on purpose. The wait must
        // stay cancellable, and each round must close its STALE_RETRIES fds.
        let dir = tempfile::tempdir().expect("tempdir");
        let l = FLock::new(dir.path().join("lock"));
        l.state.inject_stale(usize::MAX);

        let token = ct();
        let token2 = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            token2.cancel();
        });

        let err = tokio::time::timeout(Duration::from_secs(5), l.lock(&token))
            .await
            .expect("a permanently stale path must not hang")
            .expect_err("cancellation is the only way out");
        assert!(hplugin::error::is_cancelled(&err));

        let (readers, writer, fd_open) = l.state.counts();
        assert_eq!(
            (readers, writer, fd_open),
            (0, false, false),
            "clean after cancel"
        );
    }

    #[tokio::test]
    async fn is_path_held_answers_for_the_lock_not_for_a_process() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");
        let l = FLock::new(&path);

        assert!(
            !FLock::is_path_held(&path).unwrap(),
            "no file yet: nothing can hold it"
        );

        // A holder that died leaves its file, but its flock ended with the
        // process. A pid written in the file cannot show this, because a live
        // process may have the same pid by then.
        std::fs::write(&path, b"stamp\n").unwrap();
        assert!(
            !FLock::is_path_held(&path).unwrap(),
            "an unheld file is not held, whatever it contains"
        );

        // `flock` is per open file description, so our own guard is visible
        // through the probe's separate fd.
        let g = l.lock(&ct()).await.unwrap();
        assert!(
            FLock::is_path_held(&path).unwrap(),
            "held while a guard lives"
        );

        // If the probe kept a lock of its own, the `try_lock` below would fail.
        drop(g);
        assert!(
            !FLock::is_path_held(&path).unwrap(),
            "released (and unlinked) on drop"
        );
        l.try_lock()
            .unwrap()
            .expect("probing must leave no lock behind");
    }

    #[tokio::test]
    async fn is_path_held_sees_a_shared_reader_as_unheld() {
        // The probe looks for an exclusive holder, and the gateway lock is
        // exclusive. A shared reader coexists with the probe's own LOCK_SH, so it
        // reads as not held. That is why the probe is on `FLock` and not on
        // `FRWLock`.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");
        let rw = FRWLock::new(&path);

        let r = rw.read(&ct()).await.unwrap();
        assert!(!FLock::is_path_held(&path).unwrap());
        drop(r);
    }

    /// This probe also sees readers, and it leaves no lock behind: a writer
    /// acquires right after a probe that found the path free.
    #[tokio::test]
    async fn is_path_locked_sees_a_shared_reader_and_a_writer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");
        let rw = FRWLock::new(&path);
        assert!(!FRWLock::is_path_locked(&path).unwrap(), "missing file");

        let r = rw.read(&ct()).await.unwrap();
        assert!(FRWLock::is_path_locked(&path).unwrap(), "shared reader");
        drop(r);
        assert!(!FRWLock::is_path_locked(&path).unwrap(), "released");

        let w = rw.try_write().unwrap().expect("probe left no lock behind");
        assert!(FRWLock::is_path_locked(&path).unwrap(), "writer");
        drop(w);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_write_is_cancellable_and_leaves_clean_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");
        let a = FLock::new(&path);
        let b = FLock::new(&path);

        let _held = a.lock(&ct()).await.unwrap();

        let token = ct();
        let token2 = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            token2.cancel();
        });

        let res = tokio::time::timeout(Duration::from_secs(5), b.lock(&token)).await;
        let err = res
            .expect("did not hang")
            .expect_err("contended write must be cancelled");
        assert!(hplugin::error::is_cancelled(&err));

        let (readers, writer, fd_open) = b.state.counts();
        assert_eq!(
            (readers, writer, fd_open),
            (0, false, false),
            "clean after cancel"
        );
    }
}
