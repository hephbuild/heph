//! The code lenses' per-package cache (target annotations spec, D14): each
//! owning package's resolved `heph.source` entries, kept until something that
//! could change them changes, so a lens request on an unchanged package lists
//! nothing. The symbol scan and substitution are not cached: they re-run on
//! every request against the buffer as it is, being pure and cheap.
//!
//! The two other answers a resolution gives are cached too, per directory,
//! so a file in neither kind of package re-walks nothing either: a directory
//! no package owns ([`Hit::Unowned`]), and a resolution that failed
//! ([`Hit::Failed`], also expired [`FAILURE_TTL`] after it failed, since a
//! provider's failure may be transient).
//!
//! Bounded by package count ([`ENTRIES_CAP`]), least recently used evicted;
//! each package remembers at most [`DIRS_PER_PACKAGE`] directories it owns;
//! the unowned and failed directories are bounded by [`DIRS_CAP`] each.
//! Dropped by [`Entries::drop_all`] (a BUILD, `.star`, `.hephconfig` or Go
//! module file changed) and [`Entries::drop_file`] (any other file: its own
//! package, the unowned directories at or below its own, and every
//! failure); for a client that cannot watch files, also expired
//! [`BACKSTOP`] after it was resolved.

use hannotations::actions::PackageEntries;
use lru::LruCache;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How many packages' entries the cache holds (O15's proposed cap).
pub(crate) const ENTRIES_CAP: NonZeroUsize = NonZeroUsize::MIN.saturating_add(255);

/// How many unowned directories, and how many failed ones, the cache holds
/// each, least recently used evicted.
pub(crate) const DIRS_CAP: NonZeroUsize = NonZeroUsize::MIN.saturating_add(255);

/// How many directories one package is remembered as the owner of, the
/// earliest named forgotten first: a forgotten directory costs one walk
/// to find its owner again, never a stale lens.
pub(crate) const DIRS_PER_PACKAGE: usize = 64;

/// How long a failed resolution is answered from the cache when no change
/// drops it first: long enough that a burst of lens requests (one per edit)
/// resolves once, short enough that a transient failure (a network blip in
/// `go list`) clears without the user touching a file.
pub(crate) const FAILURE_TTL: Duration = Duration::from_secs(10);

/// How long an entry lives for a client that cannot register file watchers:
/// its only refresh, since no change of a file it did not save reaches the
/// server.
pub(crate) const BACKSTOP: Duration = Duration::from_secs(60);

/// What the cache reads the time from: the system's monotonic clock, or a
/// test's, so the backstop is tested without sleeping.
#[derive(Clone)]
pub struct Clock(Arc<dyn Fn() -> Instant + Send + Sync>);

impl Clock {
    /// A clock that reads `now`.
    pub fn new(now: impl Fn() -> Instant + Send + Sync + 'static) -> Clock {
        Clock(Arc::new(now))
    }

    pub(crate) fn now(&self) -> Instant {
        (self.0)()
    }
}

impl Default for Clock {
    /// [`Instant::now`].
    fn default() -> Clock {
        Clock::new(Instant::now)
    }
}

impl std::fmt::Debug for Clock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Clock")
    }
}

/// The cache: entries per owning package, the owning package of every
/// directory a request named a file in, and the directories whose
/// resolution found no owner or failed.
pub(crate) struct Entries {
    packages: LruCache<String, Cached>,
    /// Directory (workspace-relative, `""` the root) → the package owning
    /// its files. Only packages in `packages` are named here: evicting or
    /// dropping a package removes its directories.
    owners: HashMap<String, String>,
    /// Directory → when its resolution found that no package owns it.
    unowned: LruCache<String, Instant>,
    /// Directory → when its resolution failed, and why.
    failed: LruCache<String, (Instant, Arc<anyhow::Error>)>,
    /// `Some`: entries expire this long after they were resolved (a client
    /// without file watching). `None`: only a change drops them.
    expiry: Option<Duration>,
}

/// What the cache knows of a directory's files.
pub(crate) enum Hit {
    /// Their package's entries.
    Owned(Arc<PackageEntries>),
    /// No package owns them.
    Unowned,
    /// Resolving their package failed, for this reason.
    Failed(Arc<anyhow::Error>),
}

struct Cached {
    at: Instant,
    entries: Arc<PackageEntries>,
    /// The directories whose owner this package is, in `owners`, the
    /// earliest named first; at most [`DIRS_PER_PACKAGE`].
    dirs: Vec<String>,
}

impl Entries {
    pub(crate) fn new(cap: NonZeroUsize, expiry: Option<Duration>) -> Entries {
        Entries {
            packages: LruCache::new(cap),
            owners: HashMap::new(),
            unowned: LruCache::new(DIRS_CAP),
            failed: LruCache::new(DIRS_CAP),
            expiry,
        }
    }

    /// What is cached for `dir`'s files and not expired at `now`. A hit
    /// makes its package (or directory) the most recently used.
    pub(crate) fn get(&mut self, dir: &str, now: Instant) -> Option<Hit> {
        let expired = |at: Instant, ttl: Option<Duration>| {
            ttl.is_some_and(|ttl| now.saturating_duration_since(at) >= ttl)
        };
        if let Some(package) = self.owners.get(dir) {
            let cached = self.packages.get(package)?;
            if expired(cached.at, self.expiry) {
                let package = package.clone();
                self.remove(&package);
                return None;
            }
            return Some(Hit::Owned(Arc::clone(&cached.entries)));
        }
        if let Some(&at) = self.unowned.get(dir) {
            if expired(at, self.expiry) {
                self.unowned.pop(dir);
                return None;
            }
            return Some(Hit::Unowned);
        }
        let (at, error) = self.failed.get(dir)?;
        let ttl = self.expiry.map_or(FAILURE_TTL, |e| e.min(FAILURE_TTL));
        if expired(*at, Some(ttl)) {
            self.failed.pop(dir);
            return None;
        }
        Some(Hit::Failed(Arc::clone(error)))
    }

    /// No package owns `dir`'s files, as resolved at `at`.
    pub(crate) fn insert_unowned(&mut self, dir: &str, at: Instant) {
        self.disown(dir);
        self.failed.pop(dir);
        self.unowned.put(dir.to_string(), at);
    }

    /// Resolving `dir`'s package failed at `at` with `error`, returned
    /// shared.
    pub(crate) fn insert_failed(
        &mut self,
        dir: &str,
        error: anyhow::Error,
        at: Instant,
    ) -> Arc<anyhow::Error> {
        self.disown(dir);
        self.unowned.pop(dir);
        let error = Arc::new(error);
        self.failed.put(dir.to_string(), (at, Arc::clone(&error)));
        error
    }

    /// `dir` is no longer owned by the package `owners` names for it.
    fn disown(&mut self, dir: &str) {
        if let Some(old) = self.owners.remove(dir)
            && let Some(c) = self.packages.peek_mut(&old)
        {
            c.dirs.retain(|d| d != dir);
        }
    }

    /// `entries`, resolved at `at` for a file in `dir`, as its package's
    /// entries and `dir`'s owner. Evicts the least recently used package
    /// past the cap.
    pub(crate) fn insert(
        &mut self,
        dir: &str,
        entries: PackageEntries,
        at: Instant,
    ) -> Arc<PackageEntries> {
        let package = entries.package.clone();
        let entries = Arc::new(entries);
        self.unowned.pop(dir);
        self.failed.pop(dir);
        // `dir` named another package before (one dropped since, or one that
        // expired): it no longer does.
        if let Some(old) = self.owners.get(dir).filter(|p| **p != package)
            && let Some(c) = self.packages.peek_mut(old)
        {
            c.dirs.retain(|d| d != dir);
        }
        let dirs = match self.packages.pop(&package) {
            Some(mut prev) => {
                // `dir` becomes the most recently named.
                prev.dirs.retain(|d| d != dir);
                prev.dirs.push(dir.to_string());
                if prev.dirs.len() > DIRS_PER_PACKAGE {
                    let forgotten = prev.dirs.remove(0);
                    if self.owners.get(&forgotten).is_some_and(|p| *p == package) {
                        self.owners.remove(&forgotten);
                    }
                }
                prev.dirs
            }
            None => vec![dir.to_string()],
        };
        let cached = Cached {
            at,
            entries: Arc::clone(&entries),
            dirs,
        };
        if let Some((evicted, gone)) = self.packages.push(package.clone(), cached) {
            self.forget_dirs(&evicted, &gone.dirs);
        }
        self.owners.insert(dir.to_string(), package);
        entries
    }

    /// Drop everything cached. Whether anything was held.
    pub(crate) fn drop_all(&mut self) -> bool {
        let held = !(self.packages.is_empty() && self.unowned.is_empty() && self.failed.is_empty());
        self.packages.clear();
        self.owners.clear();
        self.unowned.clear();
        self.failed.clear();
        held
    }

    /// A file in `dir` changed: drop the entries of the package owning it,
    /// every unowned directory at or below `dir` (a package there could now
    /// own it), and every failure (which file a failing provider reads is
    /// unknown). The owner is the nearest ancestor of `dir` (itself
    /// included) that is a cached package or a directory a request resolved;
    /// a farther ancestor is dropped only when the owner was never cached,
    /// which costs a re-listing and never a stale lens. Whether anything was
    /// dropped.
    pub(crate) fn drop_file(&mut self, dir: &str) -> bool {
        let mut dropped = !self.failed.is_empty();
        self.failed.clear();
        let below: Vec<String> = self
            .unowned
            .iter()
            .map(|(d, _)| d)
            .filter(|d| {
                dir.is_empty()
                    || d.strip_prefix(dir)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
            .cloned()
            .collect();
        for d in below {
            self.unowned.pop(&d);
            dropped = true;
        }
        self.drop_owner(dir) || dropped
    }

    /// [`Self::drop_file`]'s walk to the owning package.
    fn drop_owner(&mut self, dir: &str) -> bool {
        let mut d = dir;
        loop {
            if self.packages.contains(d) {
                return self.remove(d);
            }
            if let Some(owner) = self.owners.get(d) {
                let owner = owner.clone();
                return self.remove(&owner);
            }
            if d.is_empty() {
                return false;
            }
            d = d.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }

    /// How many packages are cached.
    pub(crate) fn len(&self) -> usize {
        self.packages.len()
    }

    fn remove(&mut self, package: &str) -> bool {
        match self.packages.pop(package) {
            Some(gone) => {
                self.forget_dirs(package, &gone.dirs);
                true
            }
            None => false,
        }
    }

    /// Remove `dirs` from `owners` where they still name `package`.
    fn forget_dirs(&mut self, package: &str, dirs: &[String]) {
        for d in dirs {
            if self.owners.get(d).is_some_and(|p| p == package) {
                self.owners.remove(d);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkg(name: &str) -> PackageEntries {
        PackageEntries {
            package: name.to_string(),
            listed_facts: true,
            targets: Vec::new(),
        }
    }

    fn cap(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).expect("non-zero")
    }

    #[test]
    fn a_package_answers_every_directory_it_owns() {
        let now = Instant::now();
        let mut e = Entries::new(cap(4), None);
        e.insert("a", pkg("a"), now);
        e.insert("a/sub", pkg("a"), now);
        assert_eq!(e.len(), 1);
        assert_eq!(
            match e.get("a/sub", now) {
                Some(Hit::Owned(p)) => Some(p.package.clone()),
                _ => None,
            },
            Some("a".to_string())
        );
        assert!(e.get("a/other", now).is_none(), "never resolved there");

        // A change under `a/sub` drops its owner, `a`, and both directories.
        assert!(e.drop_file("a/sub/deeper"));
        assert!(e.get("a", now).is_none());
        assert!(e.get("a/sub", now).is_none());
        assert!(e.owners.is_empty());
        assert!(!e.drop_file("a/sub"), "nothing left to drop");
    }

    /// A package owning more directories than [`DIRS_PER_PACKAGE`] forgets
    /// the earliest named, so `owners` is bounded by the package cap times
    /// it; the unowned and failed directories are bounded by [`DIRS_CAP`].
    #[test]
    fn directories_are_bounded() {
        let now = Instant::now();
        let mut e = Entries::new(cap(4), None);
        for i in 0..=DIRS_PER_PACKAGE {
            e.insert(&format!("a/d{i}"), pkg("a"), now);
        }
        assert_eq!(e.owners.len(), DIRS_PER_PACKAGE);
        assert!(e.get("a/d0", now).is_none(), "the earliest forgotten");
        assert!(e.get(&format!("a/d{DIRS_PER_PACKAGE}"), now).is_some());
        assert!(e.get("a/d1", now).is_some());
        // Naming a remembered directory again keeps it; the earliest other
        // goes.
        e.insert("a/d1", pkg("a"), now);
        e.insert("a/new", pkg("a"), now);
        assert!(e.get("a/d1", now).is_some());
        assert!(e.get("a/d2", now).is_none());
        assert_eq!(e.owners.len(), DIRS_PER_PACKAGE);

        for i in 0..=DIRS_CAP.get() {
            e.insert_unowned(&format!("u{i}"), now);
            e.insert_failed(&format!("f{i}"), anyhow::anyhow!("failed"), now);
        }
        assert_eq!(e.unowned.len(), DIRS_CAP.get());
        assert_eq!(e.failed.len(), DIRS_CAP.get());
        assert!(e.get("u0", now).is_none() && e.get("f0", now).is_none());
    }

    #[test]
    fn eviction_forgets_the_evicted_directories() {
        let now = Instant::now();
        let mut e = Entries::new(cap(2), None);
        e.insert("a", pkg("a"), now);
        e.insert("b", pkg("b"), now);
        assert!(e.get("a", now).is_some(), "`a` now the most recent");
        e.insert("c", pkg("c"), now);
        assert_eq!(e.len(), 2);
        assert!(e.get("b", now).is_none(), "the least recently used went");
        assert!(!e.owners.contains_key("b"));
        assert!(e.get("a", now).is_some() && e.get("c", now).is_some());
    }

    #[test]
    fn expiry_applies_only_when_set() {
        let now = Instant::now();
        let later = now + BACKSTOP;
        let mut watching = Entries::new(cap(2), None);
        watching.insert("a", pkg("a"), now);
        assert!(watching.get("a", later).is_some());

        let mut blind = Entries::new(cap(2), Some(BACKSTOP));
        blind.insert("a", pkg("a"), now);
        assert!(blind.get("a", now + Duration::from_secs(59)).is_some());
        assert!(blind.get("a", later).is_none());
        assert_eq!(blind.len(), 0, "an expired entry is dropped");
    }

    #[test]
    fn drop_all_reports_whether_anything_was_held() {
        let now = Instant::now();
        let mut e = Entries::new(cap(2), None);
        assert!(!e.drop_all());
        e.insert("", pkg(""), now);
        assert!(e.drop_all());
        assert!(e.get("", now).is_none());
    }
}
