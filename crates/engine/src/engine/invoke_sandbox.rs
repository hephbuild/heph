//! The sandbox of one entrypoint invocation (N10, R11, E20).
//!
//! A build's sandbox is per address (`<home>/sandbox/<pkg>/__target_<name>`)
//! and serialized by the execute lock. An invocation takes no lock, so it gets
//! its own directory instead, and any number of invocations of one target run
//! at once — in one heph process or in many sharing a home:
//!
//! ```text
//! <home>/sandbox/<pkg>/__invoke/<name>/<random>/
//!                                        .owner   flock'd for the invocation's life
//! ```
//!
//! * **Created exclusively.** The leaf `create_dir` is exclusive and retried,
//!   a bounded number of times, on `AlreadyExists` only — a pre-created name is
//!   skipped, never reused. Any other error (EACCES, ENOSPC, ENAMETOOLONG)
//!   fails at once. The name is random, not `<pid>_<n>`: two containers sharing
//!   a home can both be pid 1.
//! * **Owned through `.owner`.** The lock file is created under a name the
//!   sweep never looks at (`.owner-pending`), locked, and only then renamed to
//!   `.owner`, so a sweeper can never find an `.owner` that is not yet held.
//!   The kernel drops the lock if heph is SIGKILLed, which is what makes the
//!   leftover sweepable.
//! * **Torn down synchronously** on every exit, success or failure, before the
//!   invocation returns: an invocation has no log tail to keep for a
//!   diagnostic, and a unique path would leak one tree per failed run. The
//!   `.owner` fd is held until `remove_dir_all` has finished, so a sweeper
//!   cannot race the teardown into the same tree.
//! * **Swept** when a crash left one: only a directory containing `.owner`
//!   (or, a crash between the lock and the rename, only `.owner-pending`)
//!   whose lock is free is eligible, nothing is followed through a symlink,
//!   and a directory with neither — anything else that happens to live there —
//!   is left alone. A creator whose fresh `.owner-pending` a sweeper locked
//!   first takes another name. The lock file is removed last, so a teardown
//!   that fails partway stays sweepable. A live invocation's tree is never
//!   walked into. `invoke`
//!   sweeps its own target's siblings (on the cleaner's reclaim lane);
//!   `heph gc` sweeps every one under `<home>/sandbox`.
//!
//! **Client-named sandboxes** (`heph run --invocation <ID>`, EP6) live at
//! `<parent>/id-<ID>/`, guarded by a per-ID lock file `<parent>/.id-<ID>.lock`
//! that only owners hold. It is held from before the create until the tree is
//! gone, a teardown queued by a dropped run included, so a second owner of a
//! live ID is refused ([`IdLockError::Held`]). A sweep only ever takes a free
//! one whose `id-<ID>` is gone (what a SIGKILLed holder leaves), to unlink it
//! while holding it. `id-<ID>` is only ever made by an exclusive rename of an
//! already-claimed random-named sandbox, and renamed back to a random name
//! (by its owner's teardown, a reclaim, or a sweep, each holding its
//! `.owner`) before its removal, so `id-<ID>` never exists without its lock
//! file, and a failed removal leaves an ordinary leftover, never a jammed ID
//! (barring a failed rename-out followed by a failed in-place removal, the
//! one path left that can leave a lockless `id-<ID>`).
//! Because that path is reused, a sweep checks, once it holds a lock, that the
//! lock file is still the one at the path it opened.
//!
//! An invocation never goes through FUSE, on any platform: every path here is
//! the plain one under `<home>/sandbox`.
//!
//! No `sandbox_cleaner::generation` claim is taken: that registry orders the
//! jobs of *one reused path* and is never pruned, so claiming a unique path per
//! invocation would grow it by one entry per call (Open 9). Exclusive creation
//! already makes the path this invocation's alone.

use anyhow::Context as _;
use hmodel::htaddr::Addr;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

/// The directory component every invocation sandbox lives under, inside its
/// package's sandbox dir.
pub(crate) const INVOKE_DIR: &str = "__invoke";
/// The prefix of a build's per-address sandbox (`__target_<name>`), which an
/// invocation's directory must never be mistaken for or land in.
pub(crate) const BUILD_SANDBOX_PREFIX: &str = "__target_";
/// The lock file that marks a live invocation.
const OWNER: &str = ".owner";
/// The lock file's name until it is held.
const OWNER_PENDING: &str = ".owner-pending";
/// How many taken names an exclusive create skips before giving up. Each one
/// needs a 128-bit random name to be taken already.
const CREATE_ATTEMPTS: usize = 8;
/// How many fresh sandboxes a create may lose to a concurrent sweep before
/// giving up. Kept apart from [`CREATE_ATTEMPTS`]: losing is an ordinary race
/// (a sweep that reaches `.owner-pending` between its create and its lock),
/// not a name collision, and a creator descheduled in that window under load
/// loses several in a row — 8 shared with collisions was exhausted on a busy
/// CI runner. The bound only stops a create spinning against a sweep that
/// never ends.
const SWEPT_ATTEMPTS: usize = 64;

/// `<home>/sandbox/<pkg>/__invoke/<name>`: the parent of every invocation
/// sandbox of `addr`. Nested rather than `__invoke_<name>`, so the siblings
/// of target `foo` never include `foo_bar`'s.
pub(crate) fn invoke_parent(home: &Path, addr: &Addr) -> PathBuf {
    let mut dir = home.join("sandbox");
    for c in addr.package.components() {
        dir = dir.join(c);
    }
    let dir = dir.join(INVOKE_DIR);
    if addr.args.is_empty() {
        dir.join(&addr.name)
    } else {
        dir.join(format!("{}_{}", addr.name, addr.hash_str()))
    }
}

/// One live invocation's sandbox: the directory, and the held `.owner` lock
/// that says so.
///
/// [`teardown`](Self::teardown) removes it synchronously. Dropped without one
/// — the invoking future was abandoned — it queues the same removal on the
/// cleaner's reclaim lane, the `.owner` fd (and a client-named one's per-ID
/// lock) moving into the job, when it was created with a pending counter;
/// without one (tests) it only releases the locks, leaving the tree for the
/// next sweep exactly as a SIGKILL would.
#[derive(Debug)]
pub(crate) struct InvokeSandbox {
    dir: PathBuf,
    /// The `flock`ed `.owner`, held, never read; `None` once torn down.
    owner: Option<File>,
    pending: Option<crate::engine::sandbox_cleaner::PendingCounter>,
    /// A client-named sandbox's per-ID lock (EP6), released only once the
    /// tree is gone.
    id_lock: Option<IdLock>,
    /// What the teardown waits for before it removes anything, with every
    /// lock still held: a test's gate
    /// ([`Engine::set_invocation_teardown_gate`]). Empty, and a no-op,
    /// outside tests.
    ///
    /// [`Engine::set_invocation_teardown_gate`]: crate::engine::Engine::set_invocation_teardown_gate
    hold: crate::engine::sandbox_cleaner::RemovalHold,
}

impl InvokeSandbox {
    /// Create a fresh sandbox under `parent`, exclusively. `pending` is the
    /// request's background counter, for the drop path's queued removal.
    pub(crate) fn create(
        parent: &Path,
        pending: Option<crate::engine::sandbox_cleaner::PendingCounter>,
    ) -> anyhow::Result<Self> {
        let mut sbx = Self::create_with_names(
            parent,
            std::iter::repeat_with(|| uuid::Uuid::new_v4().simple().to_string()),
        )?;
        sbx.pending = pending;
        Ok(sbx)
    }

    /// [`create`](Self::create) with the candidate names given, so a test can
    /// pre-create one.
    fn create_with_names(
        parent: &Path,
        names: impl IntoIterator<Item = String>,
    ) -> anyhow::Result<Self> {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create invocation sandbox parent {}", parent.display()))?;
        let (mut taken, mut swept) = (0, 0);
        let mut names = names.into_iter();
        while taken < CREATE_ATTEMPTS && swept < SWEPT_ATTEMPTS {
            let Some(name) = names.next() else { break };
            let dir = parent.join(&name);
            match std::fs::create_dir(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    taken += 1;
                    continue;
                }
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("create invocation sandbox {}", dir.display()));
                }
            }
            let owner = match claim(&dir) {
                Ok(owner) => owner,
                // A sweeper took the fresh `.owner-pending` for a crash's
                // leftover in the instant before we locked it: it is removing
                // the directory (`WouldBlock`), or already has, under the open
                // or the rename (`NotFound`). Take another name.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::NotFound
                    ) =>
                {
                    swept += 1;
                    continue;
                }
                Err(e) => {
                    // Ours, and nobody else's yet: leave nothing behind.
                    drop(hcore::fsutil::remove_dir_all(&dir));
                    return Err(e)
                        .with_context(|| format!("claim invocation sandbox {}", dir.display()));
                }
            };
            return Ok(Self {
                dir,
                owner: Some(owner),
                pending: None,
                id_lock: None,
                hold: Default::default(),
            });
        }
        anyhow::bail!(
            "could not create a fresh invocation sandbox under {}: {taken} names were taken, \
             {swept} lost to a concurrent sweep",
            parent.display()
        )
    }

    /// Create a fresh sandbox under `parent` named `id-<ID>` (EP6), with the
    /// ID's lock already held. Under that lock: a leftover `id-<ID>` heph
    /// made (it holds `.owner` or `.owner-pending`) is moved out of the ID
    /// and removed, without following symlinks; anything else there is
    /// refused ([`ForeignEntry`]), never entered. The sandbox is then created
    /// and claimed under a random name exactly as [`create`](Self::create)
    /// does, and only then renamed to `id-<ID>` with an exclusive rename, so
    /// `id-<ID>` never exists without its `.owner`. A reclaim waiting on a
    /// sweeper that holds the leftover's lock stops once `cancelled` says so.
    pub(crate) fn create_named(
        parent: &Path,
        id: &InvocationId,
        id_lock: IdLock,
        pending: Option<crate::engine::sandbox_cleaner::PendingCounter>,
        cancelled: &dyn Fn() -> bool,
    ) -> anyhow::Result<Self> {
        let named = parent.join(id.dir_name());
        reclaim_leftover(parent, &named, cancelled)?;
        let mut sbx = Self::create_with_names(
            parent,
            std::iter::repeat_with(|| uuid::Uuid::new_v4().simple().to_string()),
        )?;
        if let Err(e) = rename_exclusive(&sbx.dir, &named) {
            // Torn down under its random name: the ID was never this one's.
            // A removal that fails leaves a sweepable random-named leftover.
            let dir = sbx.dir.clone();
            if let Err(te) = sbx.teardown() {
                tracing::debug!(
                    error = %te,
                    dir = %dir.display(),
                    "invocation sandbox: tear down an unnamed sandbox",
                );
            }
            return Err(if e.kind() == io::ErrorKind::AlreadyExists {
                ForeignEntry {
                    path: named,
                    what: "appeared while the ID was locked",
                }
                .into()
            } else {
                anyhow::Error::new(e).context(format!(
                    "rename the invocation sandbox to {}",
                    named.display()
                ))
            });
        }
        sbx.dir = named;
        sbx.id_lock = Some(id_lock);
        sbx.pending = pending;
        Ok(sbx)
    }

    /// Hold this sandbox's teardown, queued or synchronous, at `hold` before
    /// it removes anything.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_teardown_hold(
        mut self,
        hold: crate::engine::sandbox_cleaner::RemovalHold,
    ) -> Self {
        self.hold = hold;
        self
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Remove the sandbox, holding `.owner` (and a client-named one's ID
    /// lock) until the tree is gone. Blocking; call it through
    /// `hcore::blocking`.
    pub(crate) fn teardown(mut self) -> io::Result<()> {
        let released = Released {
            dir: std::mem::take(&mut self.dir),
            owner: self.owner.take(),
            id_lock: self.id_lock.take(),
            hold: std::mem::take(&mut self.hold),
        };
        released.run()
    }
}

impl Drop for InvokeSandbox {
    fn drop(&mut self) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        let Some(owner) = self.owner.take() else {
            return;
        };
        let released = Released {
            dir: std::mem::take(&mut self.dir),
            owner: Some(owner),
            id_lock: self.id_lock.take(),
            hold: std::mem::take(&mut self.hold),
        };
        crate::engine::sandbox_cleaner::enqueue(
            crate::engine::sandbox_cleaner::Lane::Reclaim,
            format!(
                "reclaim abandoned invocation sandbox {}",
                released.dir.display()
            ),
            Box::new(move || released.run()),
            pending,
        );
    }
}

/// What a teardown releases, in order: a client-named sandbox is first
/// renamed out of its ID, then the tree is removed, then `.owner` and the ID
/// lock go. A removal that fails partway leaves today's random-named
/// leftover, sweepable, and the ID free; a rename that fails leaves the
/// removal in place, which keeps the lock file until the rest is gone, so
/// what is left of `id-<ID>` is the ID's next owner's to reclaim.
struct Released {
    dir: PathBuf,
    owner: Option<File>,
    id_lock: Option<IdLock>,
    hold: crate::engine::sandbox_cleaner::RemovalHold,
}

impl Released {
    fn run(self) -> io::Result<()> {
        self.run_with(remove_owner_last)
    }

    /// [`run`](Self::run) with the tree's removal given, so a test can make
    /// it fail partway.
    fn run_with(self, remover: fn(&Path) -> io::Result<()>) -> io::Result<()> {
        let Self {
            dir,
            owner,
            id_lock,
            hold,
        } = self;
        hold.wait();
        let dir = match (&id_lock, dir.parent()) {
            (Some(_), Some(parent)) => match rename_out(&dir, parent) {
                Ok(moved) => moved,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        dir = %dir.display(),
                        "could not rename the invocation sandbox out of its ID; removing it in place",
                    );
                    dir
                }
            },
            _ => dir,
        };
        let res = remove_with(&dir, remover);
        drop(owner);
        drop(id_lock);
        res
    }
}

/// Remove an owned invocation sandbox, with an already-gone tree a success.
///
/// The lock file goes last: a removal that fails partway (EACCES on something
/// the tool left, EBUSY) leaves the tree with its `.owner` — or its
/// `.owner-pending` — still there, so the next sweep finds it eligible once
/// the lock is free, instead of an owner-less tree no sweep may touch. A
/// directory the tool made read-only is made writable and the removal retried
/// once, as `hcore::fsutil::remove_dir_all` does.
fn remove(dir: &Path) -> io::Result<()> {
    remove_with(dir, remove_owner_last)
}

fn remove_with(dir: &Path, remover: fn(&Path) -> io::Result<()>) -> io::Result<()> {
    match remover(dir) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            hcore::fsutil::make_readwrite_tree(dir);
            remover(dir)
        }
        other => other,
    }
}

/// An invocation ID (ED13): `[a-z0-9_-]{1,64}`, checked at construction.
/// Lowercase so it names one directory on a case-insensitive volume too, and
/// with no `.` or `/`, so `id-<ID>` is always one path component under the
/// invocation parent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InvocationId(String);

/// Why a string is not an [`InvocationId`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid invocation ID {given:?}: {why}; an ID is 1 to 64 characters of `a-z`, `0-9`, `_` \
     and `-`"
)]
pub struct InvalidInvocationId {
    pub given: String,
    pub why: &'static str,
}

impl InvocationId {
    pub const MAX_LEN: usize = 64;

    pub fn new(s: &str) -> Result<Self, InvalidInvocationId> {
        let refuse = |why| InvalidInvocationId {
            given: s.to_owned(),
            why,
        };
        if s.is_empty() {
            return Err(refuse("it is empty"));
        }
        if s.len() > Self::MAX_LEN {
            return Err(refuse("it is longer than 64 characters"));
        }
        if let Some(c) = s
            .chars()
            .find(|c| !matches!(c, 'a'..='z' | '0'..='9' | '_' | '-'))
        {
            return Err(refuse(if c.is_ascii_uppercase() {
                "it has an upper-case letter (IDs are lowercase)"
            } else {
                "it has a character outside the allowed set"
            }));
        }
        Ok(Self(s.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `id-<ID>`: the sandbox directory's name.
    pub(crate) fn dir_name(&self) -> String {
        format!("{ID_DIR_PREFIX}{}", self.0)
    }

    /// `.id-<ID>.lock`: the per-ID lock beside the sandboxes, a dot name and
    /// a file, which a sweep only ever unlinks while holding it free.
    fn lock_name(&self) -> String {
        format!("{ID_LOCK_PREFIX}{}{ID_LOCK_SUFFIX}", self.0)
    }
}

/// A client-named sandbox's directory is `id-<ID>`.
const ID_DIR_PREFIX: &str = "id-";
/// Its lock beside it is `.id-<ID>.lock`.
const ID_LOCK_PREFIX: &str = ".id-";
const ID_LOCK_SUFFIX: &str = ".lock";

impl std::str::FromStr for InvocationId {
    type Err = InvalidInvocationId;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl std::fmt::Display for InvocationId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Who holds an invocation ID: what its owner writes into the per-ID lock
/// file once it holds it. Best-effort and typed; read back only by
/// [`IdLock::acquire`], never parsed out of any other text.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InvocationHolder {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

/// How many times [`IdLock::acquire`] retries a lock file that was replaced
/// between its open and its lock (a holder releasing). Each retry needs a
/// whole release to land in that window.
const ID_LOCK_ATTEMPTS: usize = 64;
/// How many times, [`SWEEP_HOLD_POLL`] apart, [`IdLock::acquire`] tries a
/// held lock file again before calling its holder live: long enough for a
/// sweep's hold (a lock, two stats and an unlink), and a fraction of any
/// real holder's run.
const SWEEP_HOLD_POLLS: usize = 10;
const SWEEP_HOLD_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// The held per-ID lock `<parent>/.id-<ID>.lock` (EP6). Held only by an
/// owner; a sweep takes a free one only to unlink it ([`sweep_id_locks`]).
/// Released by unlinking the file while still holding it, so the file never
/// outlives a clean release; an acquirer that opened the old file finds, once
/// it locks it, that the path no longer names it, and retries.
#[derive(Debug)]
pub(crate) struct IdLock {
    path: PathBuf,
    file: File,
}

/// [`IdLock::acquire`]'s refusals: a live owner holds the ID, or something
/// heph did not make sits at the lock file's path.
#[derive(Debug)]
pub(crate) enum IdLockError {
    Held(InvocationHolder),
    Foreign(ForeignEntry),
    Io(io::Error),
}

impl IdLock {
    /// Take `id`'s lock under `parent` without waiting, and write `holder`
    /// into it. Blocking IO; call it through `hcore::blocking`.
    pub(crate) fn acquire(
        parent: &Path,
        id: &InvocationId,
        holder: &InvocationHolder,
    ) -> Result<Self, IdLockError> {
        use std::io::{Read as _, Seek as _, Write as _};
        use std::os::unix::fs::MetadataExt as _;
        std::fs::create_dir_all(parent).map_err(IdLockError::Io)?;
        let path = parent.join(id.lock_name());
        let foreign = |what| {
            IdLockError::Foreign(ForeignEntry {
                path: path.clone(),
                what,
            })
        };
        'open: for _ in 0..ID_LOCK_ATTEMPTS {
            // `O_NONBLOCK`: a FIFO planted at the path cannot block the open
            // before the plain-file check below.
            let opened = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o644)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
                .open(&path);
            let mut file = match opened {
                Ok(f) => f,
                Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                    return Err(foreign("the ID's lock file is a symlink"));
                }
                Err(e) if e.raw_os_error() == Some(libc::EISDIR) => {
                    return Err(foreign("the ID's lock file is a directory"));
                }
                Err(e) => return Err(IdLockError::Io(e)),
            };
            let opened_meta = file.metadata().map_err(IdLockError::Io)?;
            if !opened_meta.is_file() {
                return Err(foreign("the ID's lock file is not a plain file"));
            }
            // A sweep takes a free lock file for the few syscalls it needs
            // to unlink it (what a SIGKILLed holder left): wait that out, and
            // retry if it went, rather than call the sweep a live holder. A
            // live holder keeps it for its whole run.
            let mut locked = false;
            for _ in 0..SWEEP_HOLD_POLLS {
                if try_lock_exclusive(&file).map_err(IdLockError::Io)? {
                    locked = true;
                    break;
                }
                let same = std::fs::symlink_metadata(&path)
                    .is_ok_and(|m| m.dev() == opened_meta.dev() && m.ino() == opened_meta.ino());
                if !same {
                    continue 'open;
                }
                std::thread::sleep(SWEEP_HOLD_POLL);
            }
            if !locked {
                // Best-effort: a holder that has not written yet reads as
                // unknown, never as an error.
                let mut text = String::new();
                drop(file.read_to_string(&mut text));
                return Err(IdLockError::Held(
                    serde_json::from_str(&text).unwrap_or_default(),
                ));
            }
            let held = file.metadata().map_err(IdLockError::Io)?;
            match std::fs::symlink_metadata(&path) {
                Ok(m) if m.dev() == held.dev() && m.ino() == held.ino() => {}
                // Released (unlinked) or replaced between the open and the
                // lock: what we hold is no longer the ID's lock.
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(IdLockError::Io(e)),
            }
            // A SIGKILLed holder's stamp is replaced, never read as ours.
            let stamp = serde_json::to_vec(holder).unwrap_or_default();
            let written = file
                .set_len(0)
                .and_then(|()| file.rewind())
                .and_then(|()| file.write_all(&stamp));
            if let Err(e) = written {
                tracing::debug!(error = %e, path = %path.display(), "invocation ID lock: stamp");
            }
            return Ok(Self { path, file });
        }
        Err(IdLockError::Io(io::Error::other(format!(
            "the lock file {} kept being replaced while it was locked",
            path.display()
        ))))
    }
}

impl Drop for IdLock {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt as _;
        // Unlinked while held, and only while the path still names what is
        // held: an acquirer never takes a lock that is about to go.
        let ours = match (self.file.metadata(), std::fs::symlink_metadata(&self.path)) {
            (Ok(held), Ok(m)) => m.dev() == held.dev() && m.ino() == held.ino(),
            _ => false,
        };
        if ours && let Err(e) = std::fs::remove_file(&self.path) {
            tracing::debug!(error = %e, path = %self.path.display(), "invocation ID lock: unlink");
        }
    }
}

/// An `id-<ID>` heph did not make (a symlink, a file, or a directory with no
/// `.owner` or `.owner-pending`), or a `.id-<ID>.lock` that is not a plain
/// file: refused, never entered, followed or removed.
#[derive(Debug, thiserror::Error)]
#[error(
    "{} exists and is not what heph makes for an invocation ID ({what}); heph leaves it alone. \
     Remove it yourself, or pick another invocation ID",
    .path.display()
)]
pub struct ForeignEntry {
    pub path: PathBuf,
    pub what: &'static str,
}

/// How long a reclaim waits for a sweeper that holds a leftover's lock: the
/// sweeper removes the tree, and a tree takes as long as it takes.
const RECLAIM_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// Under the ID's lock: remove a leftover `named` heph made, or refuse
/// anything else there. Nothing is followed through a symlink: the leftover
/// is opened `O_NOFOLLOW | O_DIRECTORY` and its lock file `openat` it.
///
/// An `id-<ID>` with no lock file in it is foreign at once: whatever removes
/// one heph made (a teardown, a reclaim, a sweep) first renames it out of the
/// ID while holding its `.owner`, so no remover in this build ever leaves
/// `id-<ID>` without its lock file in passing. An older heph sharing the home
/// still sweeps in place; in its unlink-then-rmdir window a reclaim reports a
/// spurious `ForeignEntry` once, and the ID is not jammed.
fn reclaim_leftover(
    parent: &Path,
    named: &Path,
    cancelled: &dyn Fn() -> bool,
) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let deadline = std::time::Instant::now() + RECLAIM_WAIT;
    loop {
        let meta = match std::fs::symlink_metadata(named) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("stat {}", named.display())),
        };
        if !meta.is_dir() {
            return Err(ForeignEntry {
                path: named.to_path_buf(),
                what: if meta.is_symlink() {
                    "a symlink"
                } else {
                    "not a directory"
                },
            }
            .into());
        }
        let dir = match open_dir_nofollow(named) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) if is_not_a_dir(&e) => {
                return Err(ForeignEntry {
                    path: named.to_path_buf(),
                    what: "not a directory",
                }
                .into());
            }
            Err(e) => return Err(e).with_context(|| format!("open {}", named.display())),
        };
        let dir_meta = dir
            .metadata()
            .with_context(|| format!("stat the opened {}", named.display()))?;
        let still_named = || {
            std::fs::symlink_metadata(named)
                .is_ok_and(|m| m.dev() == dir_meta.dev() && m.ino() == dir_meta.ino())
        };
        let lock = open_lock_at(&dir)
            .with_context(|| format!("open the lock file in {}", named.display()))?;
        let Some((lock_name, lock)) = lock else {
            // A sweeper renamed the tree we opened out of the ID and is
            // removing it: look again.
            if !still_named() {
                continue;
            }
            return Err(ForeignEntry {
                path: named.to_path_buf(),
                what: "a directory with no heph lock file in it",
            }
            .into());
        };
        // Only a sweeper (or a fork's fd copy, until its exec) can hold it:
        // a live owner of this ID would hold the ID lock we hold. Wait,
        // unless the request is cancelled.
        let lock_path = || named.join(lock_name);
        loop {
            if try_lock_exclusive(&lock)
                .with_context(|| format!("lock {}", lock_path().display()))?
            {
                break;
            }
            if cancelled() {
                return Err(
                    anyhow::Error::new(hplugin::error::CancelledError).context(format!(
                        "waiting for the leftover {} to be released",
                        named.display()
                    )),
                );
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "{} is still locked after {}s; its lock is held by a process other than an \
                 invocation's owner",
                named.display(),
                RECLAIM_WAIT.as_secs()
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // Still the tree we opened, its lock file still the one we hold:
        // else a sweeper removed it while we waited, so look again.
        let held = lock
            .metadata()
            .with_context(|| format!("stat the held {}", lock_path().display()))?;
        let same = still_named()
            && std::fs::symlink_metadata(lock_path())
                .is_ok_and(|m| m.dev() == held.dev() && m.ino() == held.ino());
        if !same {
            continue;
        }
        // Out of the ID first: a removal that fails partway then leaves a
        // random-named leftover the sweeps own, not a jammed ID.
        let moved = rename_out(named, parent)
            .with_context(|| format!("move the leftover {} out of its ID", named.display()))?;
        if let Err(e) = remove(&moved) {
            tracing::warn!(
                error = %e,
                dir = %moved.display(),
                "could not remove a leftover invocation sandbox; the next sweep or `heph gc` does",
            );
        }
        drop(lock);
        return Ok(());
    }
}

fn is_not_a_dir(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP))
}

/// `dir`, opened as a directory without following a symlink at its last
/// component.
fn open_dir_nofollow(dir: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)
}

/// The lock file inside the directory `dir`, `.owner` first: opened relative
/// to `dir`'s fd, never through a symlink, a plain file only. `O_NONBLOCK`,
/// so a FIFO planted under the name cannot block the open before the check.
fn open_lock_at(dir: &File) -> io::Result<Option<(&'static str, File)>> {
    for name in [OWNER, OWNER_PENDING] {
        match rustix::fs::openat(
            dir,
            name,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::CLOEXEC
                | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        ) {
            Ok(fd) => {
                let f = File::from(fd);
                if f.metadata()?.is_file() {
                    return Ok(Some((name, f)));
                }
            }
            Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(None)
}

/// Rename `from` to `to` only if `to` does not exist: `renameat2` with
/// `RENAME_NOREPLACE` on Linux, `renameatx_np` with `RENAME_EXCL` on macOS
/// (both through `rustix`). A filesystem that supports neither flag falls
/// back to `rename`, which still never replaces a non-empty directory, a file
/// or a symlink. An existing `to` is `AlreadyExists`.
fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    let res = rustix::fs::renameat_with(
        rustix::fs::CWD,
        from,
        rustix::fs::CWD,
        to,
        rustix::fs::RenameFlags::NOREPLACE,
    );
    match res {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::EXIST) => Err(io::Error::from(io::ErrorKind::AlreadyExists)),
        Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::NOTSUP) => {
            // Check-then-rename: weaker than the flag, since an empty
            // directory created at `to` between the check and the rename is
            // replaced. Acceptable here: every renamer *into* an `id-<ID>`
            // holds that ID's lock, so none races another, and a rename out
            // goes to a fresh random name nobody else picks. What it cannot
            // stop, a foreign empty directory planted in that window, is
            // replaced rather than entered: nothing of it is followed or
            // kept.
            match std::fs::symlink_metadata(to) {
                Ok(_) => Err(io::Error::from(io::ErrorKind::AlreadyExists)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::rename(from, to),
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e.into()),
    }
}

/// Rename `dir` to a fresh random name under `parent`, exclusively; the new
/// path.
fn rename_out(dir: &Path, parent: &Path) -> io::Result<PathBuf> {
    let mut last = io::Error::from(io::ErrorKind::AlreadyExists);
    for _ in 0..CREATE_ATTEMPTS {
        let to = parent.join(uuid::Uuid::new_v4().simple().to_string());
        match rename_exclusive(dir, &to) {
            Ok(()) => return Ok(to),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = e,
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

fn remove_owner_last(dir: &Path) -> io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if name == OWNER || name == OWNER_PENDING {
            continue;
        }
        let path = entry.path();
        // The entry's own type: a symlink is unlinked, never followed.
        let res = if entry.file_type()?.is_dir() {
            hcore::fsutil::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match res {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    for lock in [OWNER, OWNER_PENDING] {
        match std::fs::remove_file(dir.join(lock)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    match std::fs::remove_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Create `.owner-pending` in the fresh `dir`, lock it, and only then name it
/// `.owner`: no sweeper ever sees an `.owner` that is not held.
fn claim(dir: &Path) -> io::Result<File> {
    let pending = dir.join(OWNER_PENDING);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&pending)?;
    if !try_lock_exclusive(&file)? {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "a just-created owner file is already locked",
        ));
    }
    std::fs::rename(&pending, dir.join(OWNER))?;
    Ok(file)
}

/// `flock(LOCK_EX | LOCK_NB)`: `Ok(false)` when another open file description
/// holds it, in this process or another.
fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    // SAFETY: `file` owns a valid open fd for the duration of the call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(err)
    }
}

/// Remove every invocation sandbox directly under `parent` whose `.owner` lock
/// is free: what a SIGKILLed heph left. Returns how many went. Best-effort: a
/// failure is logged and the entry skipped.
pub(crate) fn sweep(parent: &Path) -> usize {
    let entries = match std::fs::read_dir(parent) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return 0,
        Err(e) => {
            tracing::warn!(error = %e, dir = %parent.display(), "invocation sweep: read dir");
            return 0;
        }
    };
    let mut removed = 0;
    let mut id_locks = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        // `file_type` is the entry's own type: a symlink is never followed.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if name.as_encoded_bytes().starts_with(b".") {
            // A per-ID lock file is looked at once the leftovers are gone;
            // anything else hidden is never a candidate.
            if file_type.is_file() && id_of_lock_name(&name).is_some() {
                id_locks.push(name);
            }
            continue;
        }
        if !file_type.is_dir() {
            continue;
        }
        let dir = entry.path();
        match sweep_one(&dir) {
            Ok(true) => removed += 1,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(error = %e, dir = %dir.display(), "invocation sweep: remove");
            }
        }
    }
    for name in id_locks {
        if let Err(e) = sweep_id_lock(parent, &name) {
            tracing::warn!(
                error = %e,
                dir = %parent.display(),
                lock = ?name,
                "invocation sweep: remove a stale ID lock",
            );
        }
    }
    removed
}

/// The `<ID>` of a `.id-<ID>.lock` file name.
fn id_of_lock_name(name: &std::ffi::OsStr) -> Option<&[u8]> {
    name.as_encoded_bytes()
        .strip_prefix(ID_LOCK_PREFIX.as_bytes())?
        .strip_suffix(ID_LOCK_SUFFIX.as_bytes())
        .filter(|id| !id.is_empty())
}

/// Unlink `parent/name`, a `.id-<ID>.lock` nobody holds whose `id-<ID>` is
/// gone: what a SIGKILLed owner leaves once its tree is swept. Taken, checked
/// still to be the file at the path, and unlinked while held, exactly as an
/// owner releases it: an acquirer that opened it meanwhile finds, once it
/// locks it, that the path no longer names it, and retries
/// ([`IdLock::acquire`]). `Ok(false)` when it is held, replaced, or its
/// sandbox exists.
fn sweep_id_lock(parent: &Path, name: &std::ffi::OsStr) -> io::Result<bool> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;
    let Some(id) = id_of_lock_name(name) else {
        return Ok(false);
    };
    let mut dir_name = std::ffi::OsString::from(ID_DIR_PREFIX);
    dir_name.push(std::ffi::OsStr::from_bytes(id));
    let named = parent.join(dir_name);
    let sandbox_exists = || std::fs::symlink_metadata(&named).is_ok();
    if sandbox_exists() {
        return Ok(false);
    }
    let Some(lock) = open_lock(parent, name)? else {
        return Ok(false);
    };
    if !try_lock_exclusive(&lock)? {
        return Ok(false);
    }
    let path = parent.join(name);
    let held = lock.metadata()?;
    let ours = std::fs::symlink_metadata(&path)
        .is_ok_and(|m| m.dev() == held.dev() && m.ino() == held.ino());
    // Under the lock no owner can rename a sandbox in: look once more.
    if !ours || sandbox_exists() {
        return Ok(false);
    }
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Open `dir/name` as a lock file: `None` when it is absent or not a plain
/// file (a symlink is never followed, a FIFO never blocks the open).
fn open_lock(dir: &Path, name: impl AsRef<Path>) -> io::Result<Option<File>> {
    match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(dir.join(name))
    {
        Ok(f) if f.metadata()?.is_file() => Ok(Some(f)),
        Ok(_) => Ok(None),
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ELOOP)
                || e.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Whether `dir` is an invocation sandbox, live or not: it has a lock file.
fn has_lock_file(dir: &Path) -> bool {
    [OWNER, OWNER_PENDING]
        .iter()
        .any(|name| std::fs::symlink_metadata(dir.join(name)).is_ok_and(|m| m.is_file()))
}

/// Remove `dir` if it has an `.owner` nobody holds — or, failing that, an
/// `.owner-pending` nobody holds: a crash between the lock and the rename.
/// A creator that has made `.owner-pending` but not locked it yet loses the
/// race to the lock and takes another name. `Ok(false)` when it is not
/// eligible or is live.
fn sweep_one(dir: &Path) -> io::Result<bool> {
    let Some((name, lock)) = open_sweep_lock(dir)? else {
        return Ok(false);
    };
    sweep_locked(dir, name, &lock)
}

/// The lock file a sweep of `dir` takes, `.owner` first; `None` when it has
/// neither: not an invocation sandbox this sweep may touch.
fn open_sweep_lock(dir: &Path) -> io::Result<Option<(&'static str, File)>> {
    for name in [OWNER, OWNER_PENDING] {
        if let Some(f) = open_lock(dir, name)? {
            return Ok(Some((name, f)));
        }
    }
    Ok(None)
}

/// Lock `lock` (opened as `dir/name`) and, if it is free and `dir/name` is
/// still that file, remove `dir`. The check matters once a path is reused:
/// an owner can reclaim a client-named leftover (removing it under its lock)
/// and rename its own live sandbox in at the same path between this sweep's
/// open and its lock, and the lock this sweep then takes is the removed
/// leftover's, not the live one's. While held, the path cannot change: only
/// a holder of this very lock moves or removes the tree.
fn sweep_locked(dir: &Path, name: &str, lock: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;
    if !try_lock_exclusive(lock)? {
        return Ok(false);
    }
    let held = lock.metadata()?;
    match std::fs::symlink_metadata(dir.join(name)) {
        Ok(m) if m.dev() == held.dev() && m.ino() == held.ino() => {}
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound || is_not_a_dir(&e) => return Ok(false),
        Err(e) => return Err(e),
    }
    // A client-named leftover goes out of its ID first, as a teardown's and
    // a reclaim's do: `id-<ID>` never stands without its lock file, and a
    // removal that fails partway leaves a random-named leftover, not a jammed
    // ID.
    let is_named = dir
        .file_name()
        .is_some_and(|n| n.as_encoded_bytes().starts_with(ID_DIR_PREFIX.as_bytes()));
    let moved;
    let dir = match dir.parent() {
        Some(parent) if is_named => {
            moved = rename_out(dir, parent)?;
            moved.as_path()
        }
        _ => dir,
    };
    // Held across the removal, as the owner's own teardown holds it.
    match remove(dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// `heph gc`'s sweep: every invocation sandbox under `sandbox_root` whose lock
/// is free. Walks package directories only — never into a build's
/// `__target_*` sandbox, never into an invocation's own tree, never through a
/// symlink.
pub(crate) fn sweep_all(sandbox_root: &Path) -> usize {
    let mut removed = 0;
    let mut stack = vec![sandbox_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            if name.starts_with(BUILD_SANDBOX_PREFIX.as_bytes()) || name.starts_with(b".") {
                continue;
            }
            let path = entry.path();
            // A live invocation's own tree (what the sweep below left) is
            // never walked: it is the tool's, and can be arbitrarily deep.
            if has_lock_file(&path) {
                continue;
            }
            if name == INVOKE_DIR.as_bytes() {
                // `__invoke/<name>/<random>`: sweep each target's siblings. A
                // package component that happens to be named `__invoke` is
                // walked too: its subdirectories have no `.owner`, so the
                // sweep leaves them, and their packages are descended into.
                if let Ok(targets) = std::fs::read_dir(&path) {
                    for t in targets.flatten() {
                        if t.file_type().is_ok_and(|ft| ft.is_dir())
                            && !t
                                .file_name()
                                .as_encoded_bytes()
                                .starts_with(BUILD_SANDBOX_PREFIX.as_bytes())
                        {
                            removed += sweep(&t.path());
                        }
                    }
                }
            }
            stack.push(path);
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pre-created name is skipped, not reused; any other create error fails
    /// at once rather than retrying (R11).
    #[test]
    fn invoke_sandbox_name_collision_retries() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let parent = tmp.path().join("p");
        std::fs::create_dir_all(parent.join("taken"))?;
        std::fs::write(parent.join("taken/mine"), b"someone else's")?;

        let sbx = InvokeSandbox::create_with_names(&parent, ["taken", "fresh"].map(String::from))?;
        assert_eq!(sbx.dir(), parent.join("fresh"));
        assert!(sbx.dir().join(OWNER).is_file(), "owned");
        assert!(!sbx.dir().join(OWNER_PENDING).exists());
        assert!(
            parent.join("taken/mine").exists(),
            "the taken one is untouched"
        );

        let all_taken = InvokeSandbox::create_with_names(&parent, ["taken"].map(String::from));
        assert!(all_taken.is_err(), "exhausted names fail");

        // ENAMETOOLONG is not AlreadyExists: no retry, a named error.
        let err =
            InvokeSandbox::create_with_names(&parent, ["x".repeat(300)]).expect_err("too long");
        assert!(
            format!("{err:#}").contains("create invocation sandbox"),
            "{err:#}"
        );

        // A name near NAME_MAX still works.
        let long = InvokeSandbox::create_with_names(&parent, ["y".repeat(250)])?;
        long.teardown()?;

        sbx.teardown()?;
        assert!(!parent.join("fresh").exists(), "teardown removes it");
        Ok(())
    }

    fn id(s: &str) -> InvocationId {
        InvocationId::new(s).expect("valid id")
    }

    fn holder() -> InvocationHolder {
        InvocationHolder {
            pid: Some(std::process::id()),
            session: Some("s-1".into()),
        }
    }

    /// A client-named sandbox under `parent`.
    fn named(parent: &Path, x: &InvocationId) -> anyhow::Result<InvokeSandbox> {
        let lock = IdLock::acquire(parent, x, &holder()).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        InvokeSandbox::create_named(parent, x, lock, None, &|| false)
    }

    /// A sweep that opened a leftover `id-x`'s `.owner` and locks it only
    /// after the ID's next owner reclaimed that leftover and renamed its own
    /// live sandbox in at the same path holds the dead leftover's lock: it
    /// must not remove the live tree now at the path (EP6). Red without the
    /// inode check in `sweep_locked`.
    #[test]
    fn sweep_never_removes_a_sandbox_renamed_into_a_reused_path() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let parent = tmp.path().join("p");
        let x = id("x");
        // The leftover a SIGKILL leaves: `id-x` with a free `.owner`.
        drop(named(&parent, &x)?);
        let path = parent.join("id-x");
        assert!(path.join(OWNER).is_file());

        // The sweep gets as far as opening its lock file.
        let (name, stale) = open_sweep_lock(&path)?.context("a leftover has a lock file")?;
        // The next owner reclaims it and renames its own sandbox in.
        let live = named(&parent, &x)?;
        assert_eq!(live.dir(), path);
        // The sweep resumes.
        assert!(
            !sweep_locked(&path, name, &stale)?,
            "the live tree is not swept"
        );
        assert!(path.join(OWNER).is_file(), "the live tree is intact");
        assert_eq!(sweep(&parent), 0, "a full sweep keeps it too");
        live.teardown()?;
        assert!(!path.exists());
        Ok(())
    }

    /// A teardown whose removal fails partway leaves a random-named leftover
    /// with its `.owner` (sweepable), and frees the ID at once. Runs in its own
    /// process ([`rerun_alone`]): it counts what a sweep removes.
    #[test]
    fn invocation_failed_teardown_frees_id() -> anyhow::Result<()> {
        if rerun_alone(FAILED_TEARDOWN_TEST)? {
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let parent = tmp.path().join("p");
        let x = id("x");
        let mut sbx = named(&parent, &x)?;
        std::fs::create_dir_all(sbx.dir().join("ws/a"))?;
        std::fs::write(sbx.dir().join("ws/a/f"), b"x")?;
        let released = Released {
            dir: std::mem::take(&mut sbx.dir),
            owner: sbx.owner.take(),
            id_lock: sbx.id_lock.take(),
            hold: Default::default(),
        };
        drop(sbx);
        // Removes the tool's files, then fails before the lock file goes.
        fn fails_partway(dir: &Path) -> io::Result<()> {
            hcore::fsutil::remove_dir_all(&dir.join("ws"))?;
            Err(io::Error::other("EBUSY stand-in"))
        }
        assert!(
            released.run_with(fails_partway).is_err(),
            "the failure is reported"
        );

        assert!(!parent.join("id-x").exists(), "the ID's path is free");
        assert!(
            !parent.join(".id-x.lock").exists(),
            "the ID lock is released"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&parent)?
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(leftovers.len(), 1, "{leftovers:?}");
        assert!(
            leftovers[0].join(OWNER).is_file(),
            "the leftover stays sweepable"
        );

        // Reusable at once, and the leftover is the sweep's.
        let again = named(&parent, &x)?;
        assert_eq!(sweep(&parent), 1);
        again.teardown()?;
        assert_eq!(std::fs::read_dir(&parent)?.count(), 0, "nothing left");
        Ok(())
    }

    /// A SIGKILLed owner's `.id-x.lock` (free, its `id-x` swept) is unlinked
    /// by the sweep; one that is held, or whose `id-x` still exists, is kept,
    /// and so is anything else hidden. Runs in its own process
    /// ([`rerun_alone`]).
    #[test]
    fn sweep_unlinks_a_stale_id_lock() -> anyhow::Result<()> {
        if rerun_alone(STALE_ID_LOCK_TEST)? {
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let parent = tmp.path().join("p");
        // x: a dead owner's leftover tree and lock.
        drop(named(&parent, &id("x"))?);
        let x_lock = parent.join(".id-x.lock");
        // A dropped IdLock unlinks its file; a SIGKILL does not: put one back.
        std::fs::write(&x_lock, br#"{"pid":1}"#)?;
        // y: a live owner.
        let live = named(&parent, &id("y"))?;
        // z: a free lock beside a tree nobody swept yet (a sibling's sweep
        // runs first), and a hidden file that is not a lock.
        std::fs::write(parent.join(".id-z.lock"), b"garbage")?;
        std::fs::create_dir_all(parent.join("id-z"))?;
        std::fs::write(parent.join(".other"), b"")?;

        assert_eq!(sweep(&parent), 1, "the dead tree goes");
        assert!(!x_lock.exists(), "and its stale lock after it");
        assert!(parent.join(".id-y.lock").is_file(), "a held lock stays");
        assert!(parent.join(".id-z.lock").is_file(), "its id-z exists");
        assert!(parent.join(".other").is_file());
        live.teardown()?;
        Ok(())
    }

    /// A lockless `id-x` is foreign at once (no wait for a sweeper's rmdir:
    /// every remover renames the tree out first), and a reclaim waiting on a
    /// leftover's lock stops when cancelled. Runs in its own process
    /// ([`rerun_alone`]): it takes a lock the line before released.
    #[test]
    fn reclaim_refuses_lockless_at_once_and_stops_when_cancelled() -> anyhow::Result<()> {
        if rerun_alone(RECLAIM_TEST)? {
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let parent = tmp.path().join("p");
        std::fs::create_dir_all(parent.join("id-bare"))?;
        let started = std::time::Instant::now();
        let err = reclaim_leftover(&parent, &parent.join("id-bare"), &|| false)
            .expect_err("lockless is foreign");
        assert!(err.downcast_ref::<ForeignEntry>().is_some(), "{err:#}");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(400),
            "refused without waiting: {:?}",
            started.elapsed()
        );

        // A leftover whose `.owner` another open file description holds (a
        // sweeper, as far as the reclaim can tell).
        drop(named(&parent, &id("x"))?);
        let held = std::fs::File::open(parent.join("id-x").join(OWNER))?;
        assert!(try_lock_exclusive(&held)?);
        let err = reclaim_leftover(&parent, &parent.join("id-x"), &|| true).expect_err("cancelled");
        assert!(
            err.downcast_ref::<hplugin::error::CancelledError>()
                .is_some(),
            "{err:#}"
        );
        assert!(parent.join("id-x").join(OWNER).is_file(), "left alone");
        Ok(())
    }

    /// A second owner of a held ID is refused, naming the holder from the
    /// lock file; once released, the ID is free and the file gone.
    #[test]
    fn id_lock_refuses_a_second_owner() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let x = id("x");
        let first =
            IdLock::acquire(tmp.path(), &x, &holder()).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        match IdLock::acquire(tmp.path(), &x, &InvocationHolder::default()) {
            Err(IdLockError::Held(h)) => assert_eq!(h, holder()),
            other => panic!("expected Held, got {other:?}"),
        }
        drop(first);
        assert!(!tmp.path().join(".id-x.lock").exists());
        let second = IdLock::acquire(tmp.path(), &x, &InvocationHolder::default());
        assert!(second.is_ok(), "{second:?}");
        Ok(())
    }

    /// A sweeper running while invocations create their sandboxes never fails
    /// a create: whether it took the fresh `.owner-pending` before the creator
    /// locked it (`WouldBlock`) or had already removed the directory
    /// (`NotFound` from the open or the rename), the creator takes another
    /// name. 16 concurrent invocations hit the second case about 1 in 120.
    #[test]
    fn create_survives_a_concurrent_sweep() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let parent = tmp.path().join("p");
        std::fs::create_dir_all(&parent)?;
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| -> anyhow::Result<()> {
            s.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    sweep(&parent);
                }
            });
            let creators: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| -> anyhow::Result<()> {
                        for _ in 0..300 {
                            InvokeSandbox::create(&parent, None)?.teardown()?;
                        }
                        Ok(())
                    })
                })
                .collect();
            let results: Vec<_> = creators.into_iter().map(|h| h.join()).collect();
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            for r in results {
                r.map_err(|p| anyhow::anyhow!("creator panicked: {p:?}"))??;
            }
            Ok(())
        })
    }

    /// The env var under which the test re-execs itself as a lock holder.
    const HOLDER: &str = "HEPH_TEST_INVOKE_OWNER_HOLDER";
    /// The env var under which a sweep test runs in its own process.
    const ALONE: &str = "HEPH_TEST_INVOKE_SWEEP_ALONE";
    const STALE_TEST: &str = "engine::invoke_sandbox::tests::stale_invoke_sandbox_swept";
    const SWEEP_ALL_TEST: &str = "engine::invoke_sandbox::tests::sweep_all_finds_every_package";
    const FAILED_TEARDOWN_TEST: &str =
        "engine::invoke_sandbox::tests::invocation_failed_teardown_frees_id";
    const STALE_ID_LOCK_TEST: &str = "engine::invoke_sandbox::tests::sweep_unlinks_a_stale_id_lock";
    const RECLAIM_TEST: &str =
        "engine::invoke_sandbox::tests::reclaim_refuses_lockless_at_once_and_stops_when_cancelled";

    /// Re-run the test `name` alone in a fresh process of this test binary,
    /// and fail if it fails there. `Ok(true)` in the calling process, which
    /// has nothing left to do; `Ok(false)` in the re-run, which runs the body.
    ///
    /// A test that releases a `.owner` lock and then counts what a sweep
    /// removes needs this. `flock` belongs to the open file description and
    /// `fork` copies every fd, so a child that another test forks on another
    /// thread holds a copy of the lock until it execs. The sweep then sees that
    /// sandbox as live and keeps it, which is right: its lock is held.
    /// `cargo test` runs every test of the binary in one process; nextest's
    /// one process per test never shows it.
    fn rerun_alone(name: &str) -> anyhow::Result<bool> {
        if std::env::var_os(ALONE).is_some() {
            return Ok(false);
        }
        let out = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", name, "--test-threads=1"])
            .env(ALONE, "1")
            .stdin(std::process::Stdio::null())
            .output()
            .with_context(|| format!("re-run {name} alone"))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        // `--exact` with a name that matches nothing runs no test and exits 0.
        anyhow::ensure!(
            out.status.success() && stdout.contains(" 1 passed;"),
            "{name}, re-run alone, failed ({}):\n{stdout}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(true)
    }

    /// A crash leftover is swept; a live one — held in this process or in
    /// another — is not; nothing without `.owner` or behind a symlink is
    /// touched (R11's adversarial rows). Runs in its own process
    /// ([`rerun_alone`]).
    #[test]
    fn stale_invoke_sandbox_swept() -> anyhow::Result<()> {
        // The cross-process holder: lock `.owner`, say so, wait for EOF.
        if let Some(path) = std::env::var_os(HOLDER) {
            let f = std::fs::OpenOptions::new().read(true).open(&path)?;
            assert!(try_lock_exclusive(&f)?, "the holder locks");
            // libtest prints `test <name> ... ` without a newline first, so
            // the token is searched for, not matched as a whole line.
            println!("\nheph-owner-locked");
            let mut sink = String::new();
            drop(std::io::stdin().read_line(&mut sink));
            std::process::exit(0);
        }
        if rerun_alone(STALE_TEST)? {
            return Ok(());
        }

        let tmp = tempfile::tempdir()?;
        let parent = tmp.path().join("sandbox/pkg/__invoke/t");

        // A crash leftover: owned, then the owner went away. Read-only
        // contents included.
        let dead = InvokeSandbox::create(&parent, None)?;
        let dead_dir = dead.dir().to_path_buf();
        std::fs::create_dir_all(dead_dir.join("ws/ro"))?;
        std::fs::write(dead_dir.join("ws/ro/f"), b"x")?;
        std::fs::set_permissions(
            dead_dir.join("ws/ro"),
            std::os::unix::fs::PermissionsExt::from_mode(0o555),
        )?;
        drop(dead);

        // Live in this process.
        let live = InvokeSandbox::create(&parent, None)?;

        // No lock file at all; a crash between the lock and the rename (an
        // unlocked `.owner-pending`, swept); a create in that window, live.
        let bare = parent.join("bare");
        std::fs::create_dir_all(&bare)?;
        let pending = parent.join("pending");
        std::fs::create_dir_all(&pending)?;
        std::fs::write(pending.join(OWNER_PENDING), b"")?;
        let pending_live = parent.join("pending-live");
        std::fs::create_dir_all(&pending_live)?;
        std::fs::write(pending_live.join(OWNER_PENDING), b"")?;
        let pending_lock = std::fs::File::open(pending_live.join(OWNER_PENDING))?;
        assert!(try_lock_exclusive(&pending_lock)?);

        // `.owner` as a symlink to a free lock file elsewhere.
        let linked = parent.join("linked");
        std::fs::create_dir_all(&linked)?;
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::write(&elsewhere, b"")?;
        std::os::unix::fs::symlink(&elsewhere, linked.join(OWNER))?;

        // A symlinked sandbox dir pointing at a free, owned tree elsewhere.
        let victim = tmp.path().join("victim");
        std::fs::create_dir_all(&victim)?;
        std::fs::write(victim.join(OWNER), b"")?;
        std::os::unix::fs::symlink(&victim, parent.join("via-symlink"))?;

        // Live in another process.
        let other = InvokeSandbox::create(&parent, None)?;
        let other_dir = other.dir().to_path_buf();
        drop(other);
        let mut holder = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", STALE_TEST])
            .args(["--nocapture", "--test-threads=1"])
            .env(HOLDER, other_dir.join(OWNER))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        {
            use std::io::BufRead as _;
            let out = holder.stdout.take().context("holder stdout")?;
            // Read off-thread, bounded: a holder that never locks must fail
            // the test, not hang it.
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut lines = std::io::BufReader::new(out).lines();
                let locked =
                    lines.any(|l| l.as_ref().is_ok_and(|l| l.contains("heph-owner-locked")));
                // A gone receiver already failed the test.
                let _sent = tx.send(locked);
            });
            let locked = rx.recv_timeout(std::time::Duration::from_secs(60));
            if locked != Ok(true) {
                drop(holder.kill());
                panic!("the holder never took the lock: {locked:?}");
            }
        }

        assert_eq!(sweep(&parent), 2, "only the crash leftovers go");
        assert!(!dead_dir.exists());
        assert!(
            !pending.exists(),
            "an unlocked `.owner-pending` is a leftover"
        );
        for kept in [live.dir(), &bare, &pending_live, &linked, &other_dir] {
            assert!(kept.exists(), "{} kept", kept.display());
        }
        assert!(victim.join(OWNER).exists(), "a symlink is never followed");

        // Released, in each process, they go.
        drop(holder.stdin.take());
        holder.wait()?;
        let live_dir = live.dir().to_path_buf();
        drop(live);
        drop(pending_lock);
        assert_eq!(sweep(&parent), 3);
        assert!(!live_dir.exists() && !other_dir.exists() && !pending_live.exists());
        assert!(bare.exists() && linked.exists());
        Ok(())
    }

    /// `heph gc`'s walk finds leftovers in any package, steps over a build's
    /// sandbox and over a package component named `__invoke`'s own targets.
    /// Runs in its own process ([`rerun_alone`]).
    #[test]
    fn sweep_all_finds_every_package() -> anyhow::Result<()> {
        if rerun_alone(SWEEP_ALL_TEST)? {
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("sandbox");
        let a = InvokeSandbox::create(&root.join("a/__invoke/t"), None)?;
        let b = InvokeSandbox::create(&root.join("a/b/__invoke/u"), None)?;
        // A package named `__invoke`, with a build sandbox in it.
        let build = root.join("a/__invoke/__target_x");
        std::fs::create_dir_all(build.join("ws"))?;
        std::fs::write(build.join(OWNER), b"")?;
        // An invocation sandbox inside a build sandbox is not one.
        let inside = root.join("a/__target_y/__invoke/v/z");
        std::fs::create_dir_all(&inside)?;
        std::fs::write(inside.join(OWNER), b"")?;
        // A live invocation whose tool built what looks like a leftover in its
        // own tree: the walk never descends into a live invocation.
        let live = InvokeSandbox::create(&root.join("c/__invoke/w"), None)?;
        let nested = live.dir().join("ws/c/__invoke/n/q");
        std::fs::create_dir_all(&nested)?;
        std::fs::write(nested.join(OWNER), b"")?;
        let (a_dir, b_dir) = (a.dir().to_path_buf(), b.dir().to_path_buf());
        drop((a, b));
        assert_eq!(sweep_all(&root), 2);
        assert!(!a_dir.exists() && !b_dir.exists());
        assert!(inside.exists(), "a build sandbox is never walked into");
        assert!(
            nested.exists(),
            "a live invocation's tree is never walked into"
        );
        live.teardown()?;
        Ok(())
    }
}
