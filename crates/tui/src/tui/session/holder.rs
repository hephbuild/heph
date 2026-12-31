//! Naming the session behind a lock holder's pid.
//!
//! The engine knows only the pid stamped on a lock it waits for. A viewer
//! (`heph session list`/`show`) finds the session among the entries it already
//! listed, through [`holder_session`]. A run's own progress view, and an attached
//! one, find it through [`HolderNames`]. The backend's receiver resolves a pid off
//! the reactor before it folds the event that first carries the pid. The view only
//! reads the answer.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use hcore::events::{BuildEvent, BuildEventKind};

use super::SessionRoot;
use super::format::{SessionMeta, files};
use super::id::SessionId;
use super::lockfile;
use super::source::SessionEntry;

/// The live session, other than `own`, whose process is `pid`.
pub fn holder_session<'a>(
    every: &[&'a SessionEntry],
    pid: u32,
    own: Option<SessionId>,
) -> Option<&'a SessionEntry> {
    every
        .iter()
        .copied()
        .find(|h| h.live && Some(h.id) != own && h.known_meta().is_some_and(|m| m.owner_pid == pid))
}

/// The holder pid an event carries, if folding it names one.
pub(crate) fn event_holder_pid(ev: &BuildEvent) -> Option<u32> {
    match &ev.kind {
        BuildEventKind::ResultLockWaitStart { holder_pid, .. }
        | BuildEventKind::ScratchLockWaitStart { holder_pid, .. } => *holder_pid,
        _ => None,
    }
}

/// The session recorded for each lock holder's pid, as a run's progress view
/// names it.
///
/// This is a cheap handle. Clones share one cache, so the backend that resolves
/// and the view that renders see the same answers. [`resolve_blocking`] scans the
/// sessions directory the first time it gets a pid. It keeps the answer, a session
/// or none, for the rest of the run. It does IO, so the backend must call it off
/// the reactor. [`get`] only reads the cache, so rendering never does IO.
///
/// With no root (no `HOME`, or a view that was never given one) nothing is looked
/// up. An unreadable directory is the same as no session: the notice then shows the
/// pid. It never fails or delays the build.
///
/// A pid is [`claim`]ed before its scan starts, and a claimed pid is never scanned
/// again, even while its scan is still running. A scan can take longer than the
/// receiver waits (a hung `~/.heph` on NFS), and it must not start again on every
/// later event. If its answer comes later, it still goes into the cache, and names
/// the pid from then on.
///
/// [`resolve_blocking`]: Self::resolve_blocking
/// [`get`]: Self::get
/// [`claim`]: Self::claim
#[derive(Debug, Clone, Default)]
pub struct HolderNames {
    inner: Arc<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    root: Option<SessionRoot>,
    /// This process's own session, never named as a holder.
    own: Option<SessionId>,
    known: Mutex<HashMap<u32, Answer>>,
    /// Replaces the directory scan in a test.
    #[cfg(test)]
    fake: Option<FakeLookup>,
}

/// What is known about one pid.
#[derive(Debug, Clone, Copy)]
enum Answer {
    /// Its scan is running, or could not be started. The pid has no name and is not
    /// scanned again.
    Resolving,
    /// Its scan finished: the session, or none.
    Found(Option<SessionId>),
}

/// Replaces the directory scan in a test, so that a test can make it slow.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct FakeLookup(pub(crate) Arc<dyn Fn(u32) -> Option<SessionId> + Send + Sync>);

#[cfg(test)]
impl std::fmt::Debug for FakeLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeLookup")
    }
}

impl HolderNames {
    pub fn new(root: Option<SessionRoot>, own: Option<SessionId>) -> Self {
        Self {
            inner: Arc::new(Inner {
                root,
                own,
                known: Mutex::new(HashMap::new()),
                #[cfg(test)]
                fake: None,
            }),
        }
    }

    /// Names resolved by `lookup` instead of a directory scan.
    #[cfg(test)]
    pub(crate) fn with_lookup(lookup: FakeLookup) -> Self {
        Self {
            inner: Arc::new(Inner {
                root: None,
                own: None,
                known: Mutex::new(HashMap::new()),
                fake: Some(lookup),
            }),
        }
    }

    fn can_look(&self) -> bool {
        #[cfg(test)]
        if self.inner.fake.is_some() {
            return true;
        }
        self.inner.root.is_some()
    }

    /// Whether `pid` still needs a scan: there is a root to look in, and it
    /// has been neither claimed nor resolved. Never does IO.
    pub fn needs(&self, pid: u32) -> bool {
        self.can_look() && !self.known().contains_key(&pid)
    }

    /// Claim `pid`'s scan. Returns true when the pid [`needs`](Self::needs) one.
    /// After that call it needs none, even if the scan never finishes. Never does
    /// IO.
    pub fn claim(&self, pid: u32) -> bool {
        if !self.can_look() {
            return false;
        }
        let mut known = self.known();
        if known.contains_key(&pid) {
            return false;
        }
        known.insert(pid, Answer::Resolving);
        true
    }

    /// The live session whose process is `pid`. Scans the sessions directory unless
    /// this pid is already resolved. This blocks: it reads each session's
    /// `meta.json` and probes the lock of the one whose pid matches. It never reads
    /// `status.json` or `events.ndjson`.
    pub fn resolve_blocking(&self, pid: u32) -> Option<SessionId> {
        if let Some(Answer::Found(found)) = self.known().get(&pid) {
            return *found;
        }
        let found = self.lookup(pid);
        match *self.known().entry(pid).or_insert(Answer::Resolving) {
            // Another scan of the pid finished first: keep its answer.
            Answer::Found(first) => first,
            ref mut slot @ Answer::Resolving => {
                *slot = Answer::Found(found);
                found
            }
        }
    }

    fn lookup(&self, pid: u32) -> Option<SessionId> {
        #[cfg(test)]
        if let Some(fake) = &self.inner.fake {
            return (fake.0)(pid);
        }
        self.inner
            .root
            .as_ref()
            .and_then(|root| scan(root.path(), pid, self.inner.own))
    }

    /// What [`resolve_blocking`](Self::resolve_blocking) found for `pid`.
    /// Never does IO.
    pub fn get(&self, pid: u32) -> Option<SessionId> {
        match self.known().get(&pid) {
            Some(Answer::Found(found)) => *found,
            Some(Answer::Resolving) | None => None,
        }
    }

    fn known(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Answer>> {
        self.inner
            .known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

fn scan(root: &Path, pid: u32, own: Option<SessionId>) -> Option<SessionId> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                tracing::debug!(error = %e, "cannot name a lock holder's session");
            }
            return None;
        }
    };
    entries.filter_map(Result::ok).find_map(|entry| {
        // A name that is not an id, such as a `.removing-…` tomb, is no session.
        let id = entry
            .file_name()
            .to_str()
            .and_then(|s| SessionId::parse(s).ok())?;
        if Some(id) == own {
            return None;
        }
        let dir = entry.path();
        // A missing, unreadable or too-new meta.json names no pid.
        let meta = SessionMeta::decode(&std::fs::read(dir.join(files::META)).ok()?).ok()?;
        if meta.owner_pid != pid {
            return None;
        }
        // Only a live session holds its lock. An ended session whose pid was reused
        // does not.
        lockfile::is_held(&dir.join(files::LOCK))
            .ok()
            .filter(|live| *live)
            .map(|_| id)
    })
}
