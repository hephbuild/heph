//! The objects one side has given to the other, by id, and the wakers of the
//! futures it serves.
//!
//! Every reference that is passed gets an id of its own, so a reference is an
//! entry and the object's count is its `Arc`. Ids are never reused: a late or
//! repeated `release` finds nothing instead of somebody else's object.
//!
//! No code of an object or a waker runs under a lock. What leaves the table is
//! handed to the caller, who drops or wakes it outside.

use super::{Object, Padded, SHARDS, home_shard};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::task::Waker;

/// Why an id names nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Miss {
    /// The connection is closed. Every id is void.
    Closed,
    /// The other side made it up, or ended it before.
    Unknown,
}

/// Ids come from a counter, so spreading the bits is enough.
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.write_u64(self.0 ^ u64::from(*b));
        }
    }
    fn write_u64(&mut self, id: u64) {
        let h = id.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        // The map picks a bucket by the low bits, and the low bits of an id are
        // the same all over a shard.
        self.0 = h ^ (h >> 32);
    }
}

type ById<T> = HashMap<u64, T, BuildHasherDefault<IdHasher>>;

struct Shard {
    /// Under the shard's own lock, so nothing can be added after a close.
    closed: bool,
    next: u64,
    objects: ById<Arc<dyn Object>>,
    wakers: ById<Waker>,
}

impl Shard {
    /// Its remainder names the shard. Never 0, and below 2^63 for as long as
    /// fewer than 2^59 are made.
    fn id(&mut self, shard: usize) -> u64 {
        self.next += 1;
        self.next * SHARDS as u64 + shard as u64
    }
}

pub(super) struct Table {
    shards: [Padded<RwLock<Shard>>; SHARDS],
    /// Written once, so readers share its line without waiting for each other.
    closed: Padded<AtomicBool>,
}

/// What a close took out of the table.
#[derive(Default)]
pub(super) struct Ended {
    pub(super) objects: Vec<Arc<dyn Object>>,
    pub(super) wakers: Vec<Waker>,
}

impl Table {
    /// `root` is object 0. Only [`close`](Self::close) removes it.
    pub(super) fn new(root: Arc<dyn Object>) -> Self {
        let mut root = Some(root);
        Self {
            closed: Padded(AtomicBool::new(false)),
            shards: std::array::from_fn(|_| {
                let mut objects = ById::default();
                objects.extend(root.take().map(|root| (0, root)));
                Padded(RwLock::new(Shard {
                    closed: false,
                    next: 0,
                    objects,
                    wakers: ById::default(),
                }))
            }),
        }
    }

    fn lock(&self, id: u64) -> &RwLock<Shard> {
        #[expect(
            clippy::indexing_slicing,
            reason = "the remainder is below the array's length"
        )]
        &self.shards[(id % SHARDS as u64) as usize].0
    }

    // A poisoned lock is still consistent: only the table's own code runs under it.
    fn read(&self, id: u64) -> RwLockReadGuard<'_, Shard> {
        self.lock(id).read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self, id: u64) -> RwLockWriteGuard<'_, Shard> {
        self.lock(id)
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn get(&self, id: u64) -> Result<Arc<dyn Object>, Miss> {
        let shard = self.read(id);
        match shard.objects.get(&id) {
            Some(object) => Ok(object.clone()),
            None if shard.closed => Err(Miss::Closed),
            None => Err(Miss::Unknown),
        }
    }

    /// One reference for the other side. After close it records none, and the
    /// id is void from the start.
    pub(super) fn export(&self, object: Arc<dyn Object>) -> u64 {
        let home = home_shard();
        let mut shard = self.write(home as u64);
        let id = shard.id(home);
        if shard.closed {
            drop(shard);
            drop(object);
        } else {
            shard.objects.insert(id, object);
        }
        id
    }

    /// Ends one reference: it was released, or it came back.
    pub(super) fn end(&self, id: u64) -> Result<Arc<dyn Object>, Miss> {
        // The root is not counted.
        if id == 0 {
            return Err(Miss::Unknown);
        }
        let mut shard = self.write(id);
        match shard.objects.remove(&id) {
            Some(object) => Ok(object),
            None if shard.closed => Err(Miss::Closed),
            None => Err(Miss::Unknown),
        }
    }

    /// Keeps the newest waker of a pending future until it is replaced,
    /// [`unpark`](Self::unpark)ed or woken by the close. `at` is the future's
    /// place in the table.
    pub(super) fn park(&self, at: &mut Option<u64>, waker: Waker) -> Result<(), Miss> {
        let mut shard = self.write(at.unwrap_or_else(|| home_shard() as u64));
        if shard.closed {
            return Err(Miss::Closed);
        }
        let id = match *at {
            Some(id) => id,
            None => *at.insert(shard.id(home_shard())),
        };
        let old = shard.wakers.insert(id, waker);
        drop(shard);
        drop(old);
        Ok(())
    }

    pub(super) fn unpark(&self, at: Option<u64>) {
        let old = at.and_then(|id| self.write(id).wakers.remove(&id));
        drop(old);
    }

    /// Voids every reference. From here on nothing is recorded.
    #[must_use]
    pub(super) fn close(&self) -> Ended {
        self.closed.0.store(true, Ordering::Release);
        let mut ended = Ended::default();
        for shard in &self.shards {
            let mut shard = shard.0.write().unwrap_or_else(PoisonError::into_inner);
            shard.closed = true;
            ended
                .objects
                .extend(std::mem::take(&mut shard.objects).into_values());
            ended
                .wakers
                .extend(std::mem::take(&mut shard.wakers).into_values());
        }
        ended
    }

    /// Whether a close has begun. `false` may be out of date by the time it is
    /// read; only a shard's own flag, under its lock, says that nothing is lost.
    pub(super) fn is_closed(&self) -> bool {
        self.closed.0.load(Ordering::Acquire)
    }

    /// References the other side holds. The root is not one.
    pub(super) fn live(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| {
                let shard = shard.0.read().unwrap_or_else(PoisonError::into_inner);
                shard.objects.keys().filter(|id| **id != 0).count()
            })
            .sum()
    }
}
