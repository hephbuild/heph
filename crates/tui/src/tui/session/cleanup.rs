//! Removing ended sessions.
//!
//! Runs only at session start, on the recorder thread. The owner of a new
//! session is the only writer of the sessions directory. A viewer only reads it.
//!
//! The decision reads the lock and modification times, **never** `meta.json`.
//! A newer heph may write a different `meta.json`, but the name of the `lock`
//! file and the meaning of its `flock` are frozen for every format. So this heph
//! also cleans sessions of a format it cannot read. A session whose lock is held
//! is live, whatever its format, and is never removed.
//!
//! An ended session (its lock is free) is kept while both of these hold: its last
//! write is less than [`Retention::max_age`] ago, and it is among the
//! [`Retention::max_ended`] most recent ended sessions. A session where a target
//! asked for approval ([`files::HAS_APPROVALS`]) is kept for
//! [`Retention::approvals_max_age`] instead, and is not counted.
//!
//! The byte budget then applies to the ended sessions still kept, the newest
//! included, and never to a live one. The oldest are removed until the rest total
//! at most [`Retention::max_bytes`], those with approvals last.
//!
//! A directory with no `lock` file, written less than [`SETTLE`] ago, is a session
//! being created (`mkdir`, `meta.json`, then the lock). It is neither counted nor
//! removed. An older one was killed before it recorded anything, and is removed.
//!
//! A shared probe reads the lock state and is released at once. This process then
//! locks a directory exclusively before it removes it, so two cleanups at the same
//! time never both remove one session. A session cannot start inside a directory
//! being removed, because ids are never reused. A stale tomb (see
//! [`TOMB_PREFIX`]) is deleted with no lock, so two cleanups can both delete one.
//! That is harmless: one of them finds it gone.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::format::files;
use super::id::SessionId;
use super::lockfile;

/// How long and how many ended sessions are kept.
#[derive(Debug, Clone, Copy)]
pub struct Retention {
    pub max_age: Duration,
    pub max_ended: usize,
    /// [`Self::max_age`] of a session with approvals. `max_ended` does not apply
    /// to it: many short runs in a row must not remove what somebody approved.
    pub approvals_max_age: Duration,
    pub max_bytes: u64,
}

/// How long a directory that is being created or removed is left alone.
const SETTLE: Duration = Duration::from_secs(10 * 60);

impl Default for Retention {
    fn default() -> Self {
        Self {
            max_age: Duration::from_secs(60 * 60),
            max_ended: 20,
            approvals_max_age: Duration::from_secs(2 * 24 * 60 * 60),
            max_bytes: 256 * 1024 * 1024,
        }
    }
}

/// What a cleanup did, for tests and a `debug!`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CleanupReport {
    pub removed: Vec<SessionId>,
    /// Directories skipped because their lock is held (or another cleanup has
    /// it).
    pub live: usize,
    /// Stale tombs removed: see [`TOMB_PREFIX`].
    pub tombs: usize,
}

/// The name prefix of a session directory being removed (`.removing-<id>-<pid>`):
/// [`remove`] renames it there first, then deletes it. A tomb remains only when
/// the delete failed or the process died during it. Nothing else reads a tomb, so
/// one last written longer than [`SETTLE`] ago is removed without a
/// lock. Two cleanups may then remove the same tomb at once, which costs only a
/// `debug!`.
const TOMB_PREFIX: &str = ".removing-";

/// Remove the ended sessions `retention` does not keep, under `root`, as of
/// `now`. A directory that fails is skipped: if it is gone, another cleanup removed
/// it. Only an unreadable `root` is an error.
pub fn cleanup(
    root: &Path,
    now: SystemTime,
    retention: Retention,
) -> std::io::Result<CleanupReport> {
    let mut sessions: Vec<(SessionId, PathBuf)> = Vec::new();
    let mut tombs: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(root)?.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(TOMB_PREFIX) {
            tombs.push(entry.path());
        } else if let Ok(id) = SessionId::parse(name) {
            sessions.push((id, entry.path()));
        }
    }
    // Newest first: an id sorts by start time.
    sessions.sort_by_key(|s| std::cmp::Reverse(s.0));

    let mut report = CleanupReport::default();
    for tomb in tombs {
        let (last_write, _) = last_write_and_size(&tomb);
        if now.duration_since(last_write).unwrap_or(Duration::ZERO) < SETTLE {
            continue;
        }
        match std::fs::remove_dir_all(&tomb) {
            Ok(()) => report.tombs += 1,
            Err(err) => {
                tracing::debug!(dir = %tomb.display(), error = %err, "cannot remove a stale tomb");
            }
        }
    }

    // Classify, newest first, from the lock and metadata alone. Every directory
    // is probed: the byte budget counts the newest ended sessions too, and only
    // the probe tells an ended one from a live one.
    let mut ended: Vec<Ended> = Vec::new();
    let mut kept = 0usize;
    for (id, dir) in sessions {
        let lock_path = dir.join(files::LOCK);
        let has_lock = lock_path.exists();
        if has_lock {
            match lockfile::is_held(&lock_path) {
                Ok(false) => {}
                Ok(true) => {
                    report.live += 1;
                    continue;
                }
                Err(e) => {
                    tracing::debug!(dir = %dir.display(), error = %e, "skipping session in cleanup");
                    continue;
                }
            }
        }
        let (last_write, bytes) = last_write_and_size(&dir);
        let age = now.duration_since(last_write).unwrap_or(Duration::ZERO);
        // With no lock file, a recent directory is a session being created. An
        // older one was killed before it took its lock, so it is ended.
        if !has_lock && age < SETTLE {
            continue;
        }
        let approvals = dir.join(files::HAS_APPROVALS).exists();
        let keep = has_lock
            && if approvals {
                age < retention.approvals_max_age
            } else {
                age < retention.max_age && kept < retention.max_ended
            };
        kept += usize::from(keep && !approvals);
        ended.push(Ended {
            id,
            dir,
            bytes,
            approvals,
            keep,
        });
    }

    // The byte budget over every ended session still kept, oldest dropped first,
    // and those with approvals after all the others. The sort is stable, so each
    // group stays newest first.
    ended.sort_by_key(|e| !e.approvals);
    let mut total: u64 = ended
        .iter()
        .filter(|e| e.keep)
        .fold(0, |sum, e| sum.saturating_add(e.bytes));
    for e in ended.iter_mut().rev() {
        if total <= retention.max_bytes {
            break;
        }
        if e.keep {
            e.keep = false;
            total = total.saturating_sub(e.bytes);
        }
    }

    for e in ended.iter().filter(|e| !e.keep) {
        if remove(root, e) {
            report.removed.push(e.id);
        }
    }
    Ok(report)
}

/// An ended session, as classified, and whether retention keeps it.
#[derive(Debug)]
struct Ended {
    id: SessionId,
    dir: PathBuf,
    bytes: u64,
    approvals: bool,
    keep: bool,
}

/// Remove one ended session under its own lock. `true` when this call removed
/// it.
fn remove(root: &Path, e: &Ended) -> bool {
    let lock_path = e.dir.join(files::LOCK);
    let held = match lock_exclusive(&lock_path) {
        Ok(Some(held)) => Some(held),
        // No lock file: the session was killed between `mkdir` and taking the lock.
        // Or another cleanup already renamed the directory, and then the rename
        // below fails.
        Ok(None) if !lock_path.exists() => None,
        // Taken since the probe: another cleanup is removing it.
        Ok(None) => return false,
        Err(e) => {
            tracing::debug!(dir = %lock_path.display(), error = %e, "skipping session in cleanup");
            return false;
        }
    };
    // Rename first. Only one cleanup's rename succeeds, so a directory is removed
    // once, even when a second cleanup reaches it after the first unlinked its
    // lock file. The new name is not an id, so no cleanup or viewer reads it as a
    // session.
    let tomb = root.join(format!("{TOMB_PREFIX}{}-{}", e.id, std::process::id()));
    let removed = match std::fs::rename(&e.dir, &tomb) {
        Ok(()) => {
            if let Err(err) = std::fs::remove_dir_all(&tomb) {
                tracing::debug!(dir = %tomb.display(), error = %err, "cannot remove ended session");
            }
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            tracing::debug!(dir = %e.dir.display(), error = %err, "cannot remove ended session");
            false
        }
    };
    // Released only once the directory is gone.
    drop(held);
    removed
}

/// Take `path`'s lock exclusively. Tries again a few times, because another
/// cleanup or a viewer may hold a short shared probe. `Ok(None)`: held, or no such
/// file.
fn lock_exclusive(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    const ATTEMPTS: u32 = 5;
    for attempt in 1..=ATTEMPTS {
        match lockfile::try_lock_free(path)? {
            Some(file) => return Ok(Some(file)),
            None if attempt == ATTEMPTS || !path.exists() => return Ok(None),
            None => std::thread::sleep(Duration::from_millis(2)),
        }
    }
    Ok(None)
}

/// The latest modification time of `dir` and its files, and their total size.
/// Reads only metadata, never a file's contents.
fn last_write_and_size(dir: &Path) -> (SystemTime, u64) {
    let mut latest = std::fs::metadata(dir)
        .and_then(|m| m.modified())
        .unwrap_or(UNIX_EPOCH);
    let mut bytes = 0u64;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for meta in entries
            .filter_map(Result::ok)
            .filter_map(|e| e.metadata().ok())
        {
            bytes = bytes.saturating_add(meta.len());
            if let Ok(m) = meta.modified() {
                latest = latest.max(m);
            }
        }
    }
    (latest, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: Duration = Duration::from_secs(60);

    /// A session directory started `started_ago` before `now`, with `bytes` of
    /// events, its lock file present and free.
    fn ended(
        root: &Path,
        now: SystemTime,
        started_ago: Duration,
        rand: u8,
        bytes: usize,
    ) -> SessionId {
        let start = now.checked_sub(started_ago).expect("time");
        let ms = u64::try_from(start.duration_since(UNIX_EPOCH).expect("epoch").as_millis())
            .expect("ms");
        let id = SessionId::new(ms, rand);
        let dir = root.join(id.encode());
        std::fs::create_dir(&dir).expect("mkdir");
        std::fs::write(dir.join(files::LOCK), b"").expect("lock");
        std::fs::write(dir.join(files::EVENTS), vec![b'x'; bytes]).expect("events");
        id
    }

    fn remaining(root: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(root)
            .expect("read")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    /// A session whose lock is held is never removed, however old.
    #[test]
    fn cleanup_skips_live_sessions() {
        let root = tempfile::tempdir().expect("tempdir");
        let now = SystemTime::now();
        let live = ended(root.path(), now, Duration::ZERO, 1, 10);
        let old = ended(root.path(), now, Duration::ZERO, 2, 10);
        let lock = lockfile::acquire_owner_lock(&root.path().join(live.encode()).join(files::LOCK))
            .expect("hold");
        // Two hours later, both are too old. Only the one with a free lock is removed.
        let report = cleanup(root.path(), now + 120 * MIN, Retention::default()).expect("cleanup");
        assert_eq!(report.removed, vec![old]);
        assert_eq!(report.live, 1);
        assert_eq!(remaining(root.path()), vec![live.encode()]);
        drop(lock);
    }

    /// An [`ended`] session where a target asked for approval.
    fn ended_with_approvals(
        root: &Path,
        now: SystemTime,
        started_ago: Duration,
        rand: u8,
        bytes: usize,
    ) -> SessionId {
        let id = ended(root, now, started_ago, rand, bytes);
        std::fs::write(root.join(id.encode()).join(files::HAS_APPROVALS), b"").expect("marker");
        id
    }

    /// A session with approvals is kept for two days, however many others ended
    /// since. A private root keeps none.
    #[test]
    fn cleanup_keeps_approvals_for_two_days() {
        let root = tempfile::tempdir().expect("tempdir");
        let now = SystemTime::now();
        let gated = ended_with_approvals(root.path(), now, MIN, 0, 1);
        for i in 1..=21 {
            ended(root.path(), now, Duration::ZERO, i, 1);
        }
        let report = cleanup(root.path(), now, Retention::default()).expect("cleanup");
        assert_eq!(report.removed.len(), 1, "one over the 20 others");
        assert!(!report.removed.contains(&gated));

        let day = 24 * 60 * MIN;
        cleanup(root.path(), now + 2 * day - MIN, Retention::default()).expect("cleanup");
        assert_eq!(remaining(root.path()), vec![gated.encode()]);
        let report = cleanup(root.path(), now + 2 * day + MIN, Retention::default());
        assert_eq!(report.expect("cleanup").removed, vec![gated]);

        let private = ended_with_approvals(root.path(), now, Duration::ZERO, 0, 1);
        let retention = crate::tui::session::private_retention();
        let report = cleanup(root.path(), now, retention).expect("cleanup");
        assert_eq!(report.removed, vec![private]);
    }

    /// Over the byte budget, a session with approvals goes after every other one,
    /// also after newer ones. It is still counted.
    #[test]
    fn cleanup_byte_budget_drops_approvals_last() {
        let root = tempfile::tempdir().expect("tempdir");
        let now = SystemTime::now();
        let older = ended_with_approvals(root.path(), now, 3 * MIN, 1, 300);
        let newer = ended_with_approvals(root.path(), now, 2 * MIN, 2, 300);
        let plain = ended(root.path(), now, MIN, 3, 300);
        let with_budget = |max_bytes| Retention {
            max_bytes,
            ..Retention::default()
        };
        let report = cleanup(root.path(), now, with_budget(700)).expect("cleanup");
        assert_eq!(report.removed, vec![plain]);
        let report = cleanup(root.path(), now, with_budget(400)).expect("cleanup");
        assert_eq!(report.removed, vec![older]);
        assert_eq!(remaining(root.path()), vec![newer.encode()]);
    }

    /// Ended sessions are kept for an hour, and at most 20 of them.
    #[test]
    fn cleanup_keeps_recent_ended() {
        let root = tempfile::tempdir().expect("tempdir");
        let now = SystemTime::now();
        let ids: Vec<SessionId> = (0..25u8)
            .map(|i| ended(root.path(), now, Duration::ZERO, i, 1))
            .collect();
        // One minute later, none is too old, but only the 20 newest stay.
        let report = cleanup(root.path(), now + MIN, Retention::default()).expect("cleanup");
        let mut removed = report.removed.clone();
        removed.sort();
        assert_eq!(removed, ids.get(..5).expect("five").to_vec());
        assert_eq!(remaining(root.path()).len(), 20);

        // After an hour, every one is too old.
        let report = cleanup(root.path(), now + 59 * MIN, Retention::default()).expect("cleanup");
        assert!(report.removed.is_empty(), "{report:?}");
        let report = cleanup(root.path(), now + 61 * MIN, Retention::default()).expect("cleanup");
        assert_eq!(report.removed.len(), 20);
        assert!(remaining(root.path()).is_empty());
    }

    /// The byte budget counts every ended session that age and count keep, the
    /// newest included, and never a live one. The oldest are removed until the rest
    /// fit. All sessions here are recent and among the newest 20, so only the
    /// budget removes any.
    #[test]
    fn cleanup_total_byte_budget() {
        let root = tempfile::tempdir().expect("tempdir");
        let now = SystemTime::now();
        let oldest = ended(root.path(), now, 3 * MIN, 1, 300);
        let old = ended(root.path(), now, 2 * MIN, 2, 600);
        let mid = ended(root.path(), now, MIN, 3, 300);
        let new = ended(root.path(), now, Duration::ZERO, 4, 300);
        // This live session alone is far over the budget. It is neither counted nor
        // removed.
        let live = ended(root.path(), now, Duration::ZERO, 5, 5_000);
        let lock = lockfile::acquire_owner_lock(&root.path().join(live.encode()).join(files::LOCK))
            .expect("hold");
        let retention = Retention {
            max_bytes: 700,
            ..Retention::default()
        };
        let report = cleanup(root.path(), now, retention).expect("cleanup");
        let mut removed = report.removed.clone();
        removed.sort();
        assert_eq!(
            removed,
            vec![oldest, old],
            "oldest first, until 600 bytes fit"
        );
        assert_eq!(report.live, 1);
        assert_eq!(remaining(root.path()), {
            let mut v = vec![mid.encode(), new.encode(), live.encode()];
            v.sort();
            v
        });
        drop(lock);
    }

    /// The notices that a session saved count toward the byte budget, and go with
    /// the session: a notice can hold a secret.
    #[test]
    fn cleanup_counts_and_removes_notices() {
        let root = tempfile::tempdir().expect("tempdir");
        let now = SystemTime::now();
        let old = ended(root.path(), now, MIN, 1, 10);
        let new = ended(root.path(), now, Duration::ZERO, 2, 10);
        let notice = crate::tui::session::approvals::notice_file(1, 0);
        std::fs::write(root.path().join(old.encode()).join(notice), vec![b'x'; 700])
            .expect("notice");
        let retention = Retention {
            max_bytes: 600,
            ..Retention::default()
        };
        let report = cleanup(root.path(), now, retention).expect("cleanup");
        assert_eq!(report.removed, vec![old]);
        assert_eq!(remaining(root.path()), vec![new.encode()]);
    }

    /// Cleanup decides on the lock and mtimes alone. A `meta.json` that is garbage,
    /// or of a format this heph cannot read, changes nothing. A session with a held
    /// lock and a garbage `meta.json` is live.
    #[test]
    fn cleanup_never_parses_meta() {
        let root = tempfile::tempdir().expect("tempdir");
        let now = SystemTime::now();
        let live = ended(root.path(), now, Duration::ZERO, 1, 1);
        let dead = ended(root.path(), now, Duration::ZERO, 2, 1);
        for id in [live, dead] {
            std::fs::write(
                root.path().join(id.encode()).join(files::META),
                b"{\"format\": 99, \"not\": json",
            )
            .expect("meta");
        }
        let lock = lockfile::acquire_owner_lock(&root.path().join(live.encode()).join(files::LOCK))
            .expect("hold");
        let report = cleanup(root.path(), now + 120 * MIN, Retention::default()).expect("cleanup");
        assert_eq!(report.removed, vec![dead]);
        assert_eq!(remaining(root.path()), vec![live.encode()]);
        drop(lock);
    }

    /// A session killed before its lock existed is an ended session. Cleanup leaves
    /// alone a name that is not an id.
    #[test]
    fn cleanup_removes_lockless_and_ignores_foreign_names() {
        let root = tempfile::tempdir().expect("tempdir");
        let now = SystemTime::now();
        let id = SessionId::new(1, 1);
        std::fs::create_dir(root.path().join(id.encode())).expect("mkdir");
        std::fs::create_dir(root.path().join("not-a-session")).expect("mkdir");
        // Freshly written: it may be a session being created right now.
        let report = cleanup(root.path(), now, Retention::default()).expect("cleanup");
        assert!(report.removed.is_empty(), "{report:?}");
        let report = cleanup(root.path(), now + 11 * MIN, Retention::default()).expect("cleanup");
        assert_eq!(report.removed, vec![id]);
        assert_eq!(remaining(root.path()), vec!["not-a-session".to_owned()]);
    }

    /// A tomb left by a removal that failed or died is removed once it is older
    /// than [`SETTLE`]. It is kept before that, because a cleanup may be
    /// removing it at that moment.
    #[test]
    fn cleanup_removes_stale_tombs() {
        let root = tempfile::tempdir().expect("tempdir");
        let now = SystemTime::now();
        let tomb = root
            .path()
            .join(format!("{TOMB_PREFIX}{}-42", SessionId::new(1, 1)));
        std::fs::create_dir(&tomb).expect("mkdir");
        std::fs::write(tomb.join(files::EVENTS), b"x").expect("events");

        let report = cleanup(root.path(), now, Retention::default()).expect("cleanup");
        assert_eq!(report.tombs, 0);
        assert!(tomb.exists(), "a fresh tomb is kept");

        let report = cleanup(root.path(), now + 11 * MIN, Retention::default()).expect("cleanup");
        assert_eq!(report.tombs, 1);
        assert!(remaining(root.path()).is_empty(), "the stale tomb is gone");
    }

    /// Several cleanups run at the same time. None fails, each ended session is
    /// removed exactly once, and the live one stays.
    #[test]
    fn concurrent_cleanups() {
        let root = tempfile::tempdir().expect("tempdir");
        let now = SystemTime::now();
        let ids: Vec<SessionId> = (0..40u8)
            .map(|i| ended(root.path(), now, Duration::ZERO, i, 1))
            .collect();
        let live = ids.last().copied().expect("one");
        let lock = lockfile::acquire_owner_lock(&root.path().join(live.encode()).join(files::LOCK))
            .expect("hold");
        let later = now + 120 * MIN;
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let root = root.path().to_path_buf();
                std::thread::spawn(move || cleanup(&root, later, Retention::default()))
            })
            .collect();
        let mut removed: Vec<SessionId> = threads
            .into_iter()
            .flat_map(|t| t.join().expect("join").expect("cleanup").removed)
            .collect();
        removed.sort();
        let mut expected: Vec<SessionId> = ids.iter().copied().filter(|i| *i != live).collect();
        expected.sort();
        assert_eq!(removed, expected, "each dead session removed once");
        assert_eq!(remaining(root.path()), vec![live.encode()]);
        drop(lock);
    }
}
