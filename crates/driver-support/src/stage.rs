//! Shared read-only input staging for the OS-copy sandbox runner.
//!
//! When FUSE is unavailable the OS runner materializes every input by copying
//! its bytes into each consumer's sandbox. For inputs a target only *reads*
//! (tools, hermetic SDKs, …) that copy is pure waste: the same artifact is
//! unpacked once per consuming target. Staging hoists that work out — an
//! artifact is materialized **once** into a content-addressed, read-only stage
//! dir under `<home>/stage/`, and every consumer gets cheap links into its
//! sandbox (a subtree symlink, or per file a hardlink — an APFS clone on
//! macOS) instead of a fresh byte-for-byte copy. This is the common-
//! subexpression elimination the FUSE path gets for free via its in-memory
//! union filesystem.
//!
//! The stage dir is marked read-only the way the Go module cache marks
//! downloaded modules read-only (`0o555` dirs, write bits stripped from files)
//! so a buggy consumer can't corrupt the shared copy. Materialization is
//! serialized with an advisory file lock so concurrent consumers (in-process
//! tasks or separate `heph` processes) cooperate: the first writes, the rest
//! reuse.

use anyhow::Context;
use hcore::hartifactcontent::{Content, unpack};
use hcore::hasync::Cancellable;
use hlock::hlock::{FLock, Lock};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Input annotation opting a dep into read-only staging. Value must be the
/// string `"true"`. Set by producers for artifacts the consuming target only
/// reads and never mutates (e.g. exec `tools`). Absent (the default) keeps the
/// legacy copy-into-sandbox behavior.
pub use hplugin::driver::input_facts::READ_ONLY_ANNOTATION;

/// Input annotation (value `"true"`) forcing per-file staging: the artifact is
/// linked file-by-file (see `share_file`) and the list records every file,
/// instead of the default whole-subtree directory symlink. Set by producers
/// whose consumer reads the per-input list to enumerate individual files (e.g.
/// exec `tools`, which flattens each tool file into a `bin/` dir by basename).
/// Without it an
/// unfiltered read-only input is exposed as one directory symlink and the list
/// records only that subtree root — which a per-file consumer cannot use.
///
/// It applies to the artifacts that have a list: an input's `Support`
/// artifacts (its `support_files`) have none, and the OS runner links them as
/// a subtree whatever this annotation says.
pub use hplugin::driver::input_facts::STAGE_PER_FILE_ANNOTATION;

/// Map an arbitrary key (a source addr like `//pkg/sub:name`) to a single
/// filesystem-safe path component, so the stage tree stays human-readable.
fn sanitize_component(key: &str) -> String {
    key.chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '_' | '-' => c,
            _ => '_',
        })
        .collect()
}

/// Materialize `content` once into the shared stage and symlink it into
/// `link_root` (the consumer's unpack root inside the sandbox).
///
/// `key_prefix` is a debug-only path segment (typically the source addr); the
/// real cache key is the artifact's content hash, so two producers emitting
/// identical bytes share one stage entry. `list`/`filters` mirror [`unpack`]:
/// absolute paths of linked files are appended to the list file, and a
/// non-empty `filters` restricts the exposed set to those exact relative
/// paths. `filters` is an owned slice (not a closure) so the future stays
/// `Send` across the lock-acquire await.
///
/// Falls back to a direct (unshared) unpack into `link_root` when the artifact
/// has no content hash — without a stable key there is nothing to share on,
/// and nothing to hold (`Ok(None)`).
///
/// Otherwise the entry is **held** before anything links to it (N3, E14): a
/// shared `flock` on its `<hash>.lock`, taken after materializing, with
/// `.ready` re-checked under it, and returned as a [`StageHold`]. The caller
/// keeps it for as long as the run uses the links — the managed layer hands
/// it out through `RunResponse.sandbox_guards` — and `clear_stage`, which
/// takes the same lock exclusively with a non-blocking try, skips the entry
/// meanwhile instead of deleting it under the run. On any error the hold
/// drops with the future, so a failed or cancelled stage holds nothing.
#[expect(
    clippy::too_many_arguments,
    reason = "each parameter is a distinct, irreducible input (content, stage root, \
              link root, list sink, filters, link mode, cancel token); a struct would \
              only move the noise"
)]
pub async fn stage_and_link(
    content: &Arc<dyn Content>,
    stage_root: &Path,
    key_prefix: &str,
    link_root: &Path,
    list: Option<&mut ListFile>,
    filters: &[String],
    per_file: bool,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<Option<StageHold>> {
    stage_and_link_with_hook(
        content,
        stage_root,
        key_prefix,
        link_root,
        list,
        filters,
        per_file,
        ctoken,
        &|_| {},
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "`stage_and_link`'s parameters plus the test hook"
)]
async fn stage_and_link_with_hook(
    content: &Arc<dyn Content>,
    stage_root: &Path,
    key_prefix: &str,
    link_root: &Path,
    list: Option<&mut ListFile>,
    filters: &[String],
    per_file: bool,
    ctoken: &(dyn Cancellable + Send + Sync),
    hook: HoldHook<'_>,
) -> anyhow::Result<Option<StageHold>> {
    let hashout = content
        .hashout()
        .with_context(|| format!("hashout for staging ({key_prefix})"))?;
    if hashout.is_empty() {
        // No stable key → nothing to dedup on; behave like the copy path.
        // Its own append handle on the list interleaves safely with `list`'s:
        // both append whole writes with `O_APPEND`, nothing is buffered.
        crate::driver_managed::unpack_blocking(
            Arc::clone(content),
            link_root.to_path_buf(),
            list.map(|l| l.path().to_path_buf()),
            filters.to_vec(),
            ctoken,
        )
        .await
        .with_context(|| format!("unshared unpack into {:?} (no content hash)", link_root))?;
        return Ok(None);
    }

    let group_dir = stage_root.join(sanitize_component(key_prefix));
    let entry = group_dir.join(&hashout);
    let hold = hold_entry(content, &group_dir, &hashout, ctoken, hook).await?;

    // Unfiltered inputs (the common case: a whole self-contained read-only tree
    // like the Go SDK) get the *largest non-colliding subtree* symlinked in —
    // O(depth) symlinks instead of O(files) hardlinks. The Go SDK is ~11k tiny
    // files; per-file hardlinking is metadata-syscall-bound and no cheaper than
    // copying. A directory symlink makes both staging *and* sandbox teardown
    // O(1) (teardown removes one symlink, not 11k read-only files).
    //
    // Two cases keep the per-file hardlink path (`link_tree`), which records
    // every file in the list: filtered inputs (selecting individual files), and
    // `per_file` inputs whose consumer reads the list to enumerate files (exec
    // `tools` flatten each file into a `bin/` dir by basename — a subtree symlink
    // would list only the directory root, which they cannot use). `link_tree`
    // with empty filters links the whole tree.
    //
    // Both link paths stay on the calling worker, unlike the materialize above:
    // they touch no cache and cannot park on the write queue, they wait on no
    // lock (the hold is already in hand), and the common one (`link_symlinked`)
    // is O(depth) syscalls. `link_tree` is O(files) and would be worth
    // offloading if a filtered input ever got large — the exec `tools` shape it
    // serves is a handful of files.
    if !filters.is_empty() || per_file {
        let files = StagedFiles {
            entry: &entry,
            list: files_list_path(&group_dir, &hashout),
            ident: hold.ident,
        };
        link_tree(&files, link_root, list, filters)
            .with_context(|| format!("link staged {:?} into {:?}", entry, link_root))?;
    } else {
        link_symlinked(&entry, link_root, list)
            .with_context(|| format!("symlink staged {:?} into {:?}", entry, link_root))?;
    }
    Ok(Some(hold))
}

/// Materialize the entry if it is not, then take its shared hold and re-check
/// `.ready` under it; retried when a `clear_stage` lands in the window between
/// the two.
async fn hold_entry(
    content: &Arc<dyn Content>,
    group_dir: &Path,
    hashout: &str,
    ctoken: &(dyn Cancellable + Send + Sync),
    hook: HoldHook<'_>,
) -> anyhow::Result<StageHold> {
    for _ in 0..HOLD_ATTEMPTS {
        ensure_materialized(content, group_dir, hashout, ctoken).await?;
        if let Some(hold) = try_hold(group_dir, hashout, ctoken, hook).await? {
            return Ok(hold);
        }
    }
    anyhow::bail!(
        "stage entry {} kept disappearing between materializing and holding it \
         ({HOLD_ATTEMPTS} attempts); is something clearing the stage in a loop?",
        group_dir.join(hashout).display()
    )
}

/// The entry's exclusive lock, or `None` once its `.ready` witness appears
/// while waiting for it.
///
/// A waiter must not wait for the lock alone. The materializer that wins takes
/// a shared hold right after publishing, and a hold lasts as long as its owner
/// keeps the links: a run, or a credential's kept fetch sandbox, which is the
/// engine's whole life. A consumer that checked `.ready` just before it was
/// written would otherwise wait on that hold until the engine exits.
///
/// A waiter in this process wakes when the materializer releases the lock
/// ([`ReleaseNotifying`]); the poll, capped at [`LOCK_POLL_CAP`], is for a
/// materializer in another process, which cannot notify.
async fn lock_unless_ready(
    lock: &FLock,
    lock_path: &Path,
    ready: &Path,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<Option<hlock::hlock::FWriteGuard>> {
    lock_unless_ready_polling(
        lock,
        lock_path,
        ready,
        ctoken,
        std::time::Duration::from_millis(1),
        LOCK_POLL_CAP,
    )
    .await
}

/// The longest a stage lock waiter sleeps between two looks at the lock and
/// the `.ready` witness, when nothing in this process wakes it first.
const LOCK_POLL_CAP: std::time::Duration = std::time::Duration::from_millis(10);

/// [`lock_unless_ready`] polling every `first`, doubling up to `poll_cap`: a
/// test makes both long to show an in-process waiter wakes on the release,
/// not the poll.
async fn lock_unless_ready_polling(
    lock: &FLock,
    lock_path: &Path,
    ready: &Path,
    ctoken: &(dyn Cancellable + Send + Sync),
    first: std::time::Duration,
    poll_cap: std::time::Duration,
) -> anyhow::Result<Option<hlock::hlock::FWriteGuard>> {
    let notify = release_notify(lock_path);
    let mut backoff = first.min(poll_cap);
    loop {
        if ctoken.is_cancelled() {
            return Err(anyhow::Error::new(hplugin::error::CancelledError));
        }
        // Registered before the look, so a release between the look and the
        // wait wakes this round instead of being missed.
        let released = notify.notified();
        tokio::pin!(released);
        released.as_mut().enable();
        if let Some(guard) = lock.try_lock()? {
            return Ok(Some(guard));
        }
        if ready.exists() {
            return Ok(None);
        }
        tokio::select! {
            biased;
            () = ctoken.cancelled() => {
                return Err(anyhow::Error::new(hplugin::error::CancelledError));
            }
            () = &mut released => {}
            () = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(poll_cap);
    }
}

/// The in-process waiters of each stage lock, by lock path. Weak, so an entry
/// nobody waits on costs a pointer until the next prune.
static RELEASE_NOTIFIES: std::sync::Mutex<
    Option<std::collections::HashMap<PathBuf, std::sync::Weak<tokio::sync::Notify>>>,
> = std::sync::Mutex::new(None);

/// The `Notify` a waiter on `lock_path` registers with; shared by every
/// waiter on it in this process while one is alive.
fn release_notify(lock_path: &Path) -> Arc<tokio::sync::Notify> {
    let mut guard = RELEASE_NOTIFIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let map = guard.get_or_insert_with(std::collections::HashMap::new);
    if let Some(n) = map.get(lock_path).and_then(std::sync::Weak::upgrade) {
        return n;
    }
    // Entries whose waiters are gone are dropped once the map has grown past
    // a few: the map stays the size of what is contended right now.
    if map.len() >= 64 {
        map.retain(|_, w| w.strong_count() > 0);
    }
    let n = Arc::new(tokio::sync::Notify::new());
    map.insert(lock_path.to_path_buf(), Arc::downgrade(&n));
    n
}

/// Wake this process's waiters on `lock_path`, if any.
fn notify_released(lock_path: &Path) {
    let n = RELEASE_NOTIFIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|m| m.get(lock_path))
        .and_then(std::sync::Weak::upgrade);
    if let Some(n) = n {
        n.notify_waiters();
    }
}

/// A stage entry's exclusive guard that, once released, wakes this process's
/// waiters on it: they find `.ready` (or, after a failure, a free lock) at
/// once rather than at their next poll.
struct ReleaseNotifying {
    guard: Option<hlock::hlock::FWriteGuard>,
    lock_path: PathBuf,
}

impl Drop for ReleaseNotifying {
    fn drop(&mut self) {
        // Released first: a woken waiter's `try_lock` must find it free.
        drop(self.guard.take());
        notify_released(&self.lock_path);
    }
}

/// Materialize `content` as the stage entry `<group_dir>/<hashout>` unless its
/// `.ready` witness already says it is complete.
async fn ensure_materialized(
    content: &Arc<dyn Content>,
    group_dir: &Path,
    hashout: &str,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<()> {
    let entry = group_dir.join(hashout);
    let ready = group_dir.join(format!("{hashout}.ready"));
    let lock_path = group_dir.join(format!("{hashout}.lock"));

    // Fast path: a prior consumer already materialized this artifact.
    if !ready.exists() {
        std::fs::create_dir_all(group_dir)
            .with_context(|| format!("create stage group dir {:?}", group_dir))?;
        let lock = FLock::new(&lock_path);
        let Some(guard) = lock_unless_ready(&lock, &lock_path, &ready, ctoken)
            .await
            .with_context(|| format!("acquire stage lock {:?}", lock_path))?
        else {
            // Published while we waited: go take the shared hold.
            return Ok(());
        };

        // Materialization reads the artifact's every byte out of the cache and
        // writes the whole tree to disk, and the cache read parks the calling
        // thread on any queued sqlite write to that key. Both belong off a
        // runtime worker.
        //
        // The **guard moves into the job**, so the lock spans exactly the
        // critical section it always did. Leaving it on this side would be a
        // cancellation hole rather than a style choice: a pool job runs to
        // completion even when its caller's future is dropped, so a cancelled
        // consumer would release the lock while its orphaned job kept unpacking
        // — and the next consumer, seeing no `.ready`, would take the lock and
        // `remove_dir_all` the tree out from under it. Owning the guard keeps
        // the whole "re-check, materialize, publish" sequence atomic against a
        // dropped caller, exactly as it was when it ran inline.
        //
        // `.ready` is written inside too: it is the witness that the entry is
        // complete, and publishing it from a future that may never be polled
        // again would leave a materialized entry nobody can use.
        //
        // A cancelled or dropped consumer stops the unpack early (see
        // `crate::stop`) rather than finishing it for nobody: it then errors
        // before `.ready`, still under the lock, and the next consumer clears
        // the partial entry under the same lock and starts over — the path a
        // crashed materialization already takes.
        let (content, entry_owned, ready_owned) =
            (Arc::clone(content), entry.clone(), ready.clone());
        let guard = ReleaseNotifying {
            guard: Some(guard),
            lock_path: lock_path.clone(),
        };
        crate::stop::run_blocking(ctoken, move |stop| {
            let _guard = guard;
            // Re-check under the lock: another writer may have finished while we
            // waited. The `.ready` marker is the witness, written last.
            if ready_owned.exists() {
                return Ok(());
            }
            materialize(content.as_ref(), &entry_owned, stop)
                .with_context(|| format!("materialize stage entry {:?}", entry_owned))?;
            std::fs::write(&ready_owned, b"")
                .with_context(|| format!("write stage ready marker {:?}", ready_owned))
        })
        .await?;
    }
    Ok(())
}

/// How many times a hold re-materializes an entry that vanished between its
/// `.ready` check and its lock before giving up. Each round needs a `gc` to
/// land in a window of a few syscalls.
const HOLD_ATTEMPTS: usize = 8;

/// The in-use hold on one stage entry: a shared `flock` on its `<key>.lock`,
/// for as long as a run links to it (N3, E14).
///
/// `clear_stage` takes the same lock exclusively with a non-blocking try, so
/// it skips a held entry rather than deleting it under the run. The fd is
/// `CLOEXEC`: only heph holds it, never the process it spawns. A shared
/// release never deletes the lock file, so a warm path that had to create it
/// leaves it for the next one.
#[derive(Debug)]
pub struct StageHold {
    path: PathBuf,
    /// The held entry directory's identity, read under the hold; keys the
    /// cached file list (see [`files_list_path`]).
    ident: Option<EntryIdent>,
    _guard: hlock::hlock::FReadGuard,
}

impl StageHold {
    /// The held entry's directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The test hook between a hold's `.ready` check and its lock — the window a
/// concurrent `gc` can land in.
type HoldHook<'h> = &'h (dyn Fn(&Path) + Send + Sync);

/// Take the shared hold on `<group_dir>/<key>`, then re-check under it that
/// the entry is still whole: `.ready` present and the directory there. The lock
/// itself re-checks that the `.lock` path still names the inode it locked
/// (`FRWLock`), which is what catches a `gc` that removed and recreated it.
/// `None` means the entry went in the window: the caller re-materializes and
/// tries again, holding nothing meanwhile — never the exclusive materialize
/// lock while a shared one on the same entry is held.
async fn try_hold(
    group_dir: &Path,
    key: &str,
    ctoken: &(dyn Cancellable + Send + Sync),
    hook: HoldHook<'_>,
) -> anyhow::Result<Option<StageHold>> {
    use hlock::hlock::RWLock as _;
    let entry = group_dir.join(key);
    hook(&entry);
    let lock_path = group_dir.join(format!("{key}.lock"));
    let guard = hlock::hlock::FRWLock::new(&lock_path)
        .read(ctoken)
        .await
        .with_context(|| format!("hold stage entry {:?}", entry))?;
    if !group_dir.join(format!("{key}.ready")).exists() {
        return Ok(None);
    }
    match std::fs::metadata(&entry) {
        Ok(md) if md.is_dir() => Ok(Some(StageHold {
            ident: EntryIdent::of(&md),
            path: entry,
            _guard: guard,
        })),
        _ => Ok(None),
    }
}

/// Which materialization of a stage entry a cached file list describes: the
/// entry directory's device, inode and change time. A `clear_stage` followed by
/// a re-materialization makes a new directory, so a list written for the old
/// one stops matching instead of being trusted for a tree it never saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntryIdent {
    dev: u64,
    ino: u64,
    ctime: i64,
    ctime_nsec: i64,
}

impl EntryIdent {
    #[cfg(unix)]
    fn of(md: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;
        Some(Self {
            dev: md.dev(),
            ino: md.ino(),
            ctime: md.ctime(),
            ctime_nsec: md.ctime_nsec(),
        })
    }

    #[cfg(not(unix))]
    fn of(_md: &std::fs::Metadata) -> Option<Self> {
        None
    }
}

/// Expose the staged tree under `link_root` by symlinking the deepest subtrees
/// that this input *exclusively* owns. Shared path prefixes — directories on a
/// single-child chain, which sibling inputs (or the consumer's own package dir)
/// also live under — are recreated as real directories so they stay writable;
/// the first directory that branches (multiple entries, or a file) is the
/// content root and gets one symlink covering its entire subtree.
///
/// Example (the Go SDK): `@heph/go/toolchain/<ver>` is a single-child chain, so
/// each level is a real dir; `…/<ver>/go` (bin, pkg, src, …) is symlinked whole.
/// A sibling like `@heph/go/std/fmt` (a consumer's own package) can then be
/// created under the real `@heph/go` without hitting the read-only stage.
///
/// Symlink targets are absolute paths into the persistent read-only stage, so
/// they outlive the sandbox and teardown just unlinks them. `list`, when
/// present, records each created symlink (not every file behind it).
#[cfg(unix)]
fn link_symlinked(
    entry: &Path,
    link_root: &Path,
    list: Option<&mut ListFile>,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(link_root)
        .with_context(|| format!("create link root {:?}", link_root))?;
    let mut listed = list.as_ref().map(|_| Vec::new());
    // `link_root` is a real (shared) directory: merge each staged child into it.
    merge_dir(entry, link_root, &mut listed)?;
    if let (Some(list), Some(listed)) = (list, listed) {
        list.append(&listed)?;
    }
    Ok(())
}

/// An input's list file (`list/input_<n>.list`), opened for append on
/// first use and kept open while consecutive inputs share it.
///
/// Every output of a multi-output tool is its own input with its own stage
/// entry, all appending to the one list of their shared origin: opening and
/// closing it per entry was two of the handful of syscalls each one cost. The
/// caller keeps one of these and swaps it when the path changes
/// ([`ListFile::reuse`]), so at most one list is open at a time however many
/// inputs a run has.
///
/// Writes are whole and unbuffered, so lines land in call order and interleave
/// safely with any other `O_APPEND` writer of the same file (the copy path's
/// `unpack`).
#[derive(Debug)]
pub struct ListFile {
    path: PathBuf,
    file: Option<std::fs::File>,
}

impl ListFile {
    /// A list at `path`, not yet opened (or created).
    pub fn new(path: PathBuf) -> Self {
        Self { path, file: None }
    }

    /// The `ListFile` in `slot` for `path`: the one already there if it is for
    /// `path`, else a fresh one replacing (and closing) it.
    pub fn reuse<'s>(slot: &'s mut Option<ListFile>, path: &Path) -> &'s mut ListFile {
        if slot.as_ref().is_none_or(|l| l.path != path) {
            *slot = None;
        }
        slot.get_or_insert_with(|| ListFile::new(path.to_path_buf()))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append `bytes`, creating the file on first use even when `bytes` is
    /// empty: a consumer opens every input's list, and an empty one is how it
    /// learns the input placed no files.
    fn append(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        use std::io::Write as _;
        let file = match &mut self.file {
            Some(f) => f,
            None => self.file.insert(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)
                    .with_context(|| format!("open list file {:?} (append)", self.path))?,
            ),
        };
        file.write_all(bytes)
            .with_context(|| format!("append to stage list file {:?}", self.path))
    }
}

/// `dst` is a real directory shared with other inputs; place each child of the
/// staged `src` directory into it.
#[cfg(unix)]
fn merge_dir(src: &Path, dst: &Path, list: &mut Option<Vec<u8>>) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst).with_context(|| format!("create real dir {:?}", dst))?;
    for ent in std::fs::read_dir(src).with_context(|| format!("read staged dir {:?}", src))? {
        let ent = ent.with_context(|| format!("read entry under {:?}", src))?;
        let name = ent.file_name();
        place_entry(&src.join(&name), &dst.join(&name), list)?;
    }
    Ok(())
}

/// Place one staged entry `src` at sandbox path `dst`: symlink the whole subtree
/// when `dst` is free and `src` is exclusively owned, recreate a real directory
/// and recurse on a shared single-child prefix, merge into an existing real dir,
/// or skip an identical existing symlink.
#[cfg(unix)]
fn place_entry(src: &Path, dst: &Path, list: &mut Option<Vec<u8>>) -> anyhow::Result<()> {
    use std::io::Write as _;

    let src_is_dir = std::fs::metadata(src).map(|m| m.is_dir()).unwrap_or(false);
    match std::fs::symlink_metadata(dst) {
        // Free slot.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A directory on a single-child chain is a shared prefix (siblings —
            // other inputs or the consumer's own package dir — live alongside
            // it), so keep it a real, writable directory and descend. Anything
            // else (a branching dir, or a file/symlink) is this input's own
            // content root → one symlink exposes the whole subtree.
            if src_is_dir && single_child_dir(src)?.is_some() {
                merge_dir(src, dst, list)?;
            } else {
                std::os::unix::fs::symlink(src, dst)
                    .with_context(|| format!("symlink {:?} -> {:?}", dst, src))?;
                if let Some(list) = list.as_mut() {
                    writeln!(list, "{}", dst.display())
                        .with_context(|| "append to stage list file")?;
                }
            }
        }
        // Already symlinked to this very staged path (identical content from an
        // earlier input, e.g. several `gosdk` deps) → idempotent. The file is
        // present, so still record it in *this* input's list: consumers (e.g.
        // exec `tools`) require every input's list to enumerate the files it
        // provides, even ones an earlier input already placed.
        Ok(md)
            if md.file_type().is_symlink()
                && std::fs::read_link(dst).map(|t| t == *src).unwrap_or(false) =>
        {
            if let Some(list) = list.as_mut() {
                writeln!(list, "{}", dst.display()).with_context(|| "append to stage list file")?;
            }
        }
        // Existing real directory shared with an earlier input → merge.
        Ok(md) if md.file_type().is_dir() && src_is_dir => {
            merge_dir(src, dst, list)?;
        }
        // An earlier input symlinked this path to *its own* content root, but
        // we (a different staged tree) also own a directory here — e.g. two
        // tool groups that each populate `tools/heph/bin`. Explode the symlink
        // into a real directory, re-link the earlier input's subtree, then
        // merge ours, so both coexist instead of colliding. Recursion descends
        // to the first level where the two trees actually diverge; a genuine
        // different-content file collision still bails below.
        Ok(md) if md.file_type().is_symlink() && src_is_dir => {
            let existing = std::fs::read_link(dst)
                .with_context(|| format!("readlink existing symlink {:?}", dst))?;
            let existing_is_dir = std::fs::metadata(&existing)
                .map(|m| m.is_dir())
                .unwrap_or(false);
            if !existing_is_dir {
                anyhow::bail!(
                    "staged input collides with existing sandbox entry at {:?} \
                     (existing symlink -> {:?} is not a directory, staged src={:?})",
                    dst,
                    existing,
                    src,
                );
            }
            std::fs::remove_file(dst)
                .with_context(|| format!("remove symlink before exploding {:?}", dst))?;
            std::fs::create_dir_all(dst)
                .with_context(|| format!("create real dir over exploded symlink {:?}", dst))?;
            // The earlier input's entries are re-linked but not listed: they
            // are its files, not ours, and its own list already names `dst`.
            merge_dir(&existing, dst, &mut None)?;
            merge_dir(src, dst, list)?;
        }
        // Leaf collision: we're placing a file/symlink and `dst` already holds a
        // non-directory. Two staged trees that differ overall can still share an
        // identical file — e.g. two `nodejs24` tool variants carrying the same
        // `bin/node` binary but diverging elsewhere, so they land in distinct
        // stage entries (keyed by whole-artifact hash) yet collide at the shared
        // leaf. Identical bytes are a no-op; differing bytes are a real conflict.
        Ok(md) if !src_is_dir && !md.file_type().is_dir() => {
            if !files_identical(src, dst).unwrap_or(false) {
                anyhow::bail!(
                    "staged input collides with existing sandbox entry at {:?} \
                     (existing={:?} -> {:?}, staged src={:?}; differing content)",
                    dst,
                    md.file_type(),
                    std::fs::read_link(dst).ok(),
                    src,
                );
            }
            // Identical bytes already in place — record it for this input's list
            // (see the idempotent-symlink arm above for why skipping the write
            // would starve a tool consumer's per-input file list).
            if let Some(list) = list.as_mut() {
                writeln!(list, "{}", dst.display()).with_context(|| "append to stage list file")?;
            }
        }
        // Irreconcilable type mismatch (e.g. a directory where a file already sits).
        Ok(md) => {
            anyhow::bail!(
                "staged input collides with existing sandbox entry at {:?} \
                 (existing={:?} -> {:?}, staged src={:?})",
                dst,
                md.file_type(),
                std::fs::read_link(dst).ok(),
                src,
            );
        }
        Err(e) => {
            return Err(e).with_context(|| format!("stat sandbox entry {:?}", dst));
        }
    }
    Ok(())
}

/// Whether the regular files at `a` and `b` have byte-identical content.
/// Follows symlinks. Returns `false` (not an error) if either side isn't a
/// regular file or their sizes differ — those are "not identical", which the
/// caller turns into a collision. Only invoked on the rare collision path, so a
/// streaming compare (no full read into memory) keeps a large shared binary
/// cheap to confirm.
#[cfg(unix)]
fn files_identical(a: &Path, b: &Path) -> anyhow::Result<bool> {
    use std::io::Read as _;

    let (ma, mb) = match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => (ma, mb),
        _ => return Ok(false),
    };
    if !ma.is_file() || !mb.is_file() || ma.len() != mb.len() {
        return Ok(false);
    }
    let mut fa = std::io::BufReader::new(
        std::fs::File::open(a).with_context(|| format!("open {:?} for compare", a))?,
    );
    let mut fb = std::io::BufReader::new(
        std::fs::File::open(b).with_context(|| format!("open {:?} for compare", b))?,
    );
    let mut ba = [0u8; 16 * 1024];
    let mut bb = [0u8; 16 * 1024];
    loop {
        let na = fa.read(&mut ba).with_context(|| format!("read {:?}", a))?;
        if na == 0 {
            return Ok(true); // equal lengths → both exhausted together
        }
        // `na <= buf.len()`, so these splits never panic (and dodge the
        // indexing-slicing lint). Sizes match, so `b` has `na` more bytes.
        let (hb, _) = bb.split_at_mut(na);
        fb.read_exact(hb).with_context(|| format!("read {:?}", b))?;
        let (ha, _) = ba.split_at(na);
        if ha != hb {
            return Ok(false);
        }
    }
}

/// If `dir` contains exactly one entry and it is a directory, return its path —
/// marking `dir` as a single-child chain link (a shared path prefix) rather than
/// a content root.
#[cfg(unix)]
fn single_child_dir(dir: &Path) -> anyhow::Result<Option<PathBuf>> {
    let mut it = std::fs::read_dir(dir).with_context(|| format!("read staged dir {:?}", dir))?;
    let Some(first) = it.next() else {
        return Ok(None); // empty dir → treat as content root (symlink it)
    };
    let first = first.with_context(|| format!("read entry under {:?}", dir))?;
    if it.next().is_some() {
        return Ok(None); // more than one entry → branch point
    }
    if std::fs::metadata(first.path())
        .map(|m| m.is_dir())
        .unwrap_or(false)
    {
        Ok(Some(first.path()))
    } else {
        Ok(None) // single child is a file → content root
    }
}

#[cfg(not(unix))]
fn link_symlinked(
    _entry: &Path,
    _link_root: &Path,
    _list: Option<&mut ListFile>,
) -> anyhow::Result<()> {
    anyhow::bail!("read-only input staging is only supported on unix")
}

/// Unpack `content` into a fresh `entry` and strip write permissions from the
/// whole tree. Any partial leftover from a crashed prior attempt is removed
/// first — `.ready` is absent here (checked under the lock), so whatever sits
/// at `entry` is untrustworthy.
///
/// Synchronous and byte-moving: reached from [`stage_and_link`] only through
/// `hcore::blocking::run`.
fn materialize(content: &dyn Content, entry: &Path, stop: &dyn Fn() -> bool) -> anyhow::Result<()> {
    match hcore::fsutil::remove_dir_all(entry) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("clear partial stage entry {:?}", entry));
        }
    }
    std::fs::create_dir_all(entry).with_context(|| format!("create stage entry {:?}", entry))?;
    unpack::unpack_with_stop(content, entry, None, None, stop)
        .with_context(|| format!("unpack into stage entry {:?}", entry))?;
    // Publish read-only (Go-module-cache style) so no consumer can corrupt the
    // shared copy. `make_readonly_tree` lives next to its inverse
    // `make_readwrite_tree` (used by GC teardown) in `hcore::fsutil`.
    hcore::fsutil::make_readonly_tree(entry)
        .with_context(|| format!("mark stage entry read-only {:?}", entry))?;
    Ok(())
}

/// One held stage entry as [`link_tree`] reads it: the tree, where its cached
/// file list lives, and the identity that list must carry to be trusted.
struct StagedFiles<'a> {
    entry: &'a Path,
    list: PathBuf,
    ident: Option<EntryIdent>,
}

/// The kind of one node in a staged tree, as the per-file layout needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeKind {
    Dir,
    File,
    Symlink,
}

impl NodeKind {
    fn tag(self) -> u8 {
        match self {
            Self::Dir => b'd',
            Self::File => b'f',
            Self::Symlink => b'l',
        }
    }

    fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            b'd' => Some(Self::Dir),
            b'f' => Some(Self::File),
            b'l' => Some(Self::Symlink),
            _ => None,
        }
    }
}

/// The sidecar caching an entry's file list: `<group>/<hash>.files`, next to
/// its `.ready` and `.lock`.
///
/// A per-file input (exec `tools`) relinks the whole entry into every sandbox,
/// and walking the read-only tree to learn its shape — an `opendir`, a
/// `getdirentries` and a `close` per directory — cost as much as the links
/// themselves. The tree is immutable once `.ready` is written, so the first
/// per-file consumer records it and later ones read one file instead.
///
/// Compatible in both directions with entries that have none: a binary that
/// predates the sidecar never reads it (and a `clear_stage` from one leaves it
/// behind, which the identity check then rejects), and an entry without one is
/// walked and gets one.
fn files_list_path(group_dir: &Path, hashout: &str) -> PathBuf {
    group_dir.join(format!("{hashout}.files"))
}

/// First line of a cached file list; the version is bumped if the record
/// format ever changes, and a list with any other header is walked over.
const FILES_LIST_MAGIC: &str = "heph-stage-files v1";

/// Serialize `nodes` for `ident`: a header line naming the entry directory's
/// identity, then one `<tag><relative path>\0` record per node in walk order
/// (parents before children). NUL is the one byte a path cannot hold.
#[cfg(unix)]
fn encode_files_list(ident: EntryIdent, nodes: &[(NodeKind, PathBuf)]) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut out = format!(
        "{FILES_LIST_MAGIC} {} {} {} {}\n",
        ident.dev, ident.ino, ident.ctime, ident.ctime_nsec
    )
    .into_bytes();
    for (kind, rel) in nodes {
        out.push(kind.tag());
        out.extend_from_slice(rel.as_os_str().as_bytes());
        out.push(0);
    }
    out
}

/// Parse a cached file list, or `None` when it is not one for `ident` — a
/// different header or version, another materialization's identity, or a
/// malformed record. `None` only ever means "walk the tree instead".
#[cfg(unix)]
fn decode_files_list(bytes: &[u8], ident: EntryIdent) -> Option<Vec<(NodeKind, PathBuf)>> {
    use std::os::unix::ffi::OsStrExt as _;
    let nl = bytes.iter().position(|&b| b == b'\n')?;
    let (header, rest) = bytes.split_at(nl);
    let expected = format!(
        "{FILES_LIST_MAGIC} {} {} {} {}",
        ident.dev, ident.ino, ident.ctime, ident.ctime_nsec
    );
    if header != expected.as_bytes() {
        return None;
    }
    let body = rest.get(1..)?;
    if body.is_empty() {
        return Some(Vec::new());
    }
    // Every record ends in NUL, so a well-formed body does too; a list cut
    // short anywhere fails here or in the record check below.
    let body = body.strip_suffix(&[0])?;
    body.split(|&b| b == 0)
        .map(|rec| {
            let (&tag, path) = rec.split_first()?;
            let kind = NodeKind::from_tag(tag)?;
            let rel = Path::new(std::ffi::OsStr::from_bytes(path));
            // Only a plain relative path below the entry: anything that could
            // name a place outside it is not a list this code wrote.
            let plain = !path.is_empty()
                && rel
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)));
            plain.then(|| (kind, rel.to_path_buf()))
        })
        .collect()
}

/// Walk `entry` (parents before children, symlinks not followed) into the
/// per-file layout's node list.
#[cfg(unix)]
fn walk_staged(entry: &Path) -> anyhow::Result<Vec<(NodeKind, PathBuf)>> {
    let mut nodes = Vec::new();
    for ent in walkdir::WalkDir::new(entry) {
        let ent = ent.with_context(|| format!("walk staged tree {:?}", entry))?;
        let rel = match ent.path().strip_prefix(entry) {
            Ok(r) if r.as_os_str().is_empty() => continue, // the root itself
            Ok(r) => r.to_path_buf(),
            Err(e) => return Err(e).with_context(|| format!("strip {:?}", ent.path())),
        };
        let ft = ent.file_type();
        let kind = if ft.is_dir() {
            NodeKind::Dir
        } else if ft.is_symlink() {
            NodeKind::Symlink
        } else {
            NodeKind::File
        };
        nodes.push((kind, rel));
    }
    Ok(nodes)
}

/// The held entry's nodes: from its cached file list when that list belongs to
/// this materialization, else by walking the tree — then cached for the next
/// consumer.
///
/// The write is best-effort and atomic (a unique temp, then `rename`), so a
/// reader sees a whole list or none, and two consumers writing at once write
/// the same bytes. It happens under the shared hold, which keeps `clear_stage`
/// (exclusive) from removing the entry meanwhile.
#[cfg(unix)]
fn staged_nodes(files: &StagedFiles<'_>) -> anyhow::Result<Vec<(NodeKind, PathBuf)>> {
    let Some(ident) = files.ident else {
        return walk_staged(files.entry);
    };
    match std::fs::read(&files.list) {
        Ok(bytes) => {
            if let Some(nodes) = decode_files_list(&bytes, ident) {
                return Ok(nodes);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            tracing::debug!(error = %e, path = %files.list.display(), "read cached stage file list");
        }
    }
    let nodes = walk_staged(files.entry)?;
    if let Err(e) = write_files_list(&files.list, &encode_files_list(ident, &nodes)) {
        tracing::debug!(error = %format!("{e:#}"), path = %files.list.display(), "cache stage file list");
    }
    Ok(nodes)
}

/// Write `bytes` to `path` through a temp file unique to this process and call.
#[cfg(unix)]
fn write_files_list(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp-{}-{seq}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes).with_context(|| format!("write {:?}", tmp))?;
    std::fs::rename(&tmp, path).with_context(|| {
        // Best-effort: the temp is ours alone, nothing else will remove it.
        drop(std::fs::remove_file(&tmp));
        format!("rename {:?} -> {:?}", tmp, path)
    })
}

/// Replicate the directory structure of the held entry inside `link_root`,
/// placing every staged file with [`share_file`] (a hardlink, or an APFS clone
/// on macOS) so the consumer sees a plain regular file with the staged bytes
/// and read-only mode — no symlink resolution. Staged symlinks are recreated as
/// symlinks — a hardlink to a symlink has inconsistent cross-platform
/// semantics. Directories are created as real dirs so multiple inputs can merge
/// into a shared `link_root`. The stage and the sandbox both live under
/// `<home>`, i.e. one filesystem, so a link never hits `EXDEV`. Parents come
/// before children (walk order, and the cached list keeps it) so each link's
/// parent dir already exists. The list file gets every placed path in that
/// order, in one append.
#[cfg(unix)]
fn link_tree(
    files: &StagedFiles<'_>,
    link_root: &Path,
    list: Option<&mut ListFile>,
    filters: &[String],
) -> anyhow::Result<()> {
    use std::io::Write as _;

    std::fs::create_dir_all(link_root)
        .with_context(|| format!("create link root {:?}", link_root))?;

    let nodes = staged_nodes(files)?;
    // Compiled once, outside the loop.
    let filters = hcore::hartifactcontent::PathFilter::new(filters);
    let mut listed: Vec<u8> = Vec::new();

    for (kind, rel) in &nodes {
        let dst = link_root.join(rel);
        if *kind == NodeKind::Dir {
            real_dir(&dst)?;
            continue;
        }
        if !filters.matches(rel) {
            continue;
        }
        let staged = files.entry.join(rel);
        // A prior input may have linked the same relative path into a shared
        // root; the staged bytes are identical, so replace it.
        link_one(&staged, &dst, *kind == NodeKind::Symlink)
            .with_context(|| format!("link {:?} -> {:?}", dst, staged))?;
        writeln!(listed, "{}", dst.display()).with_context(|| "append to stage list buffer")?;
    }

    // Appended (so created) even when nothing was placed; see `ListFile::append`.
    if let Some(list) = list {
        list.append(&listed)?;
    }
    Ok(())
}

/// Make `dst` a real directory of the sandbox, for [`link_tree`] to link files
/// into.
///
/// An earlier input may have symlinked `dst` whole into its own stage entry
/// (a tool's `support_files` tree is linked as one subtree, see
/// [`place_entry`]). Linking a file through that symlink would create — or,
/// replacing an existing one, unlink — an entry inside the read-only stage
/// that every other sandbox shares. So the symlink is split instead, the way
/// `place_entry` splits one: replaced by a real directory holding a link to
/// each of its entries. `link_tree` visits parents first, so the outermost
/// symlink is the one split, and a nested one is split when its own turn
/// comes.
#[cfg(unix)]
fn real_dir(dst: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(dst) {
        Ok(md) if md.file_type().is_symlink() => {
            let existing = std::fs::read_link(dst)
                .with_context(|| format!("readlink existing symlink {:?}", dst))?;
            if !std::fs::metadata(&existing).is_ok_and(|m| m.is_dir()) {
                anyhow::bail!(
                    "staged input needs a directory at {:?}, where an earlier input placed \
                     a symlink to {:?}, which is not one",
                    dst,
                    existing,
                );
            }
            std::fs::remove_file(dst)
                .with_context(|| format!("remove symlink before splitting {:?}", dst))?;
            std::fs::create_dir(dst)
                .with_context(|| format!("create real dir over split symlink {:?}", dst))?;
            merge_dir(&existing, dst, &mut None)
        }
        Ok(md) if md.is_dir() => Ok(()),
        Ok(md) => anyhow::bail!(
            "staged input needs a directory at {:?}, where an earlier input placed a {:?}",
            dst,
            md.file_type(),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dst).with_context(|| format!("create linked dir {:?}", dst))
        }
        Err(e) => Err(e).with_context(|| format!("stat linked dir {:?}", dst)),
    }
}

/// Materialize one staged entry at `dst`: a regular file through
/// [`share_file`], or a symlink recreated (copying its target). Replaces any
/// existing entry at `dst` so inputs sharing a `link_root` can overwrite each
/// other's identical bytes.
#[cfg(unix)]
fn link_one(staged: &Path, dst: &Path, is_symlink: bool) -> anyhow::Result<()> {
    let attempt = || -> std::io::Result<()> {
        if is_symlink {
            let target = std::fs::read_link(staged)?;
            std::os::unix::fs::symlink(target, dst)
        } else {
            share_file(staged, dst)
        }
    };
    match attempt() {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(dst).with_context(|| format!("remove stale link {:?}", dst))?;
            attempt().with_context(|| format!("relink {:?} -> {:?}", dst, staged))
        }
        Err(e) => Err(e).with_context(|| format!("link {:?} -> {:?}", dst, staged)),
    }
}

/// Put a regular file with `staged`'s bytes and mode at `dst` without copying
/// data: a hardlink, or on macOS an APFS clone.
///
/// Why macOS clones: an APFS hardlink costs ~0.25 ms (it rewrites the inode
/// into a sibling-linked one and updates its link count), and every sandbox
/// links the *same* staged inodes, so concurrent runs serialize on them — 16
/// parallel invocations linking one 100-file tool spent ~3.5 ms per link, and
/// unlinking them at teardown was ~5x a plain file. `clonefile(2)` makes a new
/// inode sharing the data blocks copy-on-write: ~0.08 ms, with nothing shared
/// to contend on. The sandbox sees the same thing either way — a regular file
/// with the staged bytes, mode and mtime at the same path — and a clone is
/// also immune to a target that `chmod`s its input writable and edits it,
/// which through a hardlink would edit the stage entry. A filesystem without
/// clones (`ENOTSUP`, e.g. HFS+) falls back to the hardlink.
///
/// Linux keeps the hardlink: `link(2)` there is a cheap directory-entry insert,
/// and `FICLONE` exists only on btrfs/XFS.
#[cfg(target_os = "macos")]
fn share_file(staged: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let to_c = |p: &Path| {
        std::ffi::CString::new(p.as_os_str().as_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
    };
    let (src_c, dst_c) = (to_c(staged)?, to_c(dst)?);
    // SAFETY: both pointers are NUL-terminated strings owned by `src_c` and
    // `dst_c`, which outlive the call; `clonefile` only reads them.
    if unsafe { libc::clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) } == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ENOTSUP | libc::EXDEV) => std::fs::hard_link(staged, dst),
        _ => Err(err),
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn share_file(staged: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::hard_link(staged, dst)
}

#[cfg(not(unix))]
fn link_tree(
    _files: &StagedFiles<'_>,
    _link_root: &Path,
    _list: Option<&mut ListFile>,
    _filters: &[String],
) -> anyhow::Result<()> {
    anyhow::bail!("read-only input staging is only supported on unix")
}

/// Whether `annotations` opt this input into read-only staging.
pub fn is_read_only(annotations: &std::collections::BTreeMap<String, String>) -> bool {
    annotations
        .get(READ_ONLY_ANNOTATION)
        .is_some_and(|v| v == "true")
}

/// Whether `annotations` force per-file staging (see [`STAGE_PER_FILE_ANNOTATION`]).
pub fn is_per_file(annotations: &std::collections::BTreeMap<String, String>) -> bool {
    annotations
        .get(STAGE_PER_FILE_ANNOTATION)
        .is_some_and(|v| v == "true")
}

/// Whether `target`, read from a staging link at `rel` under its link root,
/// points into the stage entry of the artifact whose hashout is `hashout`.
///
/// A staging link at `<link_root>/<rel>` always points at
/// `<stage>/<group>/<hashout>/<rel>`: `place_entry` links each `dst` to the
/// matching `src` under the entry, and an exploded link's children keep that
/// shape. So in a directory two inputs share after an explode, each link names
/// the input it belongs to. Staging links are absolute; an artifact's own links
/// never are. An empty `hashout` matches nothing: such an input was unpacked,
/// not staged.
///
/// The stage group is not checked, only the hashout. That is sound because a
/// hashout covers the artifact's paths as well as its bytes (a tar content
/// hash, `fs_entry_hashout`): a link of another group with the same hashout
/// and the same `rel` points at the identical file at the identical path. A
/// producer whose hashout covers bytes alone would break that.
pub fn is_staged_from(target: &Path, hashout: &str, rel: &Path) -> bool {
    if hashout.is_empty() || !target.is_absolute() {
        return false;
    }
    let mut entry = target;
    for _ in rel.components() {
        match entry.parent() {
            Some(p) => entry = p,
            None => return false,
        }
    }
    entry.file_name() == Some(std::ffi::OsStr::new(hashout)) && entry.join(rel) == target
}

/// Path component helper exposed for callers that want to predict where a key
/// lands (tests, diagnostics).
pub fn stage_group_for(stage_root: &Path, key_prefix: &str) -> PathBuf {
    stage_root.join(sanitize_component(key_prefix))
}

/// Delete every staged entry under `stage_root`. Stage entries are a pure cache
/// — a future consumer re-materializes whatever it needs — so GC just clears
/// them all. Each `<group>/<hash>` entry is removed under its advisory lock so
/// an in-flight materialization is never deleted mid-write; a contended entry
/// is left for the next sweep. Best-effort: per-entry failures are logged and
/// skipped. Returns `(entries_removed, bytes_freed)`.
pub fn clear_stage(stage_root: &Path) -> (usize, u64) {
    let groups = match std::fs::read_dir(stage_root) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (0, 0),
        Err(e) => {
            tracing::warn!(error = %e, path = %stage_root.display(), "clear_stage: read stage root");
            return (0, 0);
        }
    };
    let mut removed = 0usize;
    let mut bytes = 0u64;
    for group in groups.flatten() {
        if !group.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let gpath = group.path();
        let entries = match std::fs::read_dir(&gpath) {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(error = %e, path = %gpath.display(), "clear_stage: read group");
                continue;
            }
        };
        for ent in entries.flatten() {
            // Only the `<hash>` dirs are entries; the `.ready`/`.lock` sidecars
            // are reclaimed alongside their dir.
            if !ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let hash = ent.file_name().to_string_lossy().into_owned();
            // Non-blocking: a held lock means a materializer is mid-write, or a
            // run is linked to the entry (`stage_and_link`'s shared hold) — skip
            // and let the next sweep reclaim it.
            let lock = FLock::new(gpath.join(format!("{hash}.lock")));
            let _guard = match lock.try_lock() {
                Ok(Some(g)) => g,
                Ok(None) => continue,
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), %hash, "clear_stage: lock entry");
                    continue;
                }
            };
            let entry_dir = ent.path();
            let freed = dir_size(&entry_dir);
            // The readiness witness goes *first*: a clear interrupted anywhere
            // after this leaves an entry that is not ready — redone by the next
            // consumer — never a `.ready` over a half-deleted tree, which the
            // next one would trust. The `.lock` is removed when the guard
            // releases (write-unlock deletes its lock file).
            let ready = gpath.join(format!("{hash}.ready"));
            match std::fs::remove_file(&ready) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(error = %e, path = %ready.display(), "clear_stage: remove ready");
                    continue;
                }
            }
            // The cached file list describes this materialization only. Left
            // behind it would be harmless (its identity no longer matches the
            // next one), just litter.
            let files = files_list_path(&gpath, &hash);
            if let Err(e) = std::fs::remove_file(&files)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(error = %e, path = %files.display(), "clear_stage: remove file list");
            }
            #[cfg(all(test, unix))]
            tests::clear_stage_step(&entry_dir);
            if let Err(e) = hcore::fsutil::remove_dir_all(&entry_dir) {
                tracing::warn!(error = %e, path = %entry_dir.display(), "clear_stage: remove entry");
                continue;
            }
            removed += 1;
            bytes = bytes.saturating_add(freed);
        }
    }
    (removed, bytes)
}

/// Best-effort recursive byte size of `dir` (regular files only), for GC byte
/// accounting. Errors are swallowed — a miscount never blocks a reclaim.
fn dir_size(dir: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return total;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            total = total.saturating_add(dir_size(&entry.path()));
        } else if ft.is_file()
            && let Ok(md) = entry.metadata()
        {
            total = total.saturating_add(md.len());
        }
    }
    total
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use hcore::hartifactcontent::WalkEntry;
    use hcore::hartifactcontent::tar::{TarPacker, TarWalker};
    use hcore::hasync::StdCancellationToken;
    use std::io::{Cursor, Read};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    /// Content backed by tar bytes with a caller-supplied hashout.
    struct TarBytes {
        bytes: Vec<u8>,
        hash: String,
    }

    impl Content for TarBytes {
        fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
            Ok(Box::new(Cursor::new(self.bytes.clone())))
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            Ok(Box::new(TarWalker::new(Cursor::new(self.bytes.clone()))?))
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok(self.hash.clone())
        }
    }

    /// Tar content with the given hashout: `(path, body, executable)` per file.
    pub(crate) fn content(hash: &str, files: &[(&str, &str, bool)]) -> Arc<dyn Content> {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let mut packer = TarPacker::new();
        for (rel, body, x) in files {
            if *x {
                packer.create_raw(body.as_bytes().to_vec(), *rel, true);
            } else {
                let abs = dir.path().join(rel);
                if let Some(p) = abs.parent() {
                    std::fs::create_dir_all(p).expect("mkdir");
                }
                std::fs::write(&abs, body).expect("write");
                packer.create_file(
                    abs.to_str().expect("utf8 path").to_string(),
                    (*rel).to_string(),
                );
            }
        }
        let mut bytes = Vec::new();
        packer.pack(&mut bytes).expect("pack");
        Arc::new(TarBytes {
            bytes,
            hash: hash.to_string(),
        })
    }

    fn ct() -> StdCancellationToken {
        StdCancellationToken::new()
    }

    /// A consumer that saw no `.ready` and then waits for the entry's lock
    /// stops waiting once the entry is published, though a holder keeps its
    /// shared hold: the hold may be a credential's kept sandbox, held until the
    /// engine exits (D29).
    #[tokio::test]
    async fn a_lock_waiter_takes_an_entry_published_and_held_meanwhile() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let c = content("cafe", &[("pkg/tool", "x", true)]);
        let hold = stage_and_link(
            &c,
            &stage,
            "//pkg:t",
            &tmp.path().join("a"),
            None,
            &[],
            true,
            &ct(),
        )
        .await
        .expect("stage")
        .expect("hold");
        let group = stage_group_for(&stage, "//pkg:t");
        let got = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            lock_unless_ready(
                &FLock::new(group.join("cafe.lock")),
                &group.join("cafe.lock"),
                &group.join("cafe.ready"),
                &ct(),
            ),
        )
        .await
        .expect("does not wait on the hold")
        .expect("lock");
        assert!(got.is_none(), "published: no exclusive lock to take");
        drop(hold);
    }

    /// A waiter in this process wakes when the materializer releases the
    /// lock, not at its next poll: with the poll an hour long it still takes
    /// the published entry at once.
    #[tokio::test]
    async fn an_in_process_lock_waiter_wakes_on_the_release_not_the_poll() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let lock_path = tmp.path().join("e.lock");
        let ready = tmp.path().join("e.ready");
        let held = FLock::new(&lock_path)
            .try_lock()
            .expect("lock")
            .expect("free");
        let materializer = ReleaseNotifying {
            guard: Some(held),
            lock_path: lock_path.clone(),
        };
        let waiter = tokio::spawn({
            let (lock_path, ready) = (lock_path.clone(), ready.clone());
            async move {
                lock_unless_ready_polling(
                    &FLock::new(&lock_path),
                    &lock_path,
                    &ready,
                    &ct(),
                    std::time::Duration::from_secs(3600),
                    std::time::Duration::from_secs(3600),
                )
                .await
                .map(|g| g.is_some())
            }
        });
        // Let the waiter find the lock held and park on its hour-long poll.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "the lock is held: the waiter waits");
        drop(materializer);
        let took_lock = tokio::time::timeout(std::time::Duration::from_secs(10), waiter)
            .await
            .expect("the waiter slept through the release")
            .expect("join")
            .expect("wait");
        // Released with no `.ready`, as a failed materialization is: the
        // waiter takes the lock to try again. (`ensure_materialized`
        // re-checks `.ready` under it either way.)
        assert!(took_lock, "the released lock was free to take");
    }

    #[tokio::test]
    async fn stages_once_and_links_into_two_sandboxes() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link_a = tmp.path().join("a");
        let link_b = tmp.path().join("b");
        let c = content("deadbeef", &[("pkg/lib.txt", "hello", false)]);

        stage_and_link(&c, &stage, "//pkg:lib", &link_a, None, &[], false, &ct())
            .await
            .expect("stage a");

        // The staged file's inode after the first materialization.
        let staged = stage.join("__pkg_lib").join("deadbeef").join("pkg/lib.txt");
        let ino1 = std::fs::metadata(&staged).expect("stat staged").ino();

        stage_and_link(&c, &stage, "//pkg:lib", &link_b, None, &[], false, &ct())
            .await
            .expect("stage b");

        // Second consumer reused the same stage entry (no re-materialize).
        let ino2 = std::fs::metadata(&staged).expect("stat staged").ino();
        assert_eq!(ino1, ino2, "stage entry must be materialized exactly once");

        // Both sandboxes see a plain file hardlinked to the shared staged
        // inode (same ino, not a symlink, content readable).
        for link in [&link_a, &link_b] {
            let p = link.join("pkg/lib.txt");
            let md = std::fs::symlink_metadata(&p).expect("lstat link");
            assert!(md.file_type().is_file(), "{:?} must be a regular file", p);
            assert!(
                !md.file_type().is_symlink(),
                "{:?} must not be a symlink",
                p
            );
            assert_eq!(md.ino(), ino1, "{:?} must hardlink the staged inode", p);
            assert_eq!(std::fs::read_to_string(&p).expect("read"), "hello");
        }
    }

    #[tokio::test]
    async fn sandbox_removal_succeeds_over_readonly_hardlinks() {
        // Regression: a sandbox holds hardlinks to read-only staged files.
        // Removing the sandbox must succeed (unlink needs write on the sandbox
        // dir, not on the read-only inode) and must NOT destroy the staged copy
        // (its inode survives via the remaining stage-side link).
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let sandbox = tmp.path().join("sandbox/ws");
        let c = content("rm1", &[("d/f.txt", "x", true)]); // +x → 0o555 staged

        stage_and_link(&c, &stage, "k", &sandbox, None, &[], false, &ct())
            .await
            .expect("stage");

        let staged = stage.join("k").join("rm1").join("d/f.txt");
        assert!(sandbox.join("d/f.txt").exists());

        // The OS sandbox cleaner uses exactly this call.
        hcore::fsutil::remove_dir_all(&sandbox).expect("sandbox removal must succeed");

        assert!(!sandbox.exists(), "sandbox gone");
        assert!(staged.exists(), "staged copy survives the sandbox teardown");
    }

    #[tokio::test]
    async fn staged_tree_is_read_only() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let c = content("cafe", &[("d/f.txt", "x", false)]);

        stage_and_link(&c, &stage, "k", &link, None, &[], false, &ct())
            .await
            .expect("stage");

        let entry = stage.join("k").join("cafe");
        let file_mode = std::fs::metadata(entry.join("d/f.txt"))
            .expect("stat file")
            .permissions()
            .mode();
        assert_eq!(file_mode & 0o222, 0, "staged file must have no write bits");
        let dir_mode = std::fs::metadata(entry.join("d"))
            .expect("stat dir")
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o222, 0, "staged dir must have no write bits");
    }

    #[tokio::test]
    async fn executable_stays_runnable_through_link() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let c = content("e0", &[("run.sh", "#!/bin/sh\necho ok\n", true)]);

        stage_and_link(&c, &stage, "tool", &link, None, &[], false, &ct())
            .await
            .expect("stage");

        let script = link.join("run.sh");
        let out = std::process::Command::new(&script)
            .output()
            .expect("exec linked script");
        assert!(out.status.success(), "script failed: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
    }

    #[tokio::test]
    async fn staged_symlink_is_recreated_as_symlink() {
        use std::os::unix::fs::symlink;
        // Filtered inputs take the per-file hardlink path (`link_tree`), which
        // recreates a staged symlink as a symlink preserving its target. (The
        // unfiltered path instead symlinks whole subtrees — see
        // `unfiltered_input_is_directory_symlinked`.)
        let src = hcore::fsutil::tempdir().expect("src");
        std::fs::write(src.path().join("target.txt"), b"hi").expect("write");
        symlink("target.txt", src.path().join("link.txt")).expect("symlink");
        let mut packer = TarPacker::new();
        packer.create_file(
            src.path().join("target.txt").to_str().unwrap().to_string(),
            "target.txt".to_string(),
        );
        packer.create_file(
            src.path().join("link.txt").to_str().unwrap().to_string(),
            "link.txt".to_string(),
        );
        let mut bytes = Vec::new();
        packer.pack(&mut bytes).expect("pack");
        let c: Arc<dyn Content> = Arc::new(TarBytes {
            bytes,
            hash: "sym1".to_string(),
        });

        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let keep = ["target.txt".to_string(), "link.txt".to_string()];
        stage_and_link(&c, &stage, "k", &link, None, &keep, false, &ct())
            .await
            .expect("stage");

        let l = link.join("link.txt");
        let md = std::fs::symlink_metadata(&l).expect("lstat");
        assert!(
            md.file_type().is_symlink(),
            "staged symlink must stay a symlink"
        );
        assert_eq!(
            std::fs::read_link(&l).expect("readlink"),
            Path::new("target.txt")
        );
        assert_eq!(std::fs::read_to_string(&l).expect("read"), "hi");
    }

    #[tokio::test]
    async fn filters_restrict_linked_files() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let c = content("f1", &[("a.txt", "a", false), ("b.txt", "b", false)]);

        let keep = ["a.txt".to_string()];
        stage_and_link(&c, &stage, "k", &link, None, &keep, false, &ct())
            .await
            .expect("stage");

        assert!(link.join("a.txt").exists(), "kept file must be linked");
        assert!(
            !link.join("b.txt").try_exists().unwrap(),
            "filtered file must not be linked"
        );
        // Both files still materialized in the (unfiltered) shared stage.
        let entry = stage.join("k").join("f1");
        assert!(entry.join("a.txt").exists());
        assert!(entry.join("b.txt").exists());
    }

    #[tokio::test]
    async fn unfiltered_input_is_directory_symlinked() {
        // An unfiltered read-only tree is exposed by symlinking its top-level
        // subtree (O(depth)) rather than hardlinking every file. The Go SDK is
        // the real-world case: ~11k files behind one symlink.
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let c = content(
            "tree1",
            &[
                ("goroot/bin/go", "bin", true),
                ("goroot/src/fmt/x.go", "src", false),
            ],
        );

        stage_and_link(&c, &stage, "k", &link, None, &[], false, &ct())
            .await
            .expect("stage");

        // The single top-level entry is a symlink into the stage — not 11k
        // hardlinks — so the whole subtree is reachable through it.
        let top = link.join("goroot");
        let md = std::fs::symlink_metadata(&top).expect("lstat top");
        assert!(
            md.file_type().is_symlink(),
            "unfiltered tree must be exposed as a directory symlink"
        );
        assert_eq!(
            std::fs::read_to_string(link.join("goroot/src/fmt/x.go"))
                .expect("read through symlink"),
            "src"
        );

        // Sandbox teardown is O(1) and unaffected by the read-only (0o555)
        // staged tree: removing the sandbox just unlinks the symlink, leaving
        // the shared stage intact.
        std::fs::remove_dir_all(&link).expect("sandbox teardown over symlink");
        assert!(!link.exists());
        assert!(
            stage.join("k").join("tree1").join("goroot/bin/go").exists(),
            "staged copy survives teardown"
        );
    }

    /// A per-file input's sandbox file is a regular file carrying the staged
    /// bytes and mode however it was placed (hardlink on Linux, APFS clone on
    /// macOS), and relinking over a present one — a second input sharing the
    /// root — replaces it. On macOS the clone is its own inode, so a target
    /// that makes its input writable and edits it cannot reach the stage.
    #[tokio::test]
    async fn per_file_input_is_a_regular_file_with_the_staged_bytes_and_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let c = content("tool1", &[("tools/bin/node", "NODE", true)]);

        for _ in 0..2 {
            stage_and_link(&c, &stage, "nodejs24", &link, None, &[], true, &ct())
                .await
                .expect("per-file stage");
        }

        let placed = link.join("tools/bin/node");
        let staged = stage.join("nodejs24/tool1/tools/bin/node");
        let md = std::fs::symlink_metadata(&placed).expect("lstat placed");
        assert!(md.file_type().is_file(), "placed must be a regular file");
        assert_eq!(std::fs::read_to_string(&placed).expect("read"), "NODE");
        let staged_md = std::fs::metadata(&staged).expect("stat staged");
        assert_eq!(
            md.permissions().mode() & 0o7777,
            staged_md.permissions().mode() & 0o7777,
            "placed file keeps the staged (read-only, executable) mode"
        );

        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::MetadataExt as _;
            assert_ne!(
                md.ino(),
                staged_md.ino(),
                "macOS places a clone, not a link"
            );
            std::fs::set_permissions(&placed, std::fs::Permissions::from_mode(0o755))
                .expect("chmod placed");
            std::fs::write(&placed, "EDITED").expect("edit placed");
            assert_eq!(
                std::fs::read_to_string(&staged).expect("read staged"),
                "NODE",
                "editing the sandbox file must not reach the stage entry"
            );
        }
    }

    /// Stage a two-file tool per-file into `ws` and return the files list path
    /// for it, so a test can inspect or tamper with the cached list between
    /// consumers.
    async fn stage_two_file_tool(tmp: &Path, ws: &str) -> (PathBuf, PathBuf, PathBuf) {
        let stage = tmp.join("stage");
        let link = tmp.join(ws);
        let list = tmp.join(format!("{ws}.list"));
        let c = content(
            "tool1",
            &[
                ("tools/bin/node", "NODE", true),
                ("tools/bin/npm", "NPM", true),
            ],
        );
        let mut lf = ListFile::new(list.clone());
        stage_and_link(
            &c,
            &stage,
            "nodejs24",
            &link,
            Some(&mut lf),
            &[],
            true,
            &ct(),
        )
        .await
        .expect("per-file stage");
        (stage.join("nodejs24/tool1.files"), link, list)
    }

    fn listed(list: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_to_string(list)
            .expect("read list")
            .lines()
            .map(str::to_owned)
            .collect();
        v.sort();
        v
    }

    /// The first per-file consumer caches the entry's file list; later ones
    /// read it instead of walking the tree. Proven by editing the cached list
    /// (keeping its header): the next consumer places exactly what it names.
    #[tokio::test]
    async fn per_file_consumers_reuse_the_cached_file_list() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let (files, link1, list1) = stage_two_file_tool(tmp.path(), "ws1").await;
        assert_eq!(
            listed(&list1),
            vec![
                link1.join("tools/bin/node").display().to_string(),
                link1.join("tools/bin/npm").display().to_string(),
            ]
        );
        let cached = std::fs::read(&files).expect("first consumer caches the list");

        // Drop the `npm` record, keep everything else byte for byte.
        let npm_rec: &[u8] = b"ftools/bin/npm\0";
        let at = cached
            .windows(npm_rec.len())
            .position(|w| w == npm_rec)
            .expect("npm record in the cached list");
        let mut edited = cached.clone();
        edited.drain(at..at + npm_rec.len());
        std::fs::write(&files, &edited).expect("edit cached list");

        let (_, link2, list2) = stage_two_file_tool(tmp.path(), "ws2").await;
        assert_eq!(
            listed(&list2),
            vec![link2.join("tools/bin/node").display().to_string()],
            "the second consumer must take its files from the cached list"
        );
        assert!(!link2.join("tools/bin/npm").exists());
    }

    /// A cached list that is not this materialization's — another identity in
    /// its header (an entry cleared and re-made), another version, or bytes
    /// that do not parse — is walked over and replaced, never trusted.
    #[tokio::test]
    async fn an_unusable_cached_file_list_is_walked_over_and_replaced() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let (files, _, _) = stage_two_file_tool(tmp.path(), "ws0").await;
        let good = std::fs::read(&files).expect("cached list");

        let stale_identity = format!("{FILES_LIST_MAGIC} 0 0 0 0\nftools/bin/node\0").into_bytes();
        let other_version = b"heph-stage-files v0 1 2 3 4\nftools/bin/node\0".to_vec();
        let mut truncated = good.clone();
        truncated.pop(); // the last record's NUL
        let cases: [(&str, Vec<u8>); 4] = [
            ("stale identity", stale_identity),
            ("other version", other_version),
            ("truncated", truncated),
            ("garbage", b"\xff\xfe not a list".to_vec()),
        ];
        for (i, (what, bytes)) in cases.into_iter().enumerate() {
            std::fs::write(&files, &bytes).expect("plant list");
            let (_, link, list) = stage_two_file_tool(tmp.path(), &format!("ws{}", i + 1)).await;
            assert_eq!(
                listed(&list),
                vec![
                    link.join("tools/bin/node").display().to_string(),
                    link.join("tools/bin/npm").display().to_string(),
                ],
                "{what}: both files placed from a walk"
            );
            assert_eq!(
                std::fs::read(&files).expect("list rewritten"),
                good,
                "{what}: the list is replaced by a correct one"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn decode_files_list_rejects_what_it_did_not_write() {
        let ident = EntryIdent {
            dev: 1,
            ino: 2,
            ctime: 3,
            ctime_nsec: 4,
        };
        let head = format!("{FILES_LIST_MAGIC} 1 2 3 4\n");
        let ok = |body: &[u8]| {
            let mut b = head.clone().into_bytes();
            b.extend_from_slice(body);
            decode_files_list(&b, ident)
        };
        assert_eq!(ok(b""), Some(Vec::new()), "an empty tree");
        assert_eq!(
            ok(b"dx\0fx/a\0lx/b\0"),
            Some(vec![
                (NodeKind::Dir, PathBuf::from("x")),
                (NodeKind::File, PathBuf::from("x/a")),
                (NodeKind::Symlink, PathBuf::from("x/b")),
            ])
        );
        assert_eq!(
            ok("fx/caf\u{e9} \n\0".as_bytes()),
            Some(vec![(NodeKind::File, PathBuf::from("x/caf\u{e9} \n"))]),
            "non-ASCII and a newline inside a name survive"
        );
        for (what, body) in [
            ("parent component", &b"f../escape\0"[..]),
            ("absolute path", b"f/etc/passwd\0"),
            ("dot component", b"f./a\0"),
            ("empty path", b"f\0"),
            ("empty record", b"fa\0\0"),
            ("unknown tag", b"xa\0"),
            ("no trailing NUL", b"fa"),
        ] {
            assert_eq!(ok(body), None, "{what} must be rejected");
        }
        let near_miss = format!("{FILES_LIST_MAGIC} 1 2 3 40\nfa\0");
        assert_eq!(
            decode_files_list(near_miss.as_bytes(), ident),
            None,
            "an identity that only shares a prefix is another identity"
        );
        assert_eq!(decode_files_list(b"", ident), None, "no header");
    }

    /// Inputs that share a list share one open `ListFile`: every entry's files
    /// land in it in call order, interleaved correctly with another appender of
    /// the same file (the copy path's `unpack`), and a list for another path
    /// replaces it rather than writing there.
    #[tokio::test]
    async fn a_reused_list_file_records_every_input_in_order() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let list = tmp.path().join("input_7.list");
        let other = tmp.path().join("input_8.list");
        let a = content("ha", &[("x/a", "A", true)]);
        let b = content("hb", &[("x/b", "B", true)]);
        let c = content("hc", &[("x/c", "C", true)]);

        let mut slot: Option<ListFile> = None;
        stage_and_link(
            &a,
            &stage,
            "t",
            &link,
            Some(ListFile::reuse(&mut slot, &list)),
            &[],
            true,
            &ct(),
        )
        .await
        .expect("stage a");
        assert!(slot.as_ref().is_some_and(|l| l.file.is_some()), "kept open");
        // Another writer appends between two staged inputs.
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&list)
                .expect("open");
            writeln!(f, "{}", link.join("x/copied").display()).expect("append");
        }
        stage_and_link(
            &b,
            &stage,
            "t",
            &link,
            Some(ListFile::reuse(&mut slot, &list)),
            &[],
            true,
            &ct(),
        )
        .await
        .expect("stage b");
        stage_and_link(
            &c,
            &stage,
            "t",
            &link,
            Some(ListFile::reuse(&mut slot, &other)),
            &[],
            true,
            &ct(),
        )
        .await
        .expect("stage c");
        assert_eq!(slot.as_ref().map(ListFile::path), Some(other.as_path()));

        let lines = |p: &Path| -> Vec<String> {
            std::fs::read_to_string(p)
                .expect("read")
                .lines()
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(
            lines(&list),
            ["x/a", "x/copied", "x/b"]
                .map(|f| link.join(f).display().to_string())
                .to_vec()
        );
        assert_eq!(lines(&other), vec![link.join("x/c").display().to_string()]);
    }

    #[tokio::test]
    async fn clear_stage_removes_the_cached_file_list() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let (files, _, _) = stage_two_file_tool(tmp.path(), "ws").await;
        assert!(files.exists());
        let (removed, _) = clear_stage(&tmp.path().join("stage"));
        assert_eq!(removed, 1);
        assert!(!files.exists(), "the list goes with its entry");
    }

    #[tokio::test]
    async fn per_file_input_lists_each_file_not_the_subtree_root() {
        // `per_file` (exec tools) must hardlink each file and record every file
        // in the list — the consumer flattens tool files into a bin/ dir by
        // basename, so a single subtree-root symlink (the default) is unusable.
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let list = tmp.path().join("tool.list");
        // Unfiltered (empty filters), but per_file = true.
        let c = content(
            "tool1",
            &[
                ("tools/bin/node", "NODE", true),
                ("tools/bin/npm", "NPM", true),
            ],
        );

        let mut lf = ListFile::new(list.clone());
        stage_and_link(
            &c,
            &stage,
            "nodejs24",
            &link,
            Some(&mut lf),
            &[],
            true,
            &ct(),
        )
        .await
        .expect("per-file stage");

        // Each file is a real (hardlinked) file, not a directory symlink.
        for f in ["tools/bin/node", "tools/bin/npm"] {
            let p = link.join(f);
            let md = std::fs::symlink_metadata(&p).expect("lstat");
            assert!(md.file_type().is_file(), "{f} must be a real file");
        }
        // The list enumerates both files (not just `tools/bin`).
        let body = std::fs::read_to_string(&list).unwrap();
        assert!(
            body.contains(link.join("tools/bin/node").to_str().unwrap())
                && body.contains(link.join("tools/bin/npm").to_str().unwrap()),
            "per-file list must enumerate individual files: {body}"
        );
    }

    #[tokio::test]
    async fn symlinking_same_content_twice_is_idempotent() {
        // Several inputs in one sandbox can resolve to the same stage entry
        // (e.g. multiple `gosdk` deps → one SDK). Re-linking the same content
        // into the same root must be a no-op, not a collision error.
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        // `goroot` branches (bin + pkg), so it is the content root and is
        // symlinked whole.
        let c = content(
            "dup1",
            &[("goroot/bin/go", "x", true), ("goroot/pkg/y.a", "y", false)],
        );

        stage_and_link(&c, &stage, "k", &link, None, &[], false, &ct())
            .await
            .expect("first link");
        stage_and_link(&c, &stage, "k", &link, None, &[], false, &ct())
            .await
            .expect("second link must be idempotent");

        assert!(
            std::fs::symlink_metadata(link.join("goroot"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(link.join("goroot/bin/go")).unwrap(),
            "x"
        );
    }

    #[tokio::test]
    async fn single_child_prefix_stays_writable_for_siblings() {
        // Regression: the Go SDK lives at @heph/go/toolchain/<v>/go while a
        // consumer's own package dir is @heph/go/std/fmt. Symlinking the whole
        // @heph would make the consumer's pkg dir fall inside the read-only
        // stage. The single-child chain must stay real dirs so the sibling path
        // is creatable.
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let c = content(
            "sdk",
            &[
                ("a/b/c/go/bin/go", "bin", true),
                ("a/b/c/go/src/fmt/x.go", "src", false),
            ],
        );

        stage_and_link(&c, &stage, "k", &link, None, &[], false, &ct())
            .await
            .expect("stage");

        // The chain a/b/c is real dirs; only …/c/go (branching) is a symlink.
        for chain in ["a", "a/b", "a/b/c"] {
            assert!(
                std::fs::symlink_metadata(link.join(chain))
                    .unwrap()
                    .file_type()
                    .is_dir(),
                "{chain} must stay a real directory"
            );
        }
        assert!(
            std::fs::symlink_metadata(link.join("a/b/c/go"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "the content root must be symlinked"
        );
        // A sibling package dir under the real prefix is creatable (would fail
        // EACCES if the prefix were a read-only symlink).
        std::fs::create_dir_all(link.join("a/b/std/fmt")).expect("sibling pkg dir creatable");
    }

    #[tokio::test]
    async fn symlink_descends_into_colliding_prefix() {
        // When an earlier input already placed a real directory at a shared
        // prefix, the symlink path descends so neither input is shadowed.
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        // Pre-existing content from a notional earlier input.
        std::fs::create_dir_all(link.join("shared")).expect("mkdir");
        std::fs::write(link.join("shared/existing.txt"), b"old").expect("write");

        let c = content("c1", &[("shared/new.txt", "new", false)]);
        stage_and_link(&c, &stage, "k", &link, None, &[], false, &ct())
            .await
            .expect("stage");

        // `shared` stayed a real dir (descended); both files coexist.
        assert!(
            std::fs::symlink_metadata(link.join("shared"))
                .unwrap()
                .file_type()
                .is_dir(),
            "colliding prefix must stay a real directory"
        );
        assert_eq!(
            std::fs::read_to_string(link.join("shared/existing.txt")).unwrap(),
            "old"
        );
        assert_eq!(
            std::fs::read_to_string(link.join("shared/new.txt")).unwrap(),
            "new"
        );
    }

    #[tokio::test]
    async fn two_inputs_sharing_a_symlinked_dir_are_merged() {
        // Regression: two distinct read-only inputs (e.g. two tool output
        // groups of the same `nodejs24` tool) both own a directory at the same
        // sandbox path `tools/heph/bin`, with different content. The first
        // symlinks `tools/heph/bin` whole; the second must explode that symlink
        // into a real dir and merge both subtrees instead of bailing with a
        // collision.
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");

        // `tools/heph` is a single-child chain (real dirs); `tools/heph/bin`
        // is each input's content root.
        let a = content("toolA", &[("tools/heph/bin/node", "node", true)]);
        let b = content("toolB", &[("tools/heph/bin/npm", "npm", true)]);

        stage_and_link(&a, &stage, "nodejs24", &link, None, &[], false, &ct())
            .await
            .expect("first tool group");
        stage_and_link(&b, &stage, "nodejs24", &link, None, &[], false, &ct())
            .await
            .expect("second tool group must merge, not collide");

        // `tools/heph/bin` is now a real directory holding both binaries.
        assert!(
            std::fs::symlink_metadata(link.join("tools/heph/bin"))
                .unwrap()
                .file_type()
                .is_dir(),
            "shared content dir must be exploded into a real directory"
        );
        assert_eq!(
            std::fs::read_to_string(link.join("tools/heph/bin/node")).unwrap(),
            "node"
        );
        assert_eq!(
            std::fs::read_to_string(link.join("tools/heph/bin/npm")).unwrap(),
            "npm"
        );

        // Teardown still works and leaves both stage entries intact.
        std::fs::remove_dir_all(&link).expect("teardown");
        assert!(stage.join("nodejs24/toolA/tools/heph/bin/node").exists());
        assert!(stage.join("nodejs24/toolB/tools/heph/bin/npm").exists());
    }

    /// Exploding an earlier input's symlink re-links its entries without
    /// listing them in the later input's list: each list names only what its
    /// own input placed.
    #[tokio::test]
    async fn exploding_a_symlink_lists_only_the_later_inputs_files() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let a = content(
            "toolA",
            &[("lib/a.txt", "a", false), ("lib/sub/x.txt", "x", false)],
        );
        let b = content("toolB", &[("lib/b.txt", "b", false)]);
        let (list_a, list_b) = (tmp.path().join("a.list"), tmp.path().join("b.list"));

        let mut la = ListFile::new(list_a.clone());
        stage_and_link(&a, &stage, "k", &link, Some(&mut la), &[], false, &ct())
            .await
            .expect("first input");
        drop(la);
        let mut lb = ListFile::new(list_b.clone());
        stage_and_link(&b, &stage, "k", &link, Some(&mut lb), &[], false, &ct())
            .await
            .expect("second input explodes `lib`");
        drop(lb);

        assert_eq!(
            listed(&list_a),
            vec![link.join("lib").display().to_string()]
        );
        assert_eq!(
            listed(&list_b),
            vec![link.join("lib/b.txt").display().to_string()],
            "the earlier input's re-linked entries are not the later input's"
        );
        assert_eq!(
            std::fs::read_to_string(link.join("lib/sub/x.txt")).expect("read"),
            "x",
            "the earlier input's files stay reachable"
        );
    }

    /// A per-file input placed under a directory an earlier input symlinked
    /// whole (a tool's `support_files` tree, linked as one subtree) splits that
    /// symlink into real directories and links its own files there. It never
    /// links or unlinks *through* the symlink, which would write into the
    /// read-only stage entry the symlink points at.
    #[tokio::test]
    async fn per_file_input_under_a_symlinked_tree_never_writes_through_it() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let support = content(
            "support",
            &[
                ("t/sdk/bin/hello", "HELLO", true),
                ("t/sdk/lib/data.txt", "DATA", false),
            ],
        );
        let output = content("output", &[("t/sdk/bin/hello", "HELLO", true)]);

        stage_and_link(&support, &stage, "k", &link, None, &[], false, &ct())
            .await
            .expect("support tree");
        assert!(
            std::fs::symlink_metadata(link.join("t/sdk"))
                .expect("lstat")
                .file_type()
                .is_symlink(),
            "precondition: the support tree is one subtree symlink"
        );

        let list_path = tmp.path().join("hello.list");
        let mut list = ListFile::new(list_path.clone());
        stage_and_link(
            &output,
            &stage,
            "k",
            &link,
            Some(&mut list),
            &[],
            true,
            &ct(),
        )
        .await
        .expect("a per-file output under the symlinked tree");
        drop(list);

        for dir in ["t/sdk", "t/sdk/bin"] {
            assert!(
                std::fs::symlink_metadata(link.join(dir))
                    .expect("lstat")
                    .file_type()
                    .is_dir(),
                "{dir} is a real directory now"
            );
        }
        assert_eq!(
            std::fs::read_to_string(link.join("t/sdk/bin/hello")).expect("read"),
            "HELLO"
        );
        assert_eq!(
            std::fs::read_to_string(link.join("t/sdk/lib/data.txt")).expect("read"),
            "DATA",
            "the support tree's other entries stay reachable"
        );
        assert_eq!(
            listed(&list_path),
            vec![link.join("t/sdk/bin/hello").display().to_string()]
        );
        assert_eq!(
            std::fs::read_to_string(stage.join("k/support/t/sdk/bin/hello"))
                .expect("the support entry's file is intact"),
            "HELLO"
        );
        std::fs::remove_dir_all(&link).expect("teardown");
        assert!(stage.join("k/support/t/sdk/lib/data.txt").exists());
    }

    /// Every file under `dir`, relative to it and sorted; links not followed.
    fn files_under(dir: &Path) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).expect("read_dir") {
                let entry = entry.expect("dir entry");
                let path = entry.path();
                if entry.file_type().expect("file type").is_dir() {
                    walk(root, &path, out);
                } else {
                    let rel = path.strip_prefix(root).expect("under root");
                    out.push(rel.display().to_string());
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.sort();
        out
    }

    /// A Go toolchain tree as a consumer stages it (go-toolchain-tool spec,
    /// I3): the tool output `go/bin/go` is a per-file input, its
    /// `support_files` (the rest of the GOROOT, `go/bin/gofmt` included) a
    /// subtree input, both read-only and into one unpack root — the shape
    /// `driver_managed_os` stages for an exec tool with `support_files`.
    /// Whichever is staged first, `go/bin` ends up a real directory, `go` in
    /// it a regular file inside the tree (so `go` finds its GOROOT by its own
    /// path), and neither stage entry gains a file from the other.
    #[tokio::test]
    async fn tool_and_support_sharing_bin_stage_in_either_order() {
        const SUPPORT: &[(&str, &str, bool)] = &[
            ("go/bin/gofmt", "GOFMT", true),
            ("go/pkg/tool/os_arch/compile", "COMPILE", true),
            ("go/src/fmt/print.go", "package fmt", false),
            ("go/VERSION", "go1.99", false),
        ];
        for tool_first in [true, false] {
            let tmp = hcore::fsutil::tempdir().expect("tempdir");
            let stage = tmp.path().join("stage");
            let link = tmp.path().join("ws/tools");
            let tool = content("gotool", &[("go/bin/go", "GO", true)]);
            let support = content("gosupport", SUPPORT);
            let list_path = tmp.path().join("go.list");

            let stage_tool = async {
                let mut list = ListFile::new(list_path.clone());
                stage_and_link(
                    &tool,
                    &stage,
                    "//go:toolchain",
                    &link,
                    Some(&mut list),
                    &[],
                    true,
                    &ct(),
                )
                .await
                .expect("stage the tool")
            };
            // A Support artifact has no list, so it is never per-file.
            let stage_support = async {
                stage_and_link(
                    &support,
                    &stage,
                    "//go:toolchain",
                    &link,
                    None,
                    &[],
                    false,
                    &ct(),
                )
                .await
                .expect("stage the support files")
            };
            let holds = if tool_first {
                let t = stage_tool.await;
                (t, stage_support.await)
            } else {
                let s = stage_support.await;
                (stage_tool.await, s)
            };

            let order = if tool_first {
                "tool first"
            } else {
                "support first"
            };
            let root = link.join("go");
            for dir in [&root, &root.join("bin")] {
                assert!(
                    std::fs::symlink_metadata(dir)
                        .expect("lstat")
                        .file_type()
                        .is_dir(),
                    "{order}: {dir:?} is a real directory"
                );
            }
            let go = root.join("bin/go");
            let md = std::fs::symlink_metadata(&go).expect("lstat go");
            assert!(
                md.file_type().is_file(),
                "{order}: go is a regular file, not a link out of the tree"
            );
            assert_eq!(std::fs::read_to_string(&go).expect("read go"), "GO");
            let real_root = std::fs::canonicalize(&root).expect("canonicalize root");
            assert!(
                std::fs::canonicalize(&go)
                    .expect("canonicalize go")
                    .starts_with(&real_root),
                "{order}: go resolves inside the tree root {real_root:?}"
            );
            for (rel, body, _) in SUPPORT {
                assert_eq!(
                    std::fs::read_to_string(link.join(rel)).expect("read support file"),
                    *body,
                    "{order}: {rel} is reachable"
                );
            }
            assert_eq!(
                listed(&list_path),
                vec![go.display().to_string()],
                "{order}: the tool's list names only go"
            );

            assert_eq!(
                files_under(&stage.join("__go_toolchain/gotool")),
                vec!["go/bin/go"],
                "{order}: the tool's stage entry holds only its own file"
            );
            let mut support_files: Vec<&str> = SUPPORT.iter().map(|(rel, _, _)| *rel).collect();
            support_files.sort_unstable();
            assert_eq!(
                files_under(&stage.join("__go_toolchain/gosupport")),
                support_files,
                "{order}: the support entry holds only its own files"
            );
            drop(holds);
        }
    }

    #[tokio::test]
    async fn two_inputs_sharing_an_identical_leaf_file_coexist() {
        // Two read-only variants of the same tool carry a byte-identical
        // `bin/node` but diverge elsewhere, so they hash to different stage
        // entries and collide at the shared leaf. Identical bytes must be a
        // no-op, not a collision. (One side is placed as a real file by the
        // filtered hardlink path; the other arrives via the unfiltered symlink
        // path — the real-world exec_tools shape.)
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");

        // First input, filtered → hardlinks a real `bin/node` file into place.
        let a = content("nodeA", &[("tools/heph/bin/node", "NODE", true)]);
        stage_and_link(
            &a,
            &stage,
            "nodejs24",
            &link,
            None,
            &["tools/heph/bin/node".to_string()],
            false,
            &ct(),
        )
        .await
        .expect("filtered input places a real node file");
        assert!(
            !std::fs::symlink_metadata(link.join("tools/heph/bin/node"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "filtered leaf is a real (hardlinked) file"
        );

        // Second input, unfiltered → symlink path, same node bytes + extra file.
        let b = content(
            "nodeB",
            &[
                ("tools/heph/bin/node", "NODE", true),
                ("tools/heph/bin/npm", "NPM", true),
            ],
        );
        stage_and_link(&b, &stage, "nodejs24", &link, None, &[], false, &ct())
            .await
            .expect("identical shared leaf must not collide");

        assert_eq!(
            std::fs::read_to_string(link.join("tools/heph/bin/node")).unwrap(),
            "NODE"
        );
        assert_eq!(
            std::fs::read_to_string(link.join("tools/heph/bin/npm")).unwrap(),
            "NPM"
        );
    }

    #[tokio::test]
    async fn skipped_present_leaf_is_still_recorded_in_the_inputs_list() {
        // When a collision forces descent to individual leaves, a leaf that is
        // skipped because identical content is already present must still be
        // recorded in *this* input's list — otherwise a consumer reading the
        // per-input list (e.g. exec tools) sees a short/empty list.
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let list_b = tmp.path().join("b.list");

        // First input (filtered) places a *real* file at bin/node and creates the
        // real `bin` dir, forcing the second (unfiltered) input to descend.
        let a = content("ha", &[("tools/bin/node", "NODE", true)]);
        stage_and_link(
            &a,
            &stage,
            "t",
            &link,
            None,
            &["tools/bin/node".to_string()],
            false,
            &ct(),
        )
        .await
        .expect("first (filtered, real file)");

        // Second input shares bin/node (identical) and adds bin/npm. Descends:
        // node → identical skip (must still be listed), npm → new symlink.
        let b = content(
            "hb",
            &[
                ("tools/bin/node", "NODE", true),
                ("tools/bin/npm", "NPM", true),
            ],
        );
        let mut lf = ListFile::new(list_b.clone());
        stage_and_link(&b, &stage, "t", &link, Some(&mut lf), &[], false, &ct())
            .await
            .expect("second must merge, not collide");

        let body = std::fs::read_to_string(&list_b).unwrap();
        assert!(
            body.contains(link.join("tools/bin/node").to_str().unwrap()),
            "skipped-but-present leaf must be recorded: {body}"
        );
        assert!(
            body.contains(link.join("tools/bin/npm").to_str().unwrap()),
            "newly symlinked leaf must be recorded: {body}"
        );
    }

    #[tokio::test]
    async fn two_inputs_with_differing_leaf_file_bail() {
        // Same path, different bytes → a genuine collision that must surface.
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let a = content("v1", &[("tools/bin/node", "ONE", true)]);
        let b = content("v2", &[("tools/bin/node", "TWO", true)]);

        stage_and_link(&a, &stage, "t", &link, None, &[], false, &ct())
            .await
            .expect("first");
        let err = stage_and_link(&b, &stage, "t", &link, None, &[], false, &ct())
            .await
            .expect_err("differing leaf must bail");
        assert!(
            format!("{err:#}").contains("differing content"),
            "expected differing-content collision, got: {err:#}"
        );
    }

    #[tokio::test]
    async fn genuine_file_collision_still_bails() {
        // Exploding symlinked dirs must not mask a real conflict: two inputs
        // claiming the same *file* path with different bytes is an error.
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let a = content("ca", &[("d/f", "one", false)]);
        let b = content("cb", &[("d/f", "two", false)]);

        stage_and_link(&a, &stage, "k", &link, None, &[], false, &ct())
            .await
            .expect("first");
        let err = stage_and_link(&b, &stage, "k", &link, None, &[], false, &ct())
            .await
            .expect_err("conflicting file content must bail");
        assert!(
            format!("{err:#}").contains("collides"),
            "expected a collision error, got: {err:#}"
        );
    }

    #[tokio::test]
    async fn list_file_records_linked_paths() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let list = tmp.path().join("input.list");
        let c = content("a1", &[("x.txt", "x", false)]);

        let mut lf = ListFile::new(list.clone());
        stage_and_link(&c, &stage, "k", &link, Some(&mut lf), &[], false, &ct())
            .await
            .expect("stage");

        let body = std::fs::read_to_string(&list).expect("read list");
        assert!(
            body.contains(link.join("x.txt").to_str().unwrap()),
            "list must record the linked path, got: {body}"
        );
    }

    /// Create a stage entry `<root>/<group>/<hash>/blob` plus its `.ready`
    /// witness; returns the entry dir.
    fn make_stage_entry(root: &Path, group: &str, hash: &str) -> PathBuf {
        let gdir = root.join(group);
        let entry = gdir.join(hash);
        std::fs::create_dir_all(&entry).expect("mkdir");
        std::fs::write(entry.join("blob"), b"staged-bytes").expect("blob");
        std::fs::write(gdir.join(format!("{hash}.ready")), b"").expect("ready");
        entry
    }

    #[test]
    fn clear_stage_deletes_all_entries() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let root = tmp.path().join("stage");
        let a = make_stage_entry(&root, "g1", "aaaa");
        let b = make_stage_entry(&root, "g2", "bbbb");

        let (removed, bytes) = clear_stage(&root);

        assert_eq!(removed, 2, "every entry cleared");
        assert_eq!(bytes, 2 * b"staged-bytes".len() as u64);
        assert!(!a.exists());
        assert!(!b.exists());
        assert!(!root.join("g1/aaaa.ready").exists());
        assert!(!root.join("g1/aaaa.lock").exists());
    }

    /// A real staged entry is read-only (`0o555` dirs, no write bits), which
    /// a plain `rm -rf` refuses; the sweep `heph tool gc` runs still removes it.
    #[tokio::test]
    async fn clear_stage_removes_a_read_only_entry() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let c = content("cafe", &[("d/e/f.txt", "x", false)]);
        stage_and_link(
            &c,
            &stage,
            "k",
            &tmp.path().join("ws"),
            None,
            &[],
            false,
            &ct(),
        )
        .await
        .expect("stage");
        let entry = stage.join("k").join("cafe");
        let mode = std::fs::metadata(entry.join("d/e"))
            .expect("stat dir")
            .permissions()
            .mode();
        assert_eq!(mode & 0o222, 0, "the entry is read-only");
        let (removed, _) = clear_stage(&stage);
        assert_eq!(removed, 1);
        assert!(!entry.exists());
    }

    #[test]
    fn clear_stage_missing_root_is_noop() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        assert_eq!(clear_stage(&tmp.path().join("nope")), (0, 0));
    }

    #[tokio::test]
    async fn clear_stage_skips_locked_entry() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let root = tmp.path().join("stage");
        let busy = make_stage_entry(&root, "g", "held");

        // Hold the entry's lock: a materializer is mid-write → skip it.
        let lock = FLock::new(root.join("g/held.lock"));
        let _held = lock.lock(&ct()).await.expect("hold lock");

        let (removed, _bytes) = clear_stage(&root);

        assert_eq!(removed, 0, "locked entry not reclaimed");
        assert!(busy.exists(), "in-flight stage entry survives");
    }

    #[tokio::test]
    async fn no_content_hash_falls_back_to_copy() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let c = content("", &[("x.txt", "x", false)]);

        stage_and_link(&c, &stage, "k", &link, None, &[], false, &ct())
            .await
            .expect("stage");

        let p = link.join("x.txt");
        let md = std::fs::symlink_metadata(&p).expect("lstat");
        assert!(
            md.file_type().is_file(),
            "no-hash fallback must copy a real file, not symlink"
        );
        assert!(!stage.exists(), "fallback must not create a stage entry");
    }

    /// Materializing a stage entry must not run on a tokio worker.
    ///
    /// It reads the artifact's every byte out of the cache and writes the whole
    /// tree to disk — for a read-only Go SDK input, ~11k files — and the cache
    /// read underneath parks the calling thread on any queued sqlite write to
    /// that key. It also runs under the stage `FLock`, so a parked worker holds
    /// the lock every other consumer of that artifact is waiting on.
    ///
    /// The content records whether it was walked inside a `blocking::run` job
    /// (`hcore::blocking::in_blocking_job` is the witness — tokio's blocking
    /// threads carry no distinguishing name). Asserted positively — "not on a
    /// worker" would pass vacuously, since `#[tokio::test]` runs the body on
    /// the test thread.
    #[tokio::test]
    async fn stage_materialization_runs_off_the_runtime_workers() {
        struct ThreadRecordingTar {
            inner: TarBytes,
            in_job: Arc<std::sync::Mutex<Option<bool>>>,
        }

        impl Content for ThreadRecordingTar {
            fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
                self.inner.reader()
            }
            fn walk(
                &self,
            ) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>>
            {
                record_in_blocking_job(&self.in_job);
                self.inner.walk()
            }
            fn hashout(&self) -> anyhow::Result<String> {
                self.inner.hashout()
            }
        }

        /// Record whether this runs inside a `blocking::run` job into `slot`.
        ///
        /// A free function returning `()` rather than a lock inside `walk`:
        /// `walk` returns a `Result`, and `clippy::unwrap_in_result` (denied in
        /// this crate) rejects an `expect` there. Poisoning is ignored — the
        /// `Option` is still consistent, and a poisoned slot would only hide the
        /// assertion.
        fn record_in_blocking_job(slot: &std::sync::Mutex<Option<bool>>) {
            let mut g = slot.lock().unwrap_or_else(|e| e.into_inner());
            *g = Some(hcore::blocking::in_blocking_job());
        }

        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let stage = tmp.path().join("stage");
        let link = tmp.path().join("ws");
        let in_job = Arc::new(std::sync::Mutex::new(None));
        // A real hashout, so this takes the staged path and not the
        // `unpack_blocking` fallback `no_content_hash_falls_back_to_copy` covers.
        let inner = content("stagethread", &[("pkg/x.txt", "hello", false)]);
        let c: Arc<dyn Content> = Arc::new(ThreadRecordingTar {
            inner: TarBytes {
                bytes: drain_tar(&inner),
                hash: "stagethread".to_string(),
            },
            in_job: Arc::clone(&in_job),
        });

        stage_and_link(&c, &stage, "k", &link, None, &[], false, &ct())
            .await
            .expect("stage");

        assert_eq!(
            std::fs::read_to_string(link.join("pkg/x.txt")).expect("linked file"),
            "hello",
            "the tree must still be staged and linked"
        );
        let recorded = *in_job.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            recorded,
            Some(true),
            "stage materialization must run inside a blocking::run job (None = never walked)"
        );
    }

    /// The packed tar bytes behind a `content(..)` fixture, so a decorator can
    /// wrap them.
    fn drain_tar(c: &Arc<dyn Content>) -> Vec<u8> {
        let mut buf = Vec::new();
        c.reader()
            .expect("reader")
            .read_to_end(&mut buf)
            .expect("read");
        buf
    }

    // ---- holds (tool-shims spec I4, D27) ----

    type ClearStep = Option<Box<dyn Fn(&Path)>>;

    thread_local! {
        /// Called by `clear_stage` between deleting `.ready` and the entry.
        static CLEAR_STEP: std::cell::RefCell<ClearStep> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn clear_stage_step(entry: &Path) {
        CLEAR_STEP.with(|s| {
            if let Some(f) = s.borrow().as_ref() {
                f(entry);
            }
        });
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "tests assert inside `anyhow::Result` bodies so setup failures carry context"
    )]
    mod holds {
        use super::*;

        /// Whether `entry` is whole and ready: `.ready` present over the full tree.
        fn ready_and_whole(entry: &Path, file: &str) -> bool {
            let key = entry.file_name().expect("entry name").to_string_lossy();
            let ready = entry
                .parent()
                .expect("group")
                .join(format!("{key}.ready"))
                .exists();
            ready && entry.join(file).is_file()
        }

        fn lock_of(entry: &Path) -> PathBuf {
            let key = entry.file_name().expect("entry name").to_string_lossy();
            entry.parent().expect("group").join(format!("{key}.lock"))
        }

        /// Stage and link `c` into a fresh dir under `tmp`, returning the hold.
        async fn link(
            c: &Arc<dyn Content>,
            stage: &Path,
            into: &Path,
        ) -> anyhow::Result<StageHold> {
            stage_and_link(c, stage, "//sdk:go", into, None, &[], false, &ct())
                .await?
                .context("a hashed artifact is held")
        }

        /// `stage_and_link` returns the hold, the links stay usable while it
        /// lives, and `clear_stage` reclaims the entry only once it drops (N3).
        #[tokio::test]
        async fn stage_link_holds_until_guard_drops() -> anyhow::Result<()> {
            let tmp = hcore::fsutil::tempdir()?;
            let stage = tmp.path().join("stage");
            let c = content("aaa", &[("sdk/bin/go", "go", true)]);
            let hold = link(&c, &stage, &tmp.path().join("a")).await?;
            let entry = hold.path().to_path_buf();
            assert!(hlock::hlock::FRWLock::is_path_locked(lock_of(&entry))?);

            for _ in 0..2 {
                let (removed, _) = clear_stage(&stage);
                assert_eq!(removed, 0, "a held entry is skipped, every sweep");
                assert!(ready_and_whole(&entry, "sdk/bin/go"));
                assert_eq!(
                    std::fs::read_to_string(tmp.path().join("a/sdk/bin/go"))?,
                    "go",
                    "the linked tree is readable through the hold"
                );
            }

            drop(hold);
            let (removed, _) = clear_stage(&stage);
            assert_eq!(removed, 1, "released, it is collected");
            assert!(!entry.exists());
            Ok(())
        }

        /// The skip is the exclusive try-lock: any shared holder, from this
        /// process or another fd, keeps the entry and its `.ready` (R16).
        #[tokio::test]
        async fn clear_stage_skips_held_entry() -> anyhow::Result<()> {
            let tmp = hcore::fsutil::tempdir()?;
            let root = tmp.path().join("stage");
            let entry = make_stage_entry(&root, "g", "h");
            let hold = {
                use hlock::hlock::RWLock as _;
                hlock::hlock::FRWLock::new(root.join("g/h.lock"))
                    .read(&ct())
                    .await?
            };
            assert_eq!(clear_stage(&root).0, 0);
            assert!(ready_and_whole(&entry, "blob"), "held: untouched");
            drop(hold);
            assert_eq!(clear_stage(&root).0, 1);
            Ok(())
        }

        /// A warm hit after a cold one finds no lock file — the cold path's
        /// exclusive release unlinked it. The hold creates it, and a shared
        /// release never deletes it (R16).
        #[tokio::test]
        async fn warm_hold_creates_a_missing_lock_file() -> anyhow::Result<()> {
            let tmp = hcore::fsutil::tempdir()?;
            let stage = tmp.path().join("stage");
            let c = content("fff", &[("sdk/bin/go", "go", true)]);
            let cold = link(&c, &stage, &tmp.path().join("a")).await?;
            let entry = cold.path().to_path_buf();
            drop(cold);
            std::fs::remove_file(lock_of(&entry)).or_else(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(e)
                }
            })?;
            assert!(
                !lock_of(&entry).exists(),
                "the warm path finds no lock file"
            );

            let warm = link(&c, &stage, &tmp.path().join("b")).await?;
            assert!(lock_of(&entry).exists(), "the hold created it");
            assert_eq!(clear_stage(&stage).0, 0, "and it protects the entry");
            drop(warm);
            assert!(
                lock_of(&entry).exists(),
                "a shared release leaves the lock file"
            );
            assert_eq!(clear_stage(&stage).0, 1);
            Ok(())
        }

        /// Cancelled while a materializer holds the entry's lock: the stage
        /// fails as cancelled, links nothing and holds nothing (R16).
        #[tokio::test]
        async fn cancelled_acquire_holds_nothing() -> anyhow::Result<()> {
            let tmp = hcore::fsutil::tempdir()?;
            let stage = tmp.path().join("stage");
            let c = content("ggg", &[("sdk/bin/go", "go", true)]);
            let group = stage.join(sanitize_component("//sdk:go"));
            std::fs::create_dir_all(&group)?;
            let busy = FLock::new(group.join("ggg.lock")).lock(&ct()).await?;

            let token = ct();
            let into = tmp.path().join("a");
            let staging = stage_and_link(&c, &stage, "//sdk:go", &into, None, &[], false, &token);
            let cancel = async {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                token.cancel();
            };
            let (res, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                tokio::join!(staging, cancel)
            })
            .await
            .context("a cancelled acquire must return")?;
            let err = match res {
                Ok(_) => anyhow::bail!("expected a cancellation"),
                Err(e) => e,
            };
            assert!(hplugin::error::is_cancelled(&err), "{err:#}");
            assert!(!into.join("sdk").exists(), "nothing linked");
            drop(busy);
            assert!(
                !hlock::hlock::FRWLock::is_path_locked(group.join("ggg.lock"))?,
                "nothing held"
            );
            Ok(())
        }

        /// `gc` sweeping in a loop while runs stage, link and read: every run
        /// that got its hold reads a whole tree through its links, never a
        /// partial or vanished one (R16, E14).
        #[test]
        fn gc_concurrent_with_build_never_links_partial_tree() -> anyhow::Result<()> {
            let tmp = hcore::fsutil::tempdir()?;
            let stage = tmp.path().join("stage");
            let files: Vec<(String, String, bool)> = (0..64)
                .map(|i| (format!("sdk/f{i:02}"), format!("body-{i}"), false))
                .collect();
            let borrowed: Vec<(&str, &str, bool)> = files
                .iter()
                .map(|(p, b, x)| (p.as_str(), b.as_str(), *x))
                .collect();
            let c = content("hhh", &borrowed);
            const RUNS: usize = 4;
            const ROUNDS: usize = 25;
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
            let stop = Arc::new(AtomicBool::new(false));
            // Holds taken by each run so far; `ROUNDS` once it is done.
            let held: Arc<[AtomicUsize; RUNS]> = Arc::new(Default::default());
            let sweeper = {
                let (stage, stop, held) = (stage.clone(), Arc::clone(&stop), Arc::clone(&held));
                std::thread::spawn(move || {
                    let mut swept = 0usize;
                    while !stop.load(Ordering::Relaxed) {
                        let removed = clear_stage(&stage).0;
                        swept += removed;
                        // After a removal, sweep again only once every run
                        // still going has taken a new hold. A real `gc` does
                        // not remove the same entry again within milliseconds,
                        // and a sweeper that did could win every attempt a
                        // run makes: the window between materializing and
                        // holding includes the read lock's poll backoff (up to
                        // 100ms) whenever another run holds the entry's lock.
                        // On a loaded runner that came out about once in 25
                        // runs as "kept disappearing … (8 attempts)". That is
                        // the stage-clearing loop the bounded retry exists to
                        // report. Waiting this way, each removal costs a run
                        // at most one attempt, whatever the scheduling.
                        if removed > 0 {
                            let seen: Vec<usize> =
                                held.iter().map(|h| h.load(Ordering::Acquire)).collect();
                            while !stop.load(Ordering::Relaxed)
                                && held.iter().zip(&seen).any(|(h, &s)| {
                                    let now = h.load(Ordering::Acquire);
                                    now == s && now < ROUNDS
                                })
                            {
                                std::thread::sleep(std::time::Duration::from_micros(500));
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_micros(500));
                    }
                    swept
                })
            };
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .build()?;
            let res: anyhow::Result<()> = rt.block_on(async {
                let runs = (0..RUNS).map(|w| {
                    let (c, stage, root, held) = (
                        Arc::clone(&c),
                        stage.clone(),
                        tmp.path().to_path_buf(),
                        Arc::clone(&held),
                    );
                    tokio::spawn(async move {
                        for round in 0..ROUNDS {
                            let into = root.join(format!("run-{w}-{round}"));
                            let hold = stage_and_link(
                                &c,
                                &stage,
                                "//sdk:go",
                                &into,
                                None,
                                &[],
                                false,
                                &ct(),
                            )
                            .await?
                            .context("held")?;
                            held[w].fetch_add(1, Ordering::Release);
                            for i in 0..64 {
                                let got =
                                    std::fs::read_to_string(into.join(format!("sdk/f{i:02}")))
                                        .with_context(|| format!("run {w}/{round}: file {i}"))?;
                                anyhow::ensure!(got == format!("body-{i}"), "partial tree: {got}");
                            }
                            drop(hold);
                            // A window with nothing held, for the sweeper.
                            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                        }
                        anyhow::Ok(())
                    })
                });
                for r in runs.collect::<Vec<_>>() {
                    r.await??;
                }
                Ok(())
            });
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let swept = sweeper
                .join()
                .map_err(|_panic| anyhow::anyhow!("sweeper panicked"))?;
            res?;
            assert!(
                swept > 0,
                "the sweeper must have raced the runs at least once"
            );
            Ok(())
        }

        /// A `gc` landing between the `.ready` check and the lock never leaves the
        /// tool holding a missing or half-deleted entry: every row ends with a
        /// complete entry under a valid hold (D27).
        #[tokio::test]
        async fn hold_rechecks_ready_after_acquire() -> anyhow::Result<()> {
            type Interference = fn(&Path);
            let rows: [(&str, Interference); 3] = [
                ("gc removes the entry in the window", |entry| {
                    let (removed, _) =
                        clear_stage(entry.parent().and_then(Path::parent).expect("root"));
                    assert_eq!(removed, 1);
                }),
                ("gc removes and recreates the lock", |entry| {
                    let (removed, _) =
                        clear_stage(entry.parent().and_then(Path::parent).expect("root"));
                    assert_eq!(removed, 1);
                    std::fs::write(lock_of(entry), b"").expect("recreate lock");
                }),
                ("gc interrupted after removing .ready", |entry| {
                    let key = entry
                        .file_name()
                        .expect("name")
                        .to_string_lossy()
                        .into_owned();
                    std::fs::remove_file(
                        entry.parent().expect("group").join(format!("{key}.ready")),
                    )
                    .expect("remove ready");
                }),
            ];
            for (row, interfere) in rows {
                let tmp = hcore::fsutil::tempdir()?;
                let stage = tmp.path().join("stage");
                let c = content("bbb", &[("sdk/bin/go", "go", true)]);
                // Materialized and ready before the hold starts, as a warm call finds it.
                drop(link(&c, &stage, &tmp.path().join("warm")).await?);

                let fired = std::sync::atomic::AtomicBool::new(false);
                let hook = |entry: &Path| {
                    if !fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        interfere(entry);
                    }
                };
                let into = tmp.path().join("raced");
                let hold = stage_and_link_with_hook(
                    &c,
                    &stage,
                    "//sdk:go",
                    &into,
                    None,
                    &[],
                    false,
                    &ct(),
                    &hook,
                )
                .await?
                .context("held")?;
                let entry = hold.path().to_path_buf();
                assert_eq!(
                    std::fs::read_to_string(into.join("sdk/bin/go"))?,
                    "go",
                    "{row}: linked to a whole tree"
                );
                assert!(
                    fired.load(std::sync::atomic::Ordering::SeqCst),
                    "{row}: hook ran"
                );
                assert!(
                    ready_and_whole(&entry, "sdk/bin/go"),
                    "{row}: entry whole and ready"
                );
                assert!(
                    hlock::hlock::FRWLock::is_path_locked(lock_of(&entry))?,
                    "{row}: the hold is on the live lock file"
                );
                let (removed, _) = clear_stage(&stage);
                assert_eq!(removed, 0, "{row}: the hold protects it");
            }
            Ok(())
        }

        /// Interrupted at its one step between the two deletions, `clear_stage`
        /// leaves an entry that is not ready — never `.ready` over a partial tree.
        #[test]
        fn clear_stage_interrupted_never_looks_ready() {
            let tmp = hcore::fsutil::tempdir().expect("tempdir");
            let root = tmp.path().join("stage");
            let entry = make_stage_entry(&root, "g", "h");
            CLEAR_STEP.with(|s| {
                *s.borrow_mut() = Some(Box::new(|_| panic!("interrupted")));
            });
            let interrupted = std::panic::catch_unwind(|| clear_stage(&root));
            CLEAR_STEP.with(|s| *s.borrow_mut() = None);
            assert!(interrupted.is_err(), "the step ran");
            assert!(
                !root.join("g/h.ready").exists(),
                "interrupted after its first deletion, the entry must not look ready"
            );
            assert!(entry.join("blob").exists(), "the tree is still whole");

            // Uninterrupted, it goes entirely.
            std::fs::write(root.join("g/h.ready"), b"").expect("ready again");
            let (removed, _) = clear_stage(&root);
            assert_eq!(removed, 1);
            assert!(!entry.exists() && !root.join("g/h.ready").exists());
        }

        /// Two inputs of one run with the same content each take their own
        /// shared hold on the one entry; staging a sibling entry meanwhile
        /// never deadlocks against them.
        #[tokio::test]
        async fn one_entry_held_twice_and_a_sibling_staged() -> anyhow::Result<()> {
            let tmp = hcore::fsutil::tempdir()?;
            let stage = tmp.path().join("stage");
            let sdk = content("ccc", &[("sdk/bin/go", "go", true)]);
            let a = link(&sdk, &stage, &tmp.path().join("a")).await?;
            let b = link(&sdk, &stage, &tmp.path().join("b")).await?;
            assert_eq!(a.path(), b.path());
            let sibling = content("ddd", &[("sdk/bin/go", "other", true)]);
            let sib = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                link(&sibling, &stage, &tmp.path().join("c")),
            )
            .await
            .map_err(|_elapsed| anyhow::anyhow!("staging a sibling while holding deadlocked"))??;
            assert_ne!(sib.path(), a.path());
            drop(a);
            assert_eq!(clear_stage(&stage).0, 0, "b and the sibling still hold");
            drop((b, sib));
            assert_eq!(clear_stage(&stage).0, 2);
            Ok(())
        }
    }
}
