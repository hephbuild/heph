//! `heph tool gc`'s sweep of `<home>/failures/` (see [`failure_slot`]).
//!
//! A slot is cleared when its target next resolves, so the slots that stay are
//! those of targets nobody builds again: deleted, renamed, or simply not
//! rebuilt. The sweep removes:
//!
//! - a slot whose address no longer resolves to a target — the same
//!   `get_spec` → [`TargetNotFoundError`] (or a refusal of the address's own
//!   args) test [`Engine::gc_all`] drops cache revisions on. Any *other*
//!   resolution error keeps the slot: "can't resolve"
//!   is not "dead";
//! - a slot older than the max age, measured from its manifest's `failed_at`.
//!   An age of zero removes every slot;
//! - litter: a slot with no manifest, a version this heph does not read (an
//!   older heph's version-1 manifest included), a manifest for
//!   another key, an unreadable directory, and leftover `.tmp-` directories of
//!   a fill or clear that never finished. Litter is removed only once it is
//!   older than [`LITTER_MIN_AGE`] by mtime, so a fill in flight — whose
//!   temporary directory is renamed into place whole — is never taken.
//!
//! Nothing gc removes is removed by its name alone. Some writers hold no lock
//! gc can see (a claim that fails before its run, any source file's slot, in
//! this process or another), and one may rename a fresh slot into the name
//! after gc's last look. So gc moves the entry aside, checks that what it
//! moved is what it decided on (the same `failed_at` for a slot, the same
//! inode for litter), and removes it only then. A fresh slot is moved back,
//! or dropped when a newer one took the name meanwhile.
//!
//! A slot with a manifest is removed under its target's execute lock, taken
//! without waiting: a run holding it is about to clear or refill the slot, so
//! the slot is skipped. Under the lock the manifest is read again, and a slot a
//! run refilled since the scan is kept.
//!
//! A source file's slot (its manifest's [`SlotFor::File`], keyed by
//! [`file_key`]) is live while that file exists under the workspace root, and
//! aged out like any other. A run clears it when a target of a package its
//! manifest lists resolves ([`FailureSlots::clear`]). It has no execute lock: it is removed after its manifest is read again, kept
//! when a fill replaced it since the scan.
//!
//! Never fatal: every error is a `warn!` and a count in [`FailureGcStats`].
//!
//! [`failure_slot`]: crate::engine::failure_slot
//! [`file_key`]: crate::engine::failure_slot::file_key
//! [`FailureSlots::clear`]: crate::engine::failure_slot::FailureSlots::clear
//! [`TargetNotFoundError`]: crate::engine::error::TargetNotFoundError

use crate::engine::Engine;
use crate::engine::failure_slot::{SlotFor, TEMP_PREFIX, read_any_manifest, temp_name};
use crate::engine::gc::bounded_join;
use crate::engine::request_state::RequestState;
use hmodel::htaddr::Addr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How old litter (a `.tmp-` directory, a slot without a valid manifest) must
/// be before the sweep removes it. A fill builds its slot in a `.tmp-`
/// directory and renames it into place within milliseconds; a minute leaves a
/// wide margin for a slow disk.
pub const LITTER_MIN_AGE: Duration = Duration::from_secs(60);

/// What one sweep of `<home>/failures/` did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FailureGcStats {
    /// Slots and litter directories removed.
    pub removed: usize,
    /// Bytes they held.
    pub bytes_removed: u64,
    /// Slots of live, recent targets, and slots kept because their target
    /// could not be resolved.
    pub kept: usize,
    /// Slots skipped because a run of their target held its execute lock.
    pub locked: usize,
    /// Errors: listing `failures/`, resolving a target, taking a lock or
    /// removing a directory. Each is logged.
    pub errored: usize,
}

/// A slot with a readable manifest, found by the scan.
struct Slot {
    dir: PathBuf,
    of: SlotOf,
    failed_at: u64,
}

/// Whose failure a slot keeps.
enum SlotOf {
    Target(Addr),
    /// A source file a provider reported as not evaluating, at this
    /// workspace-relative path.
    File(String),
}

/// What the scan found.
#[derive(Default)]
struct Scan {
    slots: Vec<Slot>,
    litter: Vec<PathBuf>,
    errored: usize,
}

impl Engine {
    /// Sweep `<home>/failures/`, removing what the module doc lists. Emits one
    /// [`GcFailureLogsSwept`](crate::engine::event::BuildEventKind::GcFailureLogsSwept)
    /// on `rs`.
    pub async fn gc_failure_slots(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        max_age: Duration,
    ) -> FailureGcStats {
        self.gc_failure_slots_at(rs, max_age, SystemTime::now())
            .await
    }

    /// [`gc_failure_slots`](Self::gc_failure_slots) as of `now`.
    pub(crate) async fn gc_failure_slots_at(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        max_age: Duration,
        now: SystemTime,
    ) -> FailureGcStats {
        let root = self.failure_slots.root().to_path_buf();
        let scan = hcore::blocking::run(move || scan(&root, now)).await;
        let mut stats = FailureGcStats {
            errored: scan.errored,
            ..FailureGcStats::default()
        };

        let now_ms = u64::try_from(
            now.duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        let max_age_ms = u64::try_from(max_age.as_millis()).unwrap_or(u64::MAX);
        let aged = |s: &Slot| now_ms.saturating_sub(s.failed_at) >= max_age_ms;
        let (mut doomed, recent): (Vec<Slot>, Vec<Slot>) = scan.slots.into_iter().partition(aged);

        // Only the recent ones need resolving: an aged slot goes whatever its
        // target's state.
        let (dead, kept, errored) = Arc::clone(&self).resolve_dead(rs, recent).await;
        doomed.extend(dead);
        stats.kept += kept;
        stats.errored += errored;

        let engine = Arc::clone(&self);
        let litter = scan.litter;
        let removed =
            hcore::blocking::run(move || engine.remove_failure_slots(litter, doomed, now)).await;
        stats.removed += removed.removed;
        stats.bytes_removed = stats.bytes_removed.saturating_add(removed.bytes_removed);
        stats.kept += removed.kept;
        stats.locked += removed.locked;
        stats.errored += removed.errored;

        rs.emit(crate::engine::event::BuildEventKind::GcFailureLogsSwept {
            removed: stats.removed,
            bytes_removed: stats.bytes_removed,
        });
        stats
    }

    /// Split `slots` into those whose target no longer resolves, and count the
    /// rest: `(dead, kept, errored)`. Resolved under one shared request state,
    /// as [`Engine::gc_all`]'s phase 1 does, dropped before this returns.
    async fn resolve_dead(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        slots: Vec<Slot>,
    ) -> (Vec<Slot>, usize, usize) {
        let mut dead = Vec::new();
        let (mut kept, mut errored) = (0, 0);
        if slots.is_empty() {
            return (dead, kept, errored);
        }
        let resolve_rs = self.sweep_resolve_state(rs);

        bounded_join(
            slots,
            self.max_workers,
            |slot| {
                let engine = Arc::clone(&self);
                let rrs = Arc::clone(&resolve_rs);
                async move {
                    let verdict = match &slot.of {
                        SlotOf::Target(addr) => match engine.get_spec(rrs, addr).await {
                            Ok(_) => Verdict::Live,
                            // No target, or its target takes no such arg.
                            Err(e) if crate::engine::params::names_no_target(addr, &e) => {
                                Verdict::Dead
                            }
                            Err(e) => {
                                tracing::warn!(
                                    addr = %addr,
                                    error = %format!("{e:#}"),
                                    "gc: resolving a failure slot's target failed, keeping it",
                                );
                                Verdict::Unknown
                            }
                        },
                        // A file's slot lives while the file does: nothing
                        // clears it when the file next evaluates.
                        SlotOf::File(rel) => {
                            let path = engine.root().join(rel);
                            match hcore::blocking::run(move || path.try_exists()).await {
                                Ok(true) => Verdict::Live,
                                Ok(false) => Verdict::Dead,
                                Err(e) => {
                                    tracing::warn!(
                                        file = %rel,
                                        error = %e,
                                        "gc: checking a failure slot's file failed, keeping it",
                                    );
                                    Verdict::Unknown
                                }
                            }
                        }
                    };
                    (slot, verdict)
                }
            },
            |joined| match joined {
                Ok((slot, Verdict::Dead)) => dead.push(slot),
                Ok((_, Verdict::Live)) => kept += 1,
                Ok((_, Verdict::Unknown)) => {
                    kept += 1;
                    errored += 1;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "gc: failure slot resolve task panicked, keeping it");
                    errored += 1;
                }
            },
        )
        .await;
        (dead, kept, errored)
    }

    /// Remove `litter` and each of `doomed` under its execute lock. Blocking.
    fn remove_failure_slots(
        &self,
        litter: Vec<PathBuf>,
        doomed: Vec<Slot>,
        now: SystemTime,
    ) -> FailureGcStats {
        let mut stats = FailureGcStats::default();
        for dir in &litter {
            // Re-checked: a fill may have renamed a fresh slot into this name
            // since the scan. Whatever a writer renames in later is another
            // inode.
            let Some(id) = litter_id(dir, now) else {
                continue;
            };
            gc_step(GcStep::Read, dir);
            remove_unless_replaced(&mut stats, dir, |moved| {
                std::fs::symlink_metadata(moved).is_ok_and(|m| file_id(&m) == id)
            });
        }
        for slot in doomed {
            // A file has no execute lock: its slot is filled by whichever
            // request fails to evaluate it, and only the re-read below guards
            // a refill since the scan.
            let _guard = match &slot.of {
                SlotOf::File(_) => None,
                SlotOf::Target(addr) => match self.result_lock().try_lock_execute(addr) {
                    Ok(Some(g)) => Some(g),
                    Ok(None) => {
                        tracing::debug!(addr = %addr, "gc: failure slot's target is running, kept");
                        stats.locked += 1;
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(addr = %addr, error = %format!("{e:#}"), "gc: locking a failure slot's target");
                        stats.errored += 1;
                        continue;
                    }
                },
            };
            // A run between the scan and the lock cleared or refilled it.
            match read_any_manifest(&slot.dir) {
                Some(m) if m.failed_at == slot.failed_at => {
                    gc_step(GcStep::Read, &slot.dir);
                    remove_unless_replaced(&mut stats, &slot.dir, |moved| {
                        read_any_manifest(moved).is_some_and(|m| m.failed_at == slot.failed_at)
                    });
                }
                Some(_) => stats.kept += 1,
                None => {}
            }
        }
        stats
    }
}

/// Remove `dir`, which gc has just decided to remove, unless another slot
/// has replaced it since. The execute lock does not order every writer: a
/// claim that fails before its run builds its target's slot with none, and
/// every source file's slot is written with none, in this process or
/// another, by renaming a fresh slot into the name. So `dir` is moved aside
/// first, and what was moved is removed only once `still` says it is what gc
/// decided on. Anything else is a fresh slot, and is moved back; when a newer
/// one has taken the name meanwhile, the moved one is older, and goes.
/// Readers see no slot while it is aside, never a wrong one.
fn remove_unless_replaced(
    stats: &mut FailureGcStats,
    dir: &Path,
    still: impl FnOnce(&Path) -> bool,
) {
    // The scan keeps only names that are strings.
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let aside = dir.with_file_name(temp_name(name));
    match std::fs::rename(dir, &aside) {
        Ok(()) => {}
        // Cleared since.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::warn!(dir = %dir.display(), error = %e, "gc: moving a failure slot aside");
            stats.errored += 1;
            return;
        }
    }
    gc_step(GcStep::MovedAside, dir);
    if still(&aside) {
        remove_counted(stats, &aside);
        return;
    }
    match std::fs::rename(&aside, dir) {
        Ok(()) => stats.kept += 1,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists
            ) =>
        {
            stats.kept += 1;
            if let Err(e) = remove_dir(&aside) {
                tracing::warn!(dir = %aside.display(), error = %e, "gc: removing a replaced failure slot");
                stats.errored += 1;
            }
        }
        // Another gc took it as litter meanwhile.
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        // Left aside, a `.tmp-` name: litter a later sweep removes.
        Err(e) => {
            tracing::warn!(dir = %dir.display(), error = %e, "gc: moving a failure slot back");
            stats.errored += 1;
        }
    }
}

/// Where gc's removal of a slot or of litter is, for a test's hook
/// ([`gc_step`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GcStep {
    /// Checked again, and still to be removed.
    Read,
    /// Moved aside, and not checked there yet.
    MovedAside,
}

/// A test's hook on each [`GcStep`], with the failures root it is set for.
#[cfg(test)]
type GcStepHook = Box<dyn FnMut(GcStep, &Path) + Send>;

/// The hooks set by [`tests`], keyed by the failures root each is for: tests
/// run as threads of one process, each under its own root.
#[cfg(test)]
static GC_STEPS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, GcStepHook>>,
> = std::sync::LazyLock::new(Default::default);

/// Run the hook set for `dir`'s failures root, if any, at `step`.
#[cfg(test)]
fn gc_step(step: GcStep, dir: &Path) {
    let Some(root) = dir.parent() else {
        return;
    };
    if let Some(hook) = GC_STEPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_mut(root)
    {
        hook(step, root);
    }
}

#[cfg(not(test))]
fn gc_step(_: GcStep, _: &Path) {}

/// What resolving a slot's address said.
enum Verdict {
    Live,
    Dead,
    /// Resolution failed some other way: keep the slot.
    Unknown,
}

/// List `root`: slots with a readable manifest, and litter old enough to go.
fn scan(root: &Path, now: SystemTime) -> Scan {
    let mut scan = Scan::default();
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return scan,
        Err(e) => {
            tracing::warn!(dir = %root.display(), error = %e, "gc: listing failure slots");
            scan.errored += 1;
            return scan;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(dir = %root.display(), error = %e, "gc: listing failure slots");
                scan.errored += 1;
                continue;
            }
        };
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            // Not a name heph writes.
            if is_litter(&path, now) {
                scan.litter.push(path);
            }
            continue;
        };
        if name.starts_with(TEMP_PREFIX) {
            if is_litter(&path, now) {
                scan.litter.push(path);
            }
            continue;
        }
        let slot = read_any_manifest(&path).and_then(|m| {
            // A manifest under another key reads as absent for its address.
            let of = match &m.slot_for {
                // Only a path heph writes: relative, nothing but names.
                SlotFor::File { path: rel }
                    if Path::new(rel)
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_))) =>
                {
                    SlotOf::File(rel.clone())
                }
                SlotFor::File { .. } => return None,
                SlotFor::Target { .. } => SlotOf::Target(m.slot_for.addr()?),
            };
            (m.slot_for.key() == name).then_some(Slot {
                dir: path.clone(),
                of,
                failed_at: m.failed_at,
            })
        });
        match slot {
            Some(s) => scan.slots.push(s),
            None if is_litter(&path, now) => scan.litter.push(path),
            None => {}
        }
    }
    scan
}

/// Whether `path` is old enough to be litter by its own mtime. An entry whose
/// mtime cannot be read is not.
fn is_litter(path: &Path, now: SystemTime) -> bool {
    litter_id(path, now).is_some()
}

/// [`file_id`] of `path` when it [`is_litter`].
fn litter_id(path: &Path, now: SystemTime) -> Option<(u64, u64)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let t = meta.modified().ok()?;
    (now.duration_since(t).unwrap_or_default() >= LITTER_MIN_AGE).then(|| file_id(&meta))
}

/// The device and inode of an entry: which entry a name is, not what it
/// holds. A slot a writer renames into the name is another inode.
fn file_id(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt as _;
    (meta.dev(), meta.ino())
}

/// [`remove_dir`] `dir`, counted in `stats`.
fn remove_counted(stats: &mut FailureGcStats, dir: &Path) {
    match remove_dir(dir) {
        Ok(Some(bytes)) => {
            stats.removed += 1;
            stats.bytes_removed = stats.bytes_removed.saturating_add(bytes);
        }
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(dir = %dir.display(), error = %e, "gc: removing a failure slot");
            stats.errored += 1;
        }
    }
}

/// Remove `path` and return the bytes it held; `None` when it was already
/// gone. A directory heph cannot read (mode `000`) is made readable by its
/// owner first: it is heph's own.
fn remove_dir(path: &Path) -> io::Result<Option<u64>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !meta.is_dir() {
        let bytes = meta.len();
        return match std::fs::remove_file(path) {
            Ok(()) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        };
    }
    let mut bytes = tree_size(path);
    let res = match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
            bytes = tree_size(path);
            std::fs::remove_dir_all(path)
        }
        res => res,
    };
    match res {
        Ok(()) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Bytes of the regular files under `dir`, best-effort. Slots are flat; this
/// recurses anyway for litter of unknown shape.
fn tree_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => tree_size(&e.path()),
            Ok(_) => e.metadata().map(|m| m.len()).unwrap_or(0),
            Err(_) => 0,
        })
        .fold(0u64, u64::saturating_add)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;
    use crate::engine::failure_slot::{addr_key, write_test_file_slot, write_test_slot};
    use crate::engine::fault_provider::{FaultProvider, Faults};
    use hcore::hasync::StdCancellationToken;
    use hmodel::htaddr::parse_addr;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn addr(s: &str) -> Addr {
        parse_addr(s).expect("addr")
    }

    /// An engine whose provider resolves `//live:t`, fails to resolve
    /// `//broken:t` and refuses `//refused:t@goos=linux`'s arg; everything
    /// else is not found.
    fn engine() -> (Arc<Engine>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })
        .expect("engine");
        let provider = FaultProvider::new(
            vec![hbuiltins::pluginstatictarget::Target {
                addr: "//live:t".to_string(),
                driver: "bash".to_string(),
                ..Default::default()
            }],
            Faults {
                broken: vec![addr("//broken:t")],
                refuse: vec![(
                    addr("//refused:t@goos=linux"),
                    hplugin::provider::ArgRefused {
                        arg: "goos".to_owned(),
                        address_args: vec!["v".to_owned()],
                        params: vec![],
                        required: vec![],
                    },
                )],
                ..Default::default()
            },
        )
        .expect("provider");
        engine
            .register_provider(move |_| Box::new(provider))
            .expect("register");
        (Arc::new(engine), dir)
    }

    fn root(engine: &Engine) -> PathBuf {
        engine.failure_slots().root().to_path_buf()
    }

    fn ms(t: SystemTime) -> u64 {
        t.duration_since(UNIX_EPOCH).expect("epoch").as_millis() as u64
    }

    /// Set `path`'s mtime to `t`.
    fn set_mtime(path: &Path, t: SystemTime) {
        std::fs::File::open(path)
            .expect("open")
            .set_modified(t)
            .expect("set mtime");
    }

    async fn sweep(engine: &Arc<Engine>, max_age: Duration, now: SystemTime) -> FailureGcStats {
        let rs = engine.new_state();
        Arc::clone(engine)
            .gc_failure_slots_at(&rs, max_age, now)
            .await
    }

    #[tokio::test]
    async fn gc_removes_slot_of_dead_target() {
        let (engine, _dir) = engine();
        let now = SystemTime::now();
        let ghost = write_test_slot(&root(&engine), &addr("//ghost:t"), ms(now), b"boom");
        let stats = sweep(&engine, 7 * DAY, now).await;
        assert!(!ghost.exists(), "a slot whose target is gone is removed");
        assert_eq!(stats.removed, 1, "{stats:?}");
        assert!(stats.bytes_removed >= 4, "{stats:?}");
        assert_eq!(stats.errored, 0, "{stats:?}");
    }

    /// #772: a slot whose address its target refuses (an arg it does not
    /// take) names no target, and goes like a not-found's; one whose
    /// resolution fails any other way stays.
    #[tokio::test]
    async fn gc_removes_slot_whose_own_args_are_refused() {
        let (engine, _dir) = engine();
        let now = SystemTime::now();
        let refused = write_test_slot(
            &root(&engine),
            &addr("//refused:t@goos=linux"),
            ms(now),
            b"boom",
        );
        let broken = write_test_slot(&root(&engine), &addr("//broken:t"), ms(now), b"boom");
        let stats = sweep(&engine, 7 * DAY, now).await;
        assert!(!refused.exists(), "a refused address is dead: {stats:?}");
        assert!(broken.exists(), "a failed resolution is kept: {stats:?}");
        assert_eq!(stats.removed, 1, "{stats:?}");
    }

    #[tokio::test]
    async fn gc_removes_aged_slot() {
        let (engine, _dir) = engine();
        let now = SystemTime::now();
        let max_age = 7 * DAY;
        // Exactly at the boundary goes; a millisecond younger stays.
        let at = write_test_slot(&root(&engine), &addr("//live:t"), ms(now - max_age), b"x");
        let stats = sweep(&engine, max_age, now).await;
        assert!(
            !at.exists(),
            "a slot exactly max_age old is removed: {stats:?}"
        );

        let young = write_test_slot(
            &root(&engine),
            &addr("//live:t"),
            ms(now - max_age) + 1,
            b"x",
        );
        let stats = sweep(&engine, max_age, now).await;
        assert!(
            young.exists(),
            "a slot younger than max_age stays: {stats:?}"
        );
        assert_eq!(stats.kept, 1, "{stats:?}");

        // `Duration::ZERO`: a slot that failed at `now` is zero old, and goes.
        let fresh = write_test_slot(&root(&engine), &addr("//live:u"), ms(now), b"x");
        let stats = sweep(&engine, Duration::ZERO, now).await;
        assert!(!young.exists(), "max age zero removes it: {stats:?}");
        assert!(!fresh.exists(), "even one zero old: {stats:?}");
    }

    #[tokio::test]
    async fn gc_keeps_live_recent_slot() {
        let (engine, _dir) = engine();
        let now = SystemTime::now();
        let live = write_test_slot(&root(&engine), &addr("//live:t"), ms(now), b"x");
        let stats = sweep(&engine, 7 * DAY, now).await;
        assert!(live.exists());
        assert_eq!(
            stats,
            FailureGcStats {
                kept: 1,
                ..Default::default()
            }
        );
    }

    #[tokio::test]
    async fn gc_removes_partial_and_temp_slots() {
        let (engine, _dir) = engine();
        let root = root(&engine);
        let now = SystemTime::now();
        let old = now - 2 * LITTER_MIN_AGE;

        let partial = root.join("partial-0000");
        std::fs::create_dir_all(&partial).expect("mkdir");
        std::fs::write(partial.join("log.txt"), b"x").expect("log");
        set_mtime(&partial, old);

        let old_tmp = root.join(format!("{TEMP_PREFIX}old"));
        std::fs::create_dir_all(&old_tmp).expect("mkdir");
        std::fs::write(old_tmp.join("log.txt"), b"xyz").expect("log");
        set_mtime(&old_tmp, old);

        let fresh_tmp = root.join(format!("{TEMP_PREFIX}fresh"));
        std::fs::create_dir_all(&fresh_tmp).expect("mkdir");

        let unreadable = root.join("unreadable-0000");
        std::fs::create_dir_all(&unreadable).expect("mkdir");
        std::fs::write(unreadable.join("log.txt"), b"x").expect("log");
        set_mtime(&unreadable, old);
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000))
                .expect("chmod");
        }

        let stats = sweep(&engine, 7 * DAY, now).await;
        assert!(!partial.exists(), "no manifest: removed");
        assert!(!old_tmp.exists(), "an old temp dir: removed");
        assert!(!unreadable.exists(), "an unreadable dir: removed");
        assert!(fresh_tmp.exists(), "a fill in flight is never taken");
        assert_eq!(stats.removed, 3, "{stats:?}");
        assert_eq!(stats.errored, 0, "{stats:?}");
    }

    /// A released heph's version-1 slot is litter by its version: removed
    /// once old enough by mtime, though its target still resolves and it
    /// failed just now; a fresh one is left for a fill in flight's margin.
    #[tokio::test]
    async fn gc_removes_a_version_1_slot_as_litter() {
        let (engine, _dir) = engine();
        let root = root(&engine);
        let now = SystemTime::now();
        let v1 = |a: &str| {
            let dir = root.join(addr_key(&addr(a)));
            std::fs::create_dir_all(&dir).expect("mkdir");
            std::fs::write(dir.join("log.txt"), b"x").expect("log");
            let m = format!(
                r#"{{"version":1,"addr":"{a}","hashin":"h","failed_at":{}}}"#,
                ms(now)
            );
            std::fs::write(dir.join("manifest.json"), m).expect("manifest");
            dir
        };
        let old = v1("//live:t");
        set_mtime(&old, now - 2 * LITTER_MIN_AGE);
        let fresh = v1("//live:u");

        let stats = sweep(&engine, 7 * DAY, now).await;
        assert!(!old.exists(), "an old version-1 slot: removed");
        assert!(fresh.exists(), "a fresh one is not litter yet");
        assert_eq!((stats.removed, stats.kept), (1, 0), "{stats:?}");
        assert_eq!(stats.errored, 0, "{stats:?}");
    }

    #[tokio::test]
    async fn gc_keeps_slots_on_provider_error() {
        let (engine, _dir) = engine();
        let now = SystemTime::now();
        let broken = write_test_slot(&root(&engine), &addr("//broken:t"), ms(now), b"x");
        let stats = sweep(&engine, 7 * DAY, now).await;
        assert!(broken.exists(), "can't resolve is not dead");
        assert_eq!(
            (stats.kept, stats.errored, stats.removed),
            (1, 1, 0),
            "{stats:?}"
        );
    }

    #[tokio::test]
    async fn gc_skips_slot_with_held_lock() {
        let (engine, _dir) = engine();
        let now = SystemTime::now();
        let a = addr("//ghost:t");
        let slot = write_test_slot(&root(&engine), &a, ms(now), b"x");
        let held = engine
            .result_lock()
            .lock_execute(&a, &StdCancellationToken::new())
            .await
            .expect("execute lock");
        let stats = sweep(&engine, Duration::ZERO, now).await;
        assert!(slot.exists(), "a running target's slot is left to the run");
        assert_eq!((stats.locked, stats.removed), (1, 0), "{stats:?}");

        drop(held);
        let stats = sweep(&engine, Duration::ZERO, now).await;
        assert!(!slot.exists(), "{stats:?}");
    }

    #[tokio::test]
    async fn gc_without_failures_dir() {
        let (engine, _dir) = engine();
        assert!(!root(&engine).exists());
        let stats = sweep(&engine, 7 * DAY, SystemTime::now()).await;
        assert_eq!(stats, FailureGcStats::default());
    }

    #[tokio::test]
    async fn gc_max_age_zero_removes_all() {
        let (engine, _dir) = engine();
        let now = SystemTime::now();
        let root = root(&engine);
        let slots = [
            write_test_slot(&root, &addr("//live:t"), ms(now), b"x"),
            write_test_slot(&root, &addr("//broken:t"), ms(now), b"x"),
            write_test_slot(&root, &addr("//ghost:t"), ms(now), b"x"),
            // Failed "in the future" (clock skew): its age is zero, and still goes.
            write_test_slot(&root, &addr("//live:u"), ms(now) + 10_000, b"x"),
        ];
        let stats = sweep(&engine, Duration::ZERO, now).await;
        for s in &slots {
            assert!(!s.exists(), "{} survived: {stats:?}", s.display());
        }
        assert_eq!(stats.removed, 4, "{stats:?}");
        assert_eq!(stats.errored, 0, "zero age never resolves: {stats:?}");
    }

    /// A source file's slot is not litter: it stays while the file exists,
    /// however long gc's litter age is passed.
    #[tokio::test]
    async fn gc_keeps_file_slot_while_file_exists() {
        let (engine, dir) = engine();
        let now = SystemTime::now();
        std::fs::create_dir_all(dir.path().join("d")).expect("mkdir");
        std::fs::write(dir.path().join("d/BUILD"), "broken(").expect("BUILD");
        let slot = write_test_file_slot(&root(&engine), "d/BUILD", ms(now));
        let stats = sweep(&engine, 7 * DAY, now + 2 * LITTER_MIN_AGE).await;
        assert!(slot.exists(), "{stats:?}");
        assert_eq!(
            stats,
            FailureGcStats {
                kept: 1,
                ..Default::default()
            }
        );
        assert!(
            engine.failure_slots().read_file("d/BUILD").is_some(),
            "the slot reads by its file"
        );
    }

    /// gc tells a target's slot from a file's by the manifest's typed field
    /// alone: the target `//file:d` (its key reads `file_d-…`) is a target
    /// that no longer resolves, and goes; the file at `file:d` (its manifest
    /// spelled `file:file:d` once) still exists, and stays.
    #[tokio::test]
    async fn gc_classifies_a_slot_by_its_manifest() {
        let (engine, dir) = engine();
        let now = SystemTime::now();
        let root = root(&engine);
        std::fs::write(dir.path().join("file:d"), "broken(").expect("file");
        let target = write_test_slot(&root, &addr("//file:d"), ms(now), b"x");
        let file = write_test_file_slot(&root, "file:d", ms(now));
        let stats = sweep(&engine, 7 * DAY, now).await;
        assert!(
            !target.exists(),
            "the target's slot is a target's: {stats:?}"
        );
        assert!(file.exists(), "the file's slot is a file's: {stats:?}");
        assert_eq!((stats.removed, stats.kept), (1, 1), "{stats:?}");
    }

    /// Call `at` at each [`GcStep`] of a sweep of `engine`'s failure slots,
    /// with their root, until the returned guard drops.
    #[must_use]
    fn on_gc_step(engine: &Engine, at: impl FnMut(GcStep, &Path) + Send + 'static) -> impl Drop {
        struct Unset(PathBuf);
        impl Drop for Unset {
            fn drop(&mut self) {
                GC_STEPS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&self.0);
            }
        }
        let root = root(engine);
        GC_STEPS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(root.clone(), Box::new(at));
        Unset(root)
    }

    /// The `.tmp-` entries left in `root`.
    fn temp_entries(root: &Path) -> Vec<String> {
        std::fs::read_dir(root)
            .expect("list failures")
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with(TEMP_PREFIX))
            .collect()
    }

    /// Put a complete slot of `addr` that failed at `failed_at` into `root`
    /// as a fill does ([`failure_slot`]'s `fill_slot`): built beside it,
    /// the old one moved aside, the new one renamed into place.
    ///
    /// [`failure_slot`]: crate::engine::failure_slot
    fn rename_in_slot(root: &Path, addr: &Addr, failed_at: u64) {
        let build = root.with_file_name(temp_name("build"));
        let built = write_test_slot(&build, addr, failed_at, b"fresh");
        let dest = root.join(addr_key(addr));
        let old = root.join(temp_name("old"));
        match std::fs::rename(&dest, &old) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => panic!("moving the old slot aside: {e}"),
        }
        std::fs::rename(&built, &dest).expect("renaming the slot into place");
        drop(std::fs::remove_dir_all(&old));
        drop(std::fs::remove_dir_all(&build));
    }

    /// CQ MINOR (review round 2): a slot written with no lock held (a claim
    /// that fails before the run, in another process) between gc's re-read
    /// of the doomed slot and its removal. gc removes what it read, never the
    /// slot that replaced it: before the fix it removed the fresh slot.
    #[tokio::test]
    async fn gc_keeps_a_slot_written_between_its_read_and_its_removal() {
        let (engine, _dir) = engine();
        let now = SystemTime::now();
        let t = addr("//live:t");
        write_test_slot(&root(&engine), &t, ms(now - 8 * DAY), b"old");
        let _hook = on_gc_step(&engine, move |step, root| {
            if step == GcStep::Read {
                rename_in_slot(root, &addr("//live:t"), ms(now));
            }
        });
        let stats = sweep(&engine, 7 * DAY, now).await;
        assert_eq!(
            engine.failure_slots().read(&t).map(|m| m.failed_at),
            Some(ms(now)),
            "gc removed the slot written after its read: {stats:?}"
        );
        assert_eq!(
            stats,
            FailureGcStats {
                kept: 1,
                ..Default::default()
            }
        );
        assert_eq!(temp_entries(&root(&engine)), Vec::<String>::new());
    }

    /// The slot gc moved aside was replaced since its read, and before gc
    /// can move it back, a newer one takes the name. The newer one stays,
    /// and the one gc moved aside goes: nothing is left under a `.tmp-` name.
    #[tokio::test]
    async fn gc_drops_a_moved_slot_whose_name_a_newer_one_took() {
        let (engine, _dir) = engine();
        let now = SystemTime::now();
        let t = addr("//live:t");
        write_test_slot(&root(&engine), &t, ms(now - 8 * DAY), b"old");
        let _hook = on_gc_step(&engine, move |step, root| {
            let at = match step {
                GcStep::Read => ms(now) - 1,
                GcStep::MovedAside => ms(now),
            };
            rename_in_slot(root, &addr("//live:t"), at);
        });
        let stats = sweep(&engine, 7 * DAY, now).await;
        assert_eq!(
            engine.failure_slots().read(&t).map(|m| m.failed_at),
            Some(ms(now)),
            "{stats:?}"
        );
        assert_eq!(
            stats,
            FailureGcStats {
                kept: 1,
                ..Default::default()
            }
        );
        assert_eq!(temp_entries(&root(&engine)), Vec::<String>::new());
    }

    /// Litter under a slot's name (a slot with no manifest) that a fill
    /// replaces with a complete slot between gc's re-check and its removal:
    /// gc removes the litter it checked, never the slot renamed in after.
    #[tokio::test]
    async fn gc_keeps_a_slot_renamed_over_litter_after_its_recheck() {
        let (engine, _dir) = engine();
        let now = SystemTime::now();
        let t = addr("//live:t");
        let partial = root(&engine).join(addr_key(&t));
        std::fs::create_dir_all(&partial).expect("mkdir");
        std::fs::write(partial.join("log.txt"), b"x").expect("log");
        set_mtime(&partial, now - 2 * LITTER_MIN_AGE);
        let _hook = on_gc_step(&engine, move |step, root| {
            if step == GcStep::Read {
                rename_in_slot(root, &addr("//live:t"), ms(now));
            }
        });
        let stats = sweep(&engine, 7 * DAY, now).await;
        assert_eq!(
            engine.failure_slots().read(&t).map(|m| m.failed_at),
            Some(ms(now)),
            "gc removed the slot renamed over the litter: {stats:?}"
        );
        assert_eq!(
            stats,
            FailureGcStats {
                kept: 1,
                ..Default::default()
            }
        );
        assert_eq!(temp_entries(&root(&engine)), Vec::<String>::new());
    }

    /// Once its file is gone, a source file's slot is removed; an aged one
    /// goes whether or not the file exists.
    #[tokio::test]
    async fn gc_removes_file_slot_once_file_is_gone() {
        let (engine, dir) = engine();
        let now = SystemTime::now();
        std::fs::write(dir.path().join("BUILD"), "broken(").expect("BUILD");
        let root = root(&engine);
        let gone = write_test_file_slot(&root, "gone/BUILD", ms(now));
        let aged = write_test_file_slot(&root, "BUILD", ms(now - 8 * DAY));
        let stats = sweep(&engine, 7 * DAY, now).await;
        assert!(!gone.exists(), "{stats:?}");
        assert!(!aged.exists(), "{stats:?}");
        assert_eq!(stats.removed, 2, "{stats:?}");
        assert_eq!(stats.errored, 0, "{stats:?}");
    }
}
