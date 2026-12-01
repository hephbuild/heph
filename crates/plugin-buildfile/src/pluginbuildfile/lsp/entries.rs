//! The code lenses' per-package cache (target annotations spec, D14): each
//! owning package's resolved `heph.source` entries, kept until something that
//! could change them changes, so a lens request on an unchanged package lists
//! nothing. The symbol scan and substitution are not cached: they re-run on
//! every request against the buffer as it is, being pure and cheap.
//!
//! Bounded by package count ([`ENTRIES_CAP`]), least recently used evicted.
//! Dropped by [`Entries::drop_all`] (a BUILD, `.star`, `.hephconfig` or Go
//! module file changed) and [`Entries::drop_file`] (any other file: its own
//! package); for a client that cannot watch files, also expired
//! [`BACKSTOP`] after it was resolved.

use hannotations::actions::PackageEntries;
use lru::LruCache;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How many packages' entries the cache holds (O15's proposed cap).
pub(crate) const ENTRIES_CAP: NonZeroUsize = NonZeroUsize::MIN.saturating_add(255);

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

/// The cache: entries per owning package, and the owning package of every
/// directory a request named a file in.
pub(crate) struct Entries {
    packages: LruCache<String, Cached>,
    /// Directory (workspace-relative, `""` the root) → the package owning
    /// its files. Only packages in `packages` are named here: evicting or
    /// dropping a package removes its directories.
    owners: HashMap<String, String>,
    /// `Some`: entries expire this long after they were resolved (a client
    /// without file watching). `None`: only a change drops them.
    expiry: Option<Duration>,
}

struct Cached {
    at: Instant,
    entries: Arc<PackageEntries>,
    /// The directories whose owner this package is, in `owners`.
    dirs: Vec<String>,
}

impl Entries {
    pub(crate) fn new(cap: NonZeroUsize, expiry: Option<Duration>) -> Entries {
        Entries {
            packages: LruCache::new(cap),
            owners: HashMap::new(),
            expiry,
        }
    }

    /// The entries of the package owning `dir`'s files, when cached and not
    /// expired at `now`. A hit makes the package the most recently used.
    pub(crate) fn get(&mut self, dir: &str, now: Instant) -> Option<Arc<PackageEntries>> {
        let package = self.owners.get(dir)?;
        let cached = self.packages.get(package)?;
        if self
            .expiry
            .is_some_and(|ttl| now.saturating_duration_since(cached.at) >= ttl)
        {
            let package = package.clone();
            self.remove(&package);
            return None;
        }
        Some(Arc::clone(&cached.entries))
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
        // `dir` named another package before (one dropped since, or one that
        // expired): it no longer does.
        if let Some(old) = self.owners.get(dir).filter(|p| **p != package)
            && let Some(c) = self.packages.peek_mut(old)
        {
            c.dirs.retain(|d| d != dir);
        }
        let dirs = match self.packages.pop(&package) {
            Some(mut prev) => {
                if !prev.dirs.iter().any(|d| d == dir) {
                    prev.dirs.push(dir.to_string());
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

    /// Drop every package's entries. Whether any were held.
    pub(crate) fn drop_all(&mut self) -> bool {
        let held = !self.packages.is_empty();
        self.packages.clear();
        self.owners.clear();
        held
    }

    /// A file in `dir` changed: drop the entries of the package owning it.
    /// The owner is the nearest ancestor of `dir` (itself included) that is
    /// a cached package or a directory a request resolved; a farther
    /// ancestor is dropped only when the owner was never cached, which costs
    /// a re-listing and never a stale lens. Whether anything was dropped.
    pub(crate) fn drop_file(&mut self, dir: &str) -> bool {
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
            e.get("a/sub", now).map(|p| p.package.clone()),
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
