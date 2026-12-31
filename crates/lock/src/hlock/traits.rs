//! The lock traits of the `hlock` module. Each has an in-memory and a filesystem
//! implementation:
//!
//! - [`Lock`]: exclusive lock.
//! - [`RWLock`]: reader/writer lock (shared reads, exclusive write).
//! - [`TLock`]: transformable lock. An *upgradable* read guard can be atomically
//!   upgraded to a write guard, and a write guard can be downgraded to an
//!   upgradable read guard.
//! - [`TRWLock`]: transformable reader/writer lock. A marker subtrait of
//!   [`TLock`] whose inner lock permits concurrent readers.
//!
//! The acquire methods are `async` and take a [`Cancellable`] token, so that a
//! wait can be cancelled. The `try_*` methods do not wait and take no token.

use anyhow::Result;
use async_trait::async_trait;
use hcore::hasync::Cancellable;

/// Convenience alias for the cancellation token accepted by every blocking
/// acquire.
pub type Ctoken<'a> = &'a (dyn Cancellable + Send + Sync);

/// An exclusive lock.
#[async_trait]
pub trait Lock: Send + Sync {
    /// Guard released on drop.
    type Guard: Send;

    /// Acquire the lock, waiting until it is free or `ctoken` is cancelled.
    async fn lock(&self, ctoken: Ctoken<'_>) -> Result<Self::Guard>;

    /// Try to acquire without waiting. Returns `Ok(None)` if already held.
    fn try_lock(&self) -> Result<Option<Self::Guard>>;
}

/// A reader/writer lock: many concurrent readers or a single writer.
#[async_trait]
pub trait RWLock: Send + Sync {
    /// Shared read guard.
    type ReadGuard: Send;
    /// Exclusive write guard.
    type WriteGuard: Send;

    /// Acquire a shared read lock, waiting until available or cancelled.
    async fn read(&self, ctoken: Ctoken<'_>) -> Result<Self::ReadGuard>;
    /// Acquire the exclusive write lock, waiting until available or cancelled.
    async fn write(&self, ctoken: Ctoken<'_>) -> Result<Self::WriteGuard>;

    /// Try to acquire a shared read lock without waiting.
    fn try_read(&self) -> Result<Option<Self::ReadGuard>>;
    /// Try to acquire the exclusive write lock without waiting.
    fn try_write(&self) -> Result<Option<Self::WriteGuard>>;
}

/// A transformable lock. Its guards can switch between an upgradable "read" mode
/// and an exclusive "write" mode, through [`TUpgradableReadGuard`] and
/// [`TWriteGuard`], which consume the guard.
///
/// There are three kinds of guard:
///
/// - a *plain* read guard ([`Self::ReadGuard`]): shared, cannot be transformed;
/// - an *upgradable* read guard ([`Self::UpgradableGuard`]): at most one exists at
///   a time, and it can become a write guard;
/// - a write guard ([`Self::WriteGuard`]): exclusive, and it can become an
///   upgradable guard.
///
/// Only the upgradable guard can become a writer, so upgrades and downgrades
/// cannot deadlock. The gateway to the write lock is held through every
/// transition, and never acquired while another inner guard is held.
#[async_trait]
pub trait TLock: Send + Sync {
    /// Plain shared read guard. Cannot be upgraded; acquire an
    /// [`Self::UpgradableGuard`] instead when an upgrade may be needed.
    type ReadGuard: TReadGuard + Send;
    /// Upgradable read guard; can be upgraded to [`Self::WriteGuard`]. At most
    /// one is outstanding at a time (it coexists with plain readers).
    type UpgradableGuard: TUpgradableReadGuard<WriteGuard = Self::WriteGuard> + Send;
    /// Write guard; can be downgraded to [`Self::UpgradableGuard`].
    type WriteGuard: TWriteGuard<UpgradableGuard = Self::UpgradableGuard> + Send;

    /// Acquire a plain shared read guard, waiting until available or cancelled.
    async fn read(&self, ctoken: Ctoken<'_>) -> Result<Self::ReadGuard>;
    /// Acquire an upgradable read guard, waiting until available or cancelled.
    async fn upgradable_read(&self, ctoken: Ctoken<'_>) -> Result<Self::UpgradableGuard>;
    /// Acquire a write guard, waiting until available or cancelled.
    async fn write(&self, ctoken: Ctoken<'_>) -> Result<Self::WriteGuard>;

    /// Try to acquire a plain shared read guard without waiting.
    fn try_read(&self) -> Result<Option<Self::ReadGuard>>;
    /// Try to acquire an upgradable read guard without waiting.
    fn try_upgradable_read(&self) -> Result<Option<Self::UpgradableGuard>>;
    /// Try to acquire a write guard without waiting.
    fn try_write(&self) -> Result<Option<Self::WriteGuard>>;
}

/// A transformable reader/writer lock. It has the methods of [`TLock`], and says
/// that read guards are *shared* (many concurrent readers).
pub trait TRWLock: TLock {}

/// A plain shared read guard. This is only a marker, because the guard cannot be
/// upgraded. To upgrade, acquire a [`TUpgradableReadGuard`] from the start.
pub trait TReadGuard: Sized + Send {}

/// An upgradable read guard that can be atomically upgraded to a write guard.
#[async_trait]
pub trait TUpgradableReadGuard: Sized + Send {
    /// The write guard produced by [`Self::upgrade`].
    type WriteGuard: Send;

    /// Atomically upgrade read→write, consuming the upgradable guard.
    ///
    /// Waits until all other readers are gone. It never waits for the upgrade
    /// gateway, which this guard already holds, so it cannot deadlock with a
    /// concurrent upgrade or downgrade. On an error or a cancellation the lock is
    /// released, and the caller must acquire it again.
    async fn upgrade(self, ctoken: Ctoken<'_>) -> Result<Self::WriteGuard>;
}

/// A write guard that can be atomically downgraded to an upgradable read guard.
#[async_trait]
pub trait TWriteGuard: Sized + Send {
    /// The upgradable read guard produced by [`Self::downgrade`].
    type UpgradableGuard: Send;

    /// Atomically downgrade write→upgradable-read, consuming the write guard. No
    /// other writer can acquire during the transition.
    async fn downgrade(self, ctoken: Ctoken<'_>) -> Result<Self::UpgradableGuard>;
}
