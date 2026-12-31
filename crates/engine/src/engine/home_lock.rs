//! The one lock over the whole home that resolutions share.
//!
//! A rebuild leaves the blobs it replaced behind, named by no manifest. A run
//! that resolved the revision before may still want them: it folds a target's
//! hashout into a key, lets go of the revision, and stages the bytes later. So
//! such blobs may only be deleted while nothing in any process is resolving:
//!
//! - A resolution holds this lock shared, from before it reads a manifest until
//!   it returns ([`HomeLock::resolving`]). It never holds it for the life of a
//!   request: a `heph run` of a server resolved long ago, and its read locks on
//!   the revisions it uses keep those.
//! - Whoever deletes superseded blobs holds it exclusively
//!   ([`HomeLock::try_reclaim`]), only ever by try, and for one bounded chunk.
//!   The one exception is `heph gc`, which deletes blobs superseded over a day
//!   ago even while the home is busy: see
//!   [`superseded`](crate::engine::superseded).
//!
//! This cannot deadlock. The exclusive side never waits for a lock while it
//! holds this one, and only the exclusive side makes the shared side wait. A
//! resolution nested in another takes the lock again, which cannot wait: the
//! outer hold already excludes every reclaim.
//!
//! On the filesystem backend it is `<home>/lock/resolve.lock`, with one file
//! descriptor however many resolutions share it.

use anyhow::{Context as _, Result};
use hcore::hasync::Cancellable;
use hlock::hlock::{
    FRWLock, FReadGuard, FWriteGuard, MemRWLock, MemReadGuard, MemWriteGuard, RWLock,
};
use hplugin::error::CancelledError;
use std::path::Path;
use std::time::Duration;

use crate::engine::result_lock::LockBackend;

/// The longest pause between two tries for the shared side. Short, because a
/// reclaim of many chunks lets go between two of them only briefly, and a
/// waiter that sleeps longer than that could miss every gap.
const SHARED_POLL_MAX: Duration = Duration::from_millis(5);

/// See the module doc.
#[derive(Debug)]
pub(crate) enum HomeLock {
    Fs(FRWLock),
    Mem(MemRWLock),
}

/// A resolution in progress: no superseded blob is deleted while it lives.
#[derive(Debug)]
#[must_use = "the resolution is covered only while this lives"]
pub(crate) enum Resolving {
    Fs {
        _guard: FReadGuard,
    },
    Mem {
        _guard: MemReadGuard,
    },
    /// The home cannot be written, or is gone: this process can delete nothing
    /// from it, and there is no lock to share with another.
    Unlocked,
}

/// No resolution is in progress in any process, and none starts while it lives.
#[derive(Debug)]
#[must_use = "resolutions are kept out only while this lives"]
pub(crate) enum Reclaiming {
    Fs { _guard: FWriteGuard },
    Mem { _guard: MemWriteGuard },
}

impl HomeLock {
    /// `lock_dir` is `<home>/lock`. The file is created on first use.
    pub(crate) fn new(backend: LockBackend, lock_dir: &Path) -> Self {
        match backend {
            LockBackend::Fs => Self::Fs(FRWLock::new(lock_dir.join("resolve.lock"))),
            LockBackend::Mem => Self::Mem(MemRWLock::new()),
        }
    }

    /// Hold the lock shared for a resolution. Waits only for a reclaim's chunk
    /// in progress.
    pub(crate) async fn resolving(
        &self,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> Result<Resolving> {
        let mut pause = Duration::from_millis(1);
        loop {
            if let Some(guard) = self.try_resolving()? {
                return Ok(guard);
            }
            tokio::select! {
                biased;
                () = ctoken.cancelled() => {
                    return Err(anyhow::Error::new(CancelledError))
                        .context("waiting for a cache cleanup to pause");
                }
                () = tokio::time::sleep(pause) => {}
            }
            pause = (pause * 2).min(SHARED_POLL_MAX);
        }
    }

    fn try_resolving(&self) -> Result<Option<Resolving>> {
        match self {
            Self::Fs(lock) => match lock.try_read() {
                Ok(guard) => Ok(guard.map(|guard| Resolving::Fs { _guard: guard })),
                Err(e) if is_unlockable(&e) => Ok(Some(Resolving::Unlocked)),
                Err(e) => Err(e).context("taking the home's resolution lock"),
            },
            Self::Mem(lock) => Ok(lock
                .try_read()?
                .map(|guard| Resolving::Mem { _guard: guard })),
        }
    }

    /// Hold the lock exclusively, to delete superseded blobs. `None` while any
    /// process is resolving, this one included, and for a home that cannot be
    /// written.
    pub(crate) fn try_reclaim(&self) -> Result<Option<Reclaiming>> {
        match self {
            Self::Fs(lock) => match lock.try_write() {
                Ok(guard) => Ok(guard.map(|guard| Reclaiming::Fs { _guard: guard })),
                Err(e) if is_unlockable(&e) => Ok(None),
                Err(e) => Err(e).context("taking the home's resolution lock to clean up"),
            },
            Self::Mem(lock) => Ok(lock
                .try_write()?
                .map(|guard| Reclaiming::Mem { _guard: guard })),
        }
    }
}

/// Whether there is no lock file to open: the home is not writable, or its lock
/// directory was deleted.
fn is_unlockable(e: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{NotFound, PermissionDenied, ReadOnlyFilesystem};
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|e| matches!(e.kind(), NotFound | PermissionDenied | ReadOnlyFilesystem))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use std::os::unix::fs::PermissionsExt as _;

    fn ct() -> StdCancellationToken {
        StdCancellationToken::new()
    }

    /// The lock as two engines see it: two instances over one file, or one
    /// shared in-memory lock.
    fn backends(dir: &Path) -> [(HomeLock, HomeLock); 2] {
        let mem = MemRWLock::new();
        [
            (
                HomeLock::new(LockBackend::Fs, dir),
                HomeLock::new(LockBackend::Fs, dir),
            ),
            (HomeLock::Mem(mem.clone()), HomeLock::Mem(mem)),
        ]
    }

    #[tokio::test]
    async fn a_resolution_anywhere_keeps_reclaim_out_until_the_last_one_returns() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (a, b) in backends(dir.path()) {
            let outer = a.resolving(&ct()).await.expect("outer");
            let nested = a.resolving(&ct()).await.expect("nested");
            let other = b.resolving(&ct()).await.expect("another engine");
            drop(outer);
            drop(other);
            // Neither from the engine that resolves, whose own hold must not be
            // converted, nor from the other.
            assert!(a.try_reclaim().expect("try").is_none(), "{a:?}");
            assert!(b.try_reclaim().expect("try").is_none(), "{b:?}");
            drop(nested);
            assert!(b.try_reclaim().expect("try").is_some(), "{b:?}");
            assert!(a.try_reclaim().expect("try").is_some(), "{a:?}");
        }
    }

    #[tokio::test]
    async fn a_resolution_waits_out_a_reclaim_and_can_be_cancelled_meanwhile() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (a, b) in backends(dir.path()) {
            let reclaim = b.try_reclaim().expect("try").expect("free");
            let cancelled = ct();
            cancelled.cancel();
            let refused = a.resolving(&cancelled).await.expect_err("cancelled");
            assert!(hplugin::error::is_cancelled(&refused), "{refused:#}");

            let token = ct();
            let mut waiting = std::pin::pin!(a.resolving(&token));
            assert!(
                futures::poll!(waiting.as_mut()).is_pending(),
                "a reclaim keeps resolutions out"
            );
            drop(reclaim);
            let guard = tokio::time::timeout(Duration::from_secs(30), waiting)
                .await
                .expect("the reclaim is over")
                .expect("resolving");
            assert!(b.try_reclaim().expect("try").is_none());
            drop(guard);
        }
    }

    #[tokio::test]
    async fn a_home_that_cannot_be_written_takes_no_lock_and_is_not_reclaimed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mode = |mode| {
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode))
                .expect("chmod");
        };
        mode(0o555);
        // Root writes through any mode, so there is no read-only home to test.
        let root = std::fs::write(dir.path().join("probe"), b"").is_ok();
        let lock = HomeLock::new(LockBackend::Fs, dir.path());
        let resolving = lock.resolving(&ct()).await;
        let reclaim = lock.try_reclaim();
        mode(0o755);
        if root {
            return;
        }
        assert!(
            matches!(resolving, Ok(Resolving::Unlocked)),
            "{resolving:?}"
        );
        assert!(matches!(reclaim, Ok(None)), "{reclaim:?}");
    }
}
