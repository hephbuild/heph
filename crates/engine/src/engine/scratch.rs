//! Host-side handling of scratch references.
//!
//! A scratch cache is declared as a target (`driver = "scratch"`) and referenced
//! by addr from the targets that use it. The reference arrives as an [`Input`]
//! with `hashed: false, runtime: false`, marked by
//! [`SCRATCH_ANNOTATION`](hdriver_support::scratch::SCRATCH_ANNOTATION) — see that
//! module for why the settings travel on the declaration's spec rather than on
//! the edge.
//!
//! This module owns the part the engine must decide: **which declaration a
//! reference resolves to, and whether the set of them a target holds is
//! coherent**. Everything that gives a resolved reference an effect — the slot
//! store, mounting, locking, the lineage — builds on top of this.
//!
//! # Why validation is here and not in the driver
//!
//! A driver sees its own target's config and nothing else. The properties that
//! matter across a *set* of references — two of them wanting the same environment
//! variable, two of them mounting over each other — are only visible once each
//! addr has been resolved to a declaration, which is a host operation. Doing it
//! here also means every driver gets the checks, not just pluginexec.

use crate::engine::Engine;
use crate::engine::cache_credential::CacheNeed;
use crate::engine::driver::targetdef::Input;
use crate::engine::keyed_file_lock::{KeyedFileGuard, KeyedFileLock};
use crate::engine::request_state::RequestState;
use crate::engine::result_lock::LockBackend;
use crate::engine::scratch_store::head_dir;
use anyhow::Context as _;
use hbuiltins::pluginscratch::{Access, DRIVER_NAME, ScratchDef, parse_declaration};
use hcore::hasync::Cancellable;
use hmodel::htaddr::Addr;
use hplugin::driver::ScratchMount;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A reference resolved against its declaration: what the consuming target asked
/// for, plus everything the declaration says about the cache.
#[derive(Debug, Clone)]
pub struct ResolvedScratch {
    /// The declaring target.
    pub addr: Addr,
    /// The declaration's settings.
    pub def: ScratchDef,
}

impl ResolvedScratch {
    /// Stable id for this cache's storage slot.
    ///
    /// The identity is `(addr, version)` — see
    /// `docs/SCRATCH.md`, "Identity", for what is deliberately *absent*: `path`, `env`,
    /// `access`, `remote` and `max_size` are all policy about how a cache is used
    /// rather than what is in it, and changing one must not throw the contents
    /// away.
    ///
    /// `SLOT_FORMAT` is folded in so a layout change orphans old slots instead of
    /// misreading them. Bump it whenever the on-disk shape changes.
    pub fn slot(&self) -> String {
        use std::hash::{Hash as _, Hasher as _};
        /// On-disk layout version for a slot directory.
        const SLOT_FORMAT: u32 = 1;

        // Addr and `version`, and nothing else. heph contributes no dimension of
        // its own: what a cache's contents depend on is the author's statement,
        // not heph's guess. A closed enum over the host's os/arch — the obvious
        // alternative — cannot express a toolchain release, a target triple or a
        // set of build tags, and for a cross-compiled toolchain it would key on
        // the *host* while the contents depend on the *target*.
        //
        // `heph.core.os()` and `heph.core.arch()` are Starlark builtins, so a
        // host-specific cache says so in userland; an empty `version` means
        // portable.
        let mut h = xxhash_rust::xxh3::Xxh3Default::new();
        SLOT_FORMAT.hash(&mut h);
        self.addr.format().hash(&mut h);
        self.def.version.hash(&mut h);
        format!("{:016x}", h.finish())
    }
}

/// The per-slot cross-process lock guarding a scratch directory.
///
/// A [`KeyedFileLock`] rather than the transformable lock `result_lock` uses: a
/// scratch is only ever taken for read (`access = "shared"`) or write
/// (`access = "exclusive"`) and never upgraded mid-run, so the extra machinery
/// would buy nothing.
///
/// Its files are `<home>/lock/scratch/<slot>.scratch.lock`: mutually exclusive
/// across processes on the same machine — which is the point, since two `heph`
/// invocations share one slot directory.
pub struct ScratchLock(KeyedFileLock);

/// An opaque RAII guard on a slot. Held for the target's execute and dropped
/// after; the concrete guard type is erased because a target may hold a mix of
/// read and write guards and this code only ever holds and drops them.
pub type ScratchGuard = KeyedFileGuard;

impl ScratchLock {
    pub fn new(backend: LockBackend, dir: PathBuf) -> Self {
        Self(KeyedFileLock::new(backend, dir, ".scratch.lock"))
    }

    /// Acquire the guard `access` calls for, waiting until available. An
    /// exclusive holder stamps its pid, for [`holder_pid`](Self::holder_pid).
    pub(crate) async fn acquire(
        &self,
        slot: String,
        access: Access,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ScratchGuard> {
        match access {
            Access::Shared => self.0.read(slot, ctoken).await,
            Access::Exclusive => self.0.write_stamped(slot, ctoken).await,
        }
    }

    /// A process holding `slot` exclusively right now, when one can be named.
    ///
    /// Best-effort by nature, and in exactly the two ways the result lock's
    /// probe is: it is a snapshot (the holder may release the instant after),
    /// and a pid is a hint for a human, never something the engine acts on.
    ///
    /// `None` for a slot held by *readers*: `flock(2)` shared holders are not
    /// stamped and `FLock::is_path_held` reports them as unheld. That leaves the
    /// case worth naming — one `exclusive` consumer, very often in another
    /// `heph` process, blocking everyone else — which is the whole reason a
    /// waiter cannot answer this question by looking inward.
    ///
    /// Our own pid is never named: many targets sharing one `exclusive` cache is
    /// the dominant shape, and the fix for that is the `access` on the
    /// declaration, not a rogue process.
    fn holder_pid(&self, slot: &str) -> Option<u32> {
        self.0.holder_pid(slot)
    }
}

/// What preparing a scratch directory actually did, as it rides to
/// `ScratchPrepareEnd`.
///
/// Ordered by how it reads to a user rather than by how the code reaches it:
/// [`Warm`](Prepared::Warm) is the happy path and everything else is a reason
/// this target is about to do more work than it did last time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Prepared {
    /// The lineage was already there. Nothing was copied or fetched.
    Warm,
    /// Cold in this scope, so it was copied from a fallback scope.
    Seeded,
    /// Cold, and nothing local or remote to warm it from.
    Cold,
    /// Cold locally, restored from the remote store.
    Pulled,
    /// Over its declared `max_size`, so it was dropped whole and starts cold.
    DroppedOverMax,
    /// `--no-scratch`: a throwaway directory, deliberately empty.
    Audit,
}

impl Prepared {
    /// The wire spelling. Kept next to the variants so a new outcome cannot
    /// reach the event stream without being given a name a reader can act on.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Prepared::Warm => "warm",
            Prepared::Seeded => "seeded",
            Prepared::Cold => "cold",
            Prepared::Pulled => "pulled",
            Prepared::DroppedOverMax => "dropped_over_max",
            Prepared::Audit => "audit",
        }
    }
}

/// The outcome of one prepare, as it rides to `ScratchPrepareEnd`.
///
/// `prepared` is `None` until some step commits to an answer, which is what lets
/// a cancelled span be reported as interrupted rather than as a finished prepare.
#[derive(Debug, Clone, Default)]
struct PrepareOutcome {
    prepared: Option<Prepared>,
    /// Bytes pulled from the remote, when the outcome was `Pulled`.
    bytes: u64,
    /// The snapshot was restored somewhere other than where it was produced.
    path_mismatch: bool,
}

/// Wire spelling for a prepare that never reached an outcome — the span was
/// cancelled, almost always by a Ctrl-C during a long transfer.
const INTERRUPTED: &str = "interrupted";

/// Resolve which lineage to use, and seed it if it is new.
///
/// The behaviour is *try this branch, then fall back* — the current scope first,
/// then each configured `restore_scopes` entry in order. Returns the directory to
/// mount, always inside the **current** scope: a fallback is a place to copy
/// *from*, never a place to write to, and that asymmetry is the whole of the
/// isolation. A PR build cannot advance `master`'s cache, and a broken experiment
/// on a branch cannot corrupt the one you go back to.
///
/// Seeding is the only copy in this design. It happens once per (slot, scope) —
/// on the first build after a branch switch — and is measured against a cold
/// rebuild, not against nothing. `scratch.seedOnFork: false` turns it off for a
/// large slot on a filesystem without reflink, at the cost of every new branch
/// Drop a lineage that has outgrown its declaration's `max_size`.
///
/// Best-effort in both directions: an unparseable cap and a failed delete are
/// both a cache that is merely too big, never a failed build. The cap is parsed
/// per acquisition rather than at declaration time because it is a string on the
/// spec; `pluginscratch::parse_declaration` rejects a malformed one up front, so
/// reaching the `Err` arm here means a spec that bypassed it.
/// Returns whether the cache was dropped, so the caller can report that as the
/// prepare outcome — "your 12 GiB cache was deleted and this build runs cold" is
/// the single most consequential thing this module does, and it is not something
/// a user should have to find in a log at `info`.
async fn enforce_max_size(dir: &Path, max: Option<&str>, addr: &Addr) -> bool {
    let Some(max) = max else { return false };
    let cap = match hcore::units::parse_size(max) {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(%addr, max, error = %err, "ignoring unparseable scratch max_size");
            return false;
        }
    };
    let d = dir.to_path_buf();
    let (bytes, _) = hcore::blocking::run(move || crate::engine::scratch_store::measure(&d)).await;
    if bytes <= cap {
        return false;
    }
    tracing::info!(
        %addr, bytes, cap, dir = %dir.display(),
        "scratch cache exceeded max_size; dropping it whole",
    );
    let d = dir.to_path_buf();
    if let Err(err) = hcore::blocking::run(move || std::fs::remove_dir_all(&d)).await {
        // A cache that could not be dropped is a cache that is too big, which is
        // exactly the state we were already in. Nothing else is at risk.
        tracing::warn!(%addr, error = %err, "could not drop oversized scratch cache");
        return false;
    }
    true
}

/// starting cold.
async fn resolve_scope_dir(
    home: &Path,
    slot: &str,
    opts: &crate::engine::config::ScratchOptions,
    addr: &Addr,
) -> anyhow::Result<(PathBuf, Prepared)> {
    let own = head_dir(home, slot, &opts.scope);
    let exists = |p: PathBuf| async move {
        hcore::blocking::run(move || Ok::<bool, std::io::Error>(p.is_dir()))
            .await
            .unwrap_or(false)
    };

    if exists(own.clone()).await {
        return Ok((own, Prepared::Warm));
    }

    // Cold in this lineage. Seed from the first fallback that has anything, so a
    // branch switch costs a copy rather than a rebuild.
    if opts.seed_on_fork {
        for fallback in &opts.restore_scopes {
            if *fallback == opts.scope {
                continue;
            }
            let from = head_dir(home, slot, fallback);
            if !exists(from.clone()).await {
                continue;
            }
            let (src, dst) = (from.clone(), own.clone());
            let seeded = hcore::blocking::run(move || copy_tree(&src, &dst)).await;
            match seeded {
                Ok(()) => {
                    tracing::debug!(
                        %addr, slot, from = %from.display(), to = %own.display(),
                        "seeded scratch from fallback scope",
                    );
                    return Ok((own, Prepared::Seeded));
                }
                // A failed seed is a cold cache, never a failed build: by the
                // scratch contract, losing one is a slowdown and nothing more.
                // Leave no partial tree behind for the next run to mistake for a
                // warm one.
                Err(err) => {
                    tracing::debug!(
                        %addr, slot, error = %format!("{err:#}"),
                        "could not seed scratch from fallback scope; starting cold",
                    );
                    let dead = own.clone();
                    drop(hcore::blocking::run(move || std::fs::remove_dir_all(&dead)).await);
                }
            }
        }
    }
    Ok((own, Prepared::Cold))
}

/// Recursively copy `src` to `dst`, following no symlinks out of the tree
/// ([`hcore::fsutil::copy_tree`]).
///
/// Deliberately plain: it has to be correct on every filesystem first.
/// Symlinks are recreated as symlinks rather than followed, so a slot that has
/// acquired a link to somewhere else does not silently duplicate that
/// somewhere else into the new scope; a fifo or socket left in a slot is
/// skipped.
fn copy_tree(src: &Path, dst: &Path) -> anyhow::Result<()> {
    hcore::fsutil::copy_tree(src, dst, |from, to| std::fs::copy(from, to).map(drop))
}

/// True when this input is a scratch reference rather than an ordinary dep.
pub(crate) fn is_scratch_input(input: &Input) -> bool {
    hdriver_support::scratch::is_scratch(&input.annotations)
}

/// Whether a run that mounts `slot` now would find it cold after the local
/// fallbacks, and so ask the remote for a snapshot. The same choice
/// [`resolve_scope_dir`] then `pull_if_cold` make, without seeding anything.
fn cold_after_local_seed(
    home: &Path,
    slot: &str,
    opts: &crate::engine::config::ScratchOptions,
) -> bool {
    let empty = |dir: &Path| std::fs::read_dir(dir).map_or(true, |mut d| d.next().is_none());
    let own = head_dir(home, slot, &opts.scope);
    if own.is_dir() {
        return empty(&own);
    }
    if !opts.seed_on_fork {
        return true;
    }
    opts.restore_scopes
        .iter()
        .filter(|scope| **scope != opts.scope)
        .map(|scope| head_dir(home, slot, scope))
        .find(|dir| dir.is_dir())
        .is_none_or(|dir| empty(&dir))
}

impl Engine {
    /// Whether `consumer`'s run would restore a scratch from a remote cache
    /// whose credential is not fetched yet: what makes a target that looks in
    /// no remote cache (`cache = False`, `--force`, an entrypoint) fetch it
    /// all the same, at its pre-lock point. By the time the run prepares its
    /// scratch it holds locks a fetch could wait on.
    ///
    /// A prediction, read with no slot lock held: another process can fill or
    /// drop the slot in between. Being wrong costs a fetch nobody needed, or
    /// a cold scratch, never a wrong build.
    ///
    /// Free for a target with no scratch, and when no readable cache waits on
    /// a credential.
    pub(crate) async fn wants_remote_scratch(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        consumer: &Addr,
        inputs: &[Input],
        no_scratch: bool,
    ) -> bool {
        // A hash-only request is nested in one that may hold locks, on a
        // graph of its own: nothing in it may wait on a fetch.
        if no_scratch
            || rs.hash_only()
            || !inputs.iter().any(is_scratch_input)
            || self
                .remote_caches()
                .credential_cells_for(CacheNeed::Read)
                .all(|cell| cell.enabled())
        {
            return false;
        }
        // What does not resolve is the run's to report.
        let Ok(resolved) = self.resolve_scratch(rs, consumer, inputs).await else {
            return false;
        };
        let slots: Vec<String> = resolved
            .iter()
            .filter(|r| r.def.remote)
            .map(ResolvedScratch::slot)
            .collect();
        if slots.is_empty() {
            return false;
        }
        let (home, opts) = (self.home.to_path_buf(), self.cfg.scratch.clone());
        hcore::blocking::run(move || {
            slots
                .iter()
                .any(|slot| cold_after_local_seed(&home, slot, &opts))
        })
        .await
    }

    /// Resolve every scratch reference on a def, and reject an incoherent set.
    ///
    /// Returns them in the order the target declared them, which is the order the
    /// locks are *not* taken in — lock ordering is by addr, deliberately, so two
    /// targets referencing the same pair in different orders cannot deadlock.
    ///
    /// Cheap on the overwhelmingly common path: a target with no scratch
    /// references returns immediately without resolving anything, and one with
    /// references pays a `get_spec` each — memoized per request, and never a
    /// `get_def`, because a declaration's config is all that is needed.
    pub(crate) async fn resolve_scratch(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        consumer: &Addr,
        inputs: &[Input],
    ) -> anyhow::Result<Vec<ResolvedScratch>> {
        let refs: Vec<&Input> = inputs.iter().filter(|i| is_scratch_input(i)).collect();
        if refs.is_empty() {
            return Ok(Vec::new());
        }

        let mut resolved = Vec::with_capacity(refs.len());
        for input in refs {
            let addr = input.r#ref.r#ref.clone();
            let spec = match Arc::clone(self).get_spec(rs.clone(), &addr).await {
                Ok(spec) => spec,
                Err(e) => {
                    return Err(rs
                        .missing_dep_or(
                            e,
                            &addr,
                            consumer,
                            crate::engine::expand::DeclaredIn::Own(input.origin),
                            || crate::engine::deferred::declared_origin(input),
                            |e| {
                                e.context(format!(
                                    "{consumer} references scratch {addr}, which does not resolve"
                                ))
                            },
                        )
                        .await);
                }
            };

            // A reference to the wrong kind of target is a BUILD-file mistake
            // that would otherwise surface much later as a mount that does
            // nothing. Name both ends: the author is looking at the consumer, and
            // the problem is the thing it named.
            if spec.driver != DRIVER_NAME {
                anyhow::bail!(
                    "{consumer} lists {addr} under `scratch`, but {addr} is a `{}` target — \
                     `scratch` takes addresses of `{DRIVER_NAME}` targets, which declare a cache \
                     directory. Did you mean to put it in `deps`?",
                    spec.driver
                );
            }

            let def = parse_declaration(&spec)
                .with_context(|| format!("{consumer} references scratch {addr}"))?;
            resolved.push(ResolvedScratch { addr, def });
        }

        check_env_collisions(consumer, &resolved)?;
        check_mount_overlaps(consumer, &resolved)?;
        Ok(resolved)
    }

    /// A throwaway directory standing in for a slot's head, for this run only.
    ///
    /// `--no-scratch` withholds *carried-over state*, not the cache itself: the
    /// target still gets a directory at the usual mount point, announced through
    /// the usual variable, locked the usual way. Only its contents start empty.
    ///
    /// Per **process**, not per target, so targets sharing a declaration still
    /// share a directory within the run and `access` still means what it says.
    /// Per process rather than per slot-lineage so a concurrent ordinary build
    /// cannot see it, and an audit cannot see that build's state.
    async fn scratch_audit_dir(self: &Arc<Self>, slot: &str) -> anyhow::Result<PathBuf> {
        let root = self
            .scratch_audit_ready
            .get_or_try_init(|| {
                let root = crate::engine::scratch_store::audit_root(&self.home);
                // One directory per engine, not per process: see
                // `audit_run_dir`. The counter is process-wide and only ever
                // increments, so two engines never collide.
                static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mine = crate::engine::scratch_store::audit_run_dir(
                    &self.home,
                    std::process::id(),
                    seq,
                );
                async move {
                    let m = mine.clone();
                    hcore::blocking::run(move || {
                        // A killed run cannot clean up after itself, so sweep
                        // any pid directory that is not a live process before
                        // creating ours.
                        crate::engine::scratch_store::sweep_dead_audit_dirs(&root);
                        std::fs::create_dir_all(&m)
                            .with_context(|| format!("create audit dir {}", m.display()))?;
                        anyhow::Ok(())
                    })
                    .await?;
                    anyhow::Ok(mine)
                }
            })
            .await?;
        Ok(root.join(slot).join("head"))
    }

    /// Take every slot lock this target needs, create the directories, and return
    /// the mounts to hand the driver.
    ///
    /// # Lock ordering
    ///
    /// Guards are acquired in **sorted slot order**, not the order the target
    /// declared its references. Two targets naming the same pair in opposite
    /// orders would otherwise deadlock, each holding what the other waits for;
    /// sorting is the standard fix and costs one `sort_unstable` on a list that is
    /// essentially always ≤ 2.
    ///
    /// # Where this sits in `execute`
    ///
    /// **After dependency resolution and credential acquisition, and before
    /// the worker permit.** Each part matters, and each mirrors a rule
    /// `execute` already follows:
    ///
    /// * After deps, because holding a slot across dep resolution has the same
    ///   shape as the diamond deadlock the worker permit is already ordered to
    ///   avoid — a dep needing the same slot could never get it.
    /// * After credentials, for the same reason: a credential's producer is a
    ///   build of its own, and it may declare the same slot.
    /// * Before the permit, like the approval gate, so a target queued on a
    ///   contended slot holds no worker. Since the lock is always taken first, no
    ///   permit holder is ever blocked on a slot, so a slot holder always
    ///   eventually gets a permit: the wait is bounded, not circular.
    pub(crate) async fn acquire_scratch(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        consumer: &Addr,
        resolved: &[ResolvedScratch],
        no_scratch: bool,
    ) -> anyhow::Result<(Vec<ScratchMount>, Vec<ScratchGuard>)> {
        if resolved.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }

        let mut ordered: Vec<(String, &ResolvedScratch)> =
            resolved.iter().map(|r| (r.slot(), r)).collect();
        ordered.sort_unstable_by(|a, b| a.0.cmp(&b.0));

        let consumer_str = consumer.format();
        let mut guards = Vec::with_capacity(ordered.len());
        let mut mounts = Vec::with_capacity(ordered.len());
        for (slot, r) in ordered {
            let guard = self
                .acquire_slot_with_notice(rs, &consumer_str, &slot, r)
                .await
                .with_context(|| format!("acquire scratch lock for {}", r.addr))?;
            guards.push(guard);

            // Resolved, created and warmed under the guard, so two processes
            // racing a cold lineage cannot both decide it is absent and seed it
            // twice. Every step in there is idempotent, which is what makes the
            // shared-access case safe.
            //
            // Wrapped in one span rather than instrumented step by step: the
            // steps share a guard, run in a fixed order, and a user cannot act
            // on them separately. What they *can* act on is the outcome, which
            // is why the detail rides on the end of the span.
            let (dir, prepared) = self
                .prepare_scratch_dir(rs, &consumer_str, &slot, r, no_scratch)
                .await
                .with_context(|| format!("prepare scratch dir for {}", r.addr))?;

            tracing::debug!(
                addr = %consumer_str, scratch = %r.addr, slot,
                outcome = prepared.as_str(), dir = %dir.display(),
                "prepared scratch directory",
            );

            // Record what this slot came from, so the store can describe itself
            // without resolving the graph (see `scratch_store`). Idempotent and
            // best-effort: it is a diagnostic, not part of the build.
            crate::engine::scratch_store::write_slot_meta(
                &self.home,
                &slot,
                &crate::engine::scratch_store::SlotMeta {
                    format: 1,
                    addr: r.addr.format(),
                    path: r.def.path.clone(),
                    env: r.def.env.clone(),
                    access: r.def.access.as_str().to_string(),
                    version: r.def.version.clone(),
                    remote: r.def.remote,
                },
            );

            mounts.push(ScratchMount {
                addr: r.addr.clone(),
                path: r.def.path.clone(),
                env: r.def.env.clone(),
                dir,
            });
        }
        Ok((mounts, guards))
    }
}

/// How long a scratch slot may be contended before the wait is announced.
///
/// The same five seconds the result lock uses, and for the same reason: below
/// it, contention is normal scheduling and a notice would be noise; above it,
/// the user is waiting and deserves to know what for.
#[cfg(not(test))]
const SCRATCH_LOCK_NOTICE: std::time::Duration = std::time::Duration::from_secs(5);

/// Shortened under `cfg(test)` so the contended path can be exercised without
/// putting a five-second sleep in a suite that runs on every push. The gate
/// itself — that an immediate acquire stays silent and a blocked one does not —
/// is what the tests assert; the threshold is a product decision, fixed above.
#[cfg(test)]
const SCRATCH_LOCK_NOTICE: std::time::Duration = std::time::Duration::from_millis(50);

impl Engine {
    /// Acquire one slot, announcing the wait if it outlasts
    /// [`SCRATCH_LOCK_NOTICE`]. The notice is informational; the wait continues
    /// until the slot is acquired or the request is cancelled.
    ///
    /// Gated on the threshold rather than emitted unconditionally because an
    /// uncontended acquire is the overwhelmingly common case and must stay
    /// silent — hundreds of targets sharing one cache would otherwise emit two
    /// events each saying only "nothing was wrong".
    async fn acquire_slot_with_notice(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        consumer: &str,
        slot: &str,
        r: &ResolvedScratch,
    ) -> anyhow::Result<ScratchGuard> {
        let lock_fut = self
            .scratch_lock
            .acquire(slot.to_string(), r.def.access, rs.ctoken());
        tokio::pin!(lock_fut);

        match tokio::time::timeout(SCRATCH_LOCK_NOTICE, &mut lock_fut).await {
            Ok(res) => res,
            Err(_elapsed) => {
                // Probed only once the wait is already known to be long, so the
                // common path never pays for the filesystem check.
                let holder_pid = self.scratch_lock.holder_pid(slot);
                let (addr, scratch) = (consumer.to_string(), r.addr.format());
                let end = (addr.clone(), scratch.clone());
                crate::engine::event::emit_scope(
                    rs,
                    crate::engine::event::BuildEventKind::ScratchLockWaitStart {
                        addr,
                        scratch,
                        access: r.def.access.as_str().to_string(),
                        holder_pid,
                    },
                    move |_| crate::engine::event::BuildEventKind::ScratchLockWaitEnd {
                        addr: end.0,
                        scratch: end.1,
                    },
                    async { (&mut lock_fut).await },
                )
                .await
            }
        }
    }
}

impl Engine {
    /// Seed a locally-cold lineage from the remote, if there is anything to seed
    /// from.
    ///
    /// Never fails a build. A remote that is down, a head that will not decode, a
    /// transfer that dies halfway — every one of them means "cold", which by the
    /// scratch contract is a slowdown and nothing more. A partial unpack is
    /// cleared rather than left for the next run to mistake for a warm cache.
    /// `Some((bytes, path_mismatch))` when a snapshot was actually restored;
    /// `None` when the lineage was already warm, there was nothing to pull, or
    /// the pull failed — all three of which mean "cold", which by the scratch
    /// contract is a slowdown and nothing more.
    async fn pull_if_cold(&self, slot: &str, dir: &Path, addr: &Addr) -> Option<(u64, bool)> {
        // Unreadable counts as cold: if the directory cannot be listed, nothing
        // useful is in it either way.
        let cold = std::fs::read_dir(dir).map_or(true, |mut d| d.next().is_none());
        if !cold {
            return None;
        }
        let opts = &self.cfg.scratch;
        let head = self
            .scratch_remote_head(slot, &opts.scope, &opts.restore_scopes)
            .await?;

        match self.scratch_pull(&head, dir).await {
            Ok(bytes) => {
                // A cache whose entries embed absolute paths restores fine at a
                // different path and is then inert — present, and useless, which
                // looks exactly like a hit. Naming both paths is what makes that
                // diagnosable rather than mysterious.
                //
                // At `warn`, not `debug`: this is the most expensive failure in
                // the module. The transfer reported success, the bytes are
                // already spent, and every future run still builds cold — with
                // nothing anywhere else in the stream to distinguish it from a
                // hit. It also rides out on `ScratchPrepareEnd::path_mismatch`,
                // so a machine reader does not have to scrape this line.
                let path_mismatch = head.meta.produced_at != dir.to_string_lossy();
                if path_mismatch {
                    tracing::warn!(
                        %addr, produced_at = %head.meta.produced_at, restored_at = %dir.display(),
                        "scratch snapshot restored at a different path than it was produced at; \
                         a path-sensitive cache will be inert. \
                         See `heph tool scratch head` for what was restored",
                    );
                }
                tracing::debug!(
                    %addr, slot, scope = %head.meta.scope, generation = head.meta.generation, bytes,
                    "pulled scratch snapshot",
                );
                crate::engine::scratch_remote::write_local_meta(
                    &self.home,
                    slot,
                    &opts.scope,
                    &head.meta,
                );
                Some((bytes, path_mismatch))
            }
            Err(err) => {
                tracing::debug!(%addr, slot, error = %err, "could not pull scratch snapshot");
                let dead = dir.to_path_buf();
                drop(hcore::blocking::run(move || std::fs::remove_dir_all(&dead)).await);
                drop(std::fs::create_dir_all(dir));
                None
            }
        }
    }
}

impl Engine {
    /// Everything done under a held slot guard: resolve the lineage, seed it,
    /// create the directory, and pull from the remote when it is still cold.
    /// Returns the directory and what preparing it did.
    ///
    /// Emitted as a span unconditionally rather than past a threshold, unlike
    /// the lock wait. It runs only on an execute — a fully cached run emits
    /// none of these — and the renderer already drops sub-second spans, so the
    /// warm case costs two events and shows nothing.
    async fn prepare_scratch_dir(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        consumer: &str,
        slot: &str,
        r: &ResolvedScratch,
        no_scratch: bool,
    ) -> anyhow::Result<(PathBuf, Prepared)> {
        // The outcome, shared between the span body and the closure that builds
        // the end event: `emit_scope`'s `make_end` is `'static` and cannot borrow
        // anything the body computed, so the two meet here.
        //
        // Seeded `None`, not `Cold`. `make_end` also fires when the body future
        // is *dropped* — a Ctrl-C mid-pull — and a seed of `Cold` would report
        // that interrupted transfer as a completed prepare that found nothing to
        // restore, which is a different and reassuring claim.
        let cell = Arc::new(parking_lot::Mutex::new(PrepareOutcome::default()));

        let (addr, scratch) = (consumer.to_string(), r.addr.format());
        let end = (addr.clone(), scratch.clone(), Arc::clone(&cell));
        crate::engine::event::emit_scope(
            rs,
            crate::engine::event::BuildEventKind::ScratchPrepareStart { addr, scratch },
            move |error| {
                let out = end.2.lock().clone();
                crate::engine::event::BuildEventKind::ScratchPrepareEnd {
                    addr: end.0,
                    scratch: end.1,
                    outcome: out
                        .prepared
                        .map_or(INTERRUPTED, Prepared::as_str)
                        .to_string(),
                    bytes: out.bytes,
                    path_mismatch: out.path_mismatch,
                    error: error.map(crate::engine::event::ErrorDetail::into_message),
                }
            },
            async {
                // The audit (`--no-scratch`) takes the other branch: everything
                // is set up exactly as normal — resolved, locked, created,
                // mounted, announced through the env var — and only the
                // *carried-over state* is withheld. That is what makes it an
                // audit of the contract rather than of the target's shell: "the
                // same outputs from a cold cache", not "survives having its
                // cache ripped out".
                let dir = if !no_scratch {
                    let (dir, prepared) =
                        resolve_scope_dir(&self.home, slot, &self.cfg.scratch, &r.addr)
                            .await
                            .with_context(|| format!("resolve scratch lineage for {}", r.addr))?;
                    cell.lock().prepared = Some(prepared);
                    dir
                } else {
                    cell.lock().prepared = Some(Prepared::Audit);
                    self.scratch_audit_dir(slot)
                        .await
                        .with_context(|| format!("audit scratch dir for {}", r.addr))?
                };

                // Over its declared cap? Drop it whole and start cold.
                //
                // Whole, not trimmed, because heph does not know which of a
                // foreign tool's entries are hot — evicting a guess would
                // degrade the cache while claiming to manage it. Dropping is
                // honest and self-correcting: the next run refills it.
                //
                // Before the `create_dir_all` below, not after: dropping removes
                // the directory itself, and a consumer whose env var points at a
                // path that does not exist fails at its first write rather than
                // starting cold.
                //
                // Skipped for an audit: that directory is fresh by construction,
                // so there is nothing over a cap and nothing to drop.
                let dropped =
                    !no_scratch && enforce_max_size(&dir, r.def.max_size.as_deref(), &r.addr).await;
                if dropped {
                    cell.lock().prepared = Some(Prepared::DroppedOverMax);
                }

                let d = dir.clone();
                hcore::blocking::run(move || std::fs::create_dir_all(&d))
                    .await
                    .with_context(|| format!("create scratch dir {dir:?} for {}", r.addr))?;

                // Still cold after the local fallbacks? Try the remote lineage.
                // This is the CI case and the reason `remote` exists: a fresh
                // runner is cold in every lineage, so without it every job
                // starts from nothing.
                //
                // Pull is automatic — and safe to be, because it is read-only,
                // costs one list plus one fetch, and every way it can fail
                // degrades to a cold build. Publishing is the opposite on all
                // three counts and is therefore a command
                // (`heph tool scratch push`), never a side effect of building.
                // Not after a cap drop, and this is the whole reason `dropped`
                // is threaded down here. The pull would see the freshly-emptied
                // directory, decide it is cold, and fetch back the very snapshot
                // that was just judged too big — so every run would drop,
                // re-pull and drop again, paying the egress forever while
                // reporting `pulled` and never once surfacing the drop.
                if r.def.remote
                    && !no_scratch
                    && !dropped
                    && let Some((bytes, path_mismatch)) =
                        self.pull_if_cold(slot, &dir, &r.addr).await
                {
                    *cell.lock() = PrepareOutcome {
                        prepared: Some(Prepared::Pulled),
                        bytes,
                        path_mismatch,
                    };
                }

                let prepared = cell.lock().prepared.unwrap_or(Prepared::Cold);
                anyhow::Ok((dir, prepared))
            },
        )
        .await
    }
}

/// Reject two references that would claim the same environment variable.
///
/// The default name is derived from the target *name* alone (so packages do not
/// disambiguate it) through a deliberately lossy sanitizer, which makes
/// `//a:go-cache` and `//b:go.cache` collide — and an explicit `env` on two
/// declarations collides outright. Either way one of two real caches becomes
/// unreachable, silently, which is exactly the failure worth spending an error
/// on. The fix is on a *declaration*, not here, because the reference configures
/// nothing.
fn check_env_collisions(consumer: &Addr, resolved: &[ResolvedScratch]) -> anyhow::Result<()> {
    for (i, a) in resolved.iter().enumerate() {
        for b in resolved.iter().skip(i + 1) {
            if a.def.env == b.def.env {
                anyhow::bail!(
                    "{consumer} references two scratches that both set `{}`: {} and {}. One \
                     would shadow the other, so neither is safe to mount. Set an explicit `env` \
                     on one of those declarations.",
                    a.def.env,
                    a.addr,
                    b.addr
                );
            }
        }
    }
    Ok(())
}

/// Reject two references whose mount points overlap.
///
/// Mounting one scratch inside another means the outer one's directory contains a
/// symlink to the inner, so whatever writes the outer cache also writes into the
/// inner — two caches, one set of bytes, with lifetimes and eviction policies that
/// disagree. Equal paths are the degenerate case of the same thing.
fn check_mount_overlaps(consumer: &Addr, resolved: &[ResolvedScratch]) -> anyhow::Result<()> {
    for (i, a) in resolved.iter().enumerate() {
        for b in resolved.iter().skip(i + 1) {
            // An env-var-only cache is never placed in the tree, so it cannot
            // overlap anything — `paths_overlap` defines an empty path as
            // colliding with nothing, so this needs no guard of its own.
            if hcore::paths::paths_overlap(&a.def.path, &b.def.path) {
                anyhow::bail!(
                    "{consumer} references two scratches whose mount points overlap: {} at {:?} \
                     and {} at {:?}. One cache would be written through the other; give them \
                     disjoint paths.",
                    a.addr,
                    a.def.path,
                    b.addr,
                    b.def.path
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    use crate::engine::config::ScratchOptions;
    use hmodel::htpkg::PkgBuf;

    fn addr() -> Addr {
        Addr::new(PkgBuf::from("build"), "c".to_string(), Default::default())
    }

    fn opts(scope: &str, fallbacks: &[&str], seed: bool) -> ScratchOptions {
        ScratchOptions {
            scope: scope.to_string(),
            restore_scopes: fallbacks.iter().map(|s| s.to_string()).collect(),
            seed_on_fork: seed,
        }
    }

    /// Two lineages of one slot are two directories. Without this, "branch
    /// isolation" is a word rather than a behaviour.
    #[test]
    fn scopes_are_separate_directories() {
        let home = Path::new("/h");
        assert_ne!(
            head_dir(home, "abc", "master"),
            head_dir(home, "abc", "feat")
        );
        assert_eq!(
            head_dir(home, "abc", "master"),
            head_dir(home, "abc", "master")
        );
    }

    /// A branch name with a `/` must not nest an extra level, or two branches
    /// collide the moment one is a path prefix of another.
    #[test]
    fn a_slash_in_a_branch_name_stays_one_component() {
        let d = head_dir(Path::new("/h"), "abc", "feature/x");
        let comps: Vec<_> = d.components().collect();
        assert_eq!(
            comps.len(),
            6,
            "/h + scratch + abc + <scope> + head is 5 components plus root, got {d:?}"
        );
        assert!(!d.to_string_lossy().contains("feature/x"), "{d:?}");
    }

    /// The empty scope is still a directory name — it is the default (one shared
    /// lineage), so it cannot resolve to the slot dir itself.
    #[test]
    fn the_empty_scope_has_a_directory_of_its_own() {
        let d = head_dir(Path::new("/h"), "abc", "");
        assert!(d.ends_with("head"));
        assert!(d.to_string_lossy().contains("/abc/_/"), "{d:?}");
    }

    #[tokio::test]
    async fn a_cold_lineage_with_no_fallback_resolves_to_its_own_empty_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (got, prepared) = resolve_scope_dir(tmp.path(), "s", &opts("feat", &[], true), &addr())
            .await
            .expect("resolve");
        assert_eq!(got, head_dir(tmp.path(), "s", "feat"));
        assert_eq!(prepared, Prepared::Cold);
    }

    /// The branch-switch story: `master` is warm, `feat` has never been built, so
    /// `feat` starts from a copy of `master` rather than from nothing.
    #[tokio::test]
    async fn a_new_scope_seeds_from_its_fallback() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let master = head_dir(tmp.path(), "s", "master");
        std::fs::create_dir_all(master.join("sub")).expect("mkdir");
        std::fs::write(master.join("sub").join("f"), b"warm").expect("write");

        let (got, prepared) =
            resolve_scope_dir(tmp.path(), "s", &opts("feat", &["master"], true), &addr())
                .await
                .expect("resolve");

        assert_eq!(got, head_dir(tmp.path(), "s", "feat"));
        assert_eq!(
            std::fs::read(got.join("sub").join("f")).expect("read seeded"),
            b"warm"
        );
        // The copy is the reason this build is slower than the last one, so it
        // has to be reportable and not merely correct.
        assert_eq!(prepared, Prepared::Seeded);
    }

    /// Writes land in the branch's own lineage. A PR build must not be able to
    /// advance the cache its base builds from.
    #[tokio::test]
    async fn seeding_leaves_the_fallback_untouched() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let master = head_dir(tmp.path(), "s", "master");
        std::fs::create_dir_all(&master).expect("mkdir");
        std::fs::write(master.join("f"), b"base").expect("write");

        let (got, _) =
            resolve_scope_dir(tmp.path(), "s", &opts("feat", &["master"], true), &addr())
                .await
                .expect("resolve");
        std::fs::write(got.join("f"), b"branch work").expect("write");

        assert_eq!(std::fs::read(master.join("f")).expect("read"), b"base");
    }

    #[tokio::test]
    async fn seed_on_fork_off_starts_cold() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let master = head_dir(tmp.path(), "s", "master");
        std::fs::create_dir_all(&master).expect("mkdir");
        std::fs::write(master.join("f"), b"warm").expect("write");

        let (got, prepared) =
            resolve_scope_dir(tmp.path(), "s", &opts("feat", &["master"], false), &addr())
                .await
                .expect("resolve");
        assert!(!got.join("f").exists(), "must not have seeded");
        assert_eq!(prepared, Prepared::Cold);
    }

    /// The prediction a target's pre-lock point makes, against what preparing
    /// the scratch then finds: they must agree in every shape of the store.
    #[tokio::test]
    async fn the_cold_prediction_agrees_with_the_prepared_directory() {
        // `None`: no directory; `Some(false)`: an empty one; `Some(true)`: warm.
        let shapes = [None, Some(false), Some(true)];
        for seed in [true, false] {
            for own in shapes {
                for near in shapes {
                    for far in shapes {
                        let home = tempfile::tempdir().expect("tempdir");
                        for (scope, shape) in [("pr", own), ("near", near), ("far", far)] {
                            let Some(warm) = shape else { continue };
                            let dir = head_dir(home.path(), "s1", scope);
                            std::fs::create_dir_all(&dir).expect("mkdir");
                            if warm {
                                std::fs::write(dir.join("f"), b"x").expect("write");
                            }
                        }
                        let o = opts("pr", &["pr", "near", "far"], seed);
                        let predicted = cold_after_local_seed(home.path(), "s1", &o);
                        let (dir, _) = resolve_scope_dir(home.path(), "s1", &o, &addr())
                            .await
                            .expect("resolve");
                        let cold = std::fs::read_dir(&dir).map_or(true, |mut d| d.next().is_none());
                        assert_eq!(
                            predicted, cold,
                            "seed={seed} own={own:?} near={near:?} far={far:?}"
                        );
                    }
                }
            }
        }
    }

    /// An already-warm lineage is used as-is; nothing re-seeds over live work.
    #[tokio::test]
    async fn a_warm_scope_is_never_reseeded() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for (scope, body) in [("master", b"base".as_slice()), ("feat", b"mine".as_slice())] {
            let d = head_dir(tmp.path(), "s", scope);
            std::fs::create_dir_all(&d).expect("mkdir");
            std::fs::write(d.join("f"), body).expect("write");
        }
        let (got, prepared) =
            resolve_scope_dir(tmp.path(), "s", &opts("feat", &["master"], true), &addr())
                .await
                .expect("resolve");
        assert_eq!(std::fs::read(got.join("f")).expect("read"), b"mine");
        assert_eq!(prepared, Prepared::Warm);
    }

    /// Fallbacks are ordered, so a three-level convention works without
    /// special-casing — and an entry naming a lineage that never existed is
    /// skipped rather than erroring.
    #[tokio::test]
    async fn fallbacks_are_tried_in_order_and_missing_ones_are_skipped() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let develop = head_dir(tmp.path(), "s", "develop");
        std::fs::create_dir_all(&develop).expect("mkdir");
        std::fs::write(develop.join("f"), b"develop").expect("write");

        let (got, prepared) = resolve_scope_dir(
            tmp.path(),
            "s",
            &opts("feat", &["nonexistent", "develop", "master"], true),
            &addr(),
        )
        .await
        .expect("resolve");
        assert_eq!(std::fs::read(got.join("f")).expect("read"), b"develop");
        assert_eq!(prepared, Prepared::Seeded);
    }

    /// A slot listing its own scope as a fallback must not try to seed from
    /// itself — that is a no-op at best and a self-copy at worst.
    #[tokio::test]
    async fn a_scope_does_not_seed_from_itself() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (got, prepared) =
            resolve_scope_dir(tmp.path(), "s", &opts("feat", &["feat"], true), &addr())
                .await
                .expect("resolve");
        assert_eq!(got, head_dir(tmp.path(), "s", "feat"));
        assert_eq!(prepared, Prepared::Cold, "a self-seed is not a seed");
    }

    #[test]
    fn copy_tree_recreates_symlinks_rather_than_following_them() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (src, dst) = (tmp.path().join("a"), tmp.path().join("b"));
        std::fs::create_dir_all(src.join("d")).expect("mkdir");
        std::fs::write(src.join("d").join("f"), b"x").expect("write");
        std::os::unix::fs::symlink("/somewhere/else", src.join("link")).expect("symlink");

        copy_tree(&src, &dst).expect("copy");

        assert_eq!(std::fs::read(dst.join("d").join("f")).expect("read"), b"x");
        let md = std::fs::symlink_metadata(dst.join("link")).expect("stat");
        assert!(md.file_type().is_symlink(), "must stay a symlink");
        assert_eq!(
            std::fs::read_link(dst.join("link")).expect("readlink"),
            Path::new("/somewhere/else")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmodel::htpkg::PkgBuf;

    fn addr(name: &str) -> Addr {
        Addr::new(PkgBuf::from("build"), name.to_string(), Default::default())
    }

    fn res(name: &str, env: &str, path: &str) -> ResolvedScratch {
        ResolvedScratch {
            addr: addr(name),
            def: ScratchDef {
                path: path.to_string(),
                env: env.to_string(),
                access: hbuiltins::pluginscratch::Access::Exclusive,
                version: String::new(),
                remote: false,
                max_size: None,
            },
        }
    }

    #[test]
    fn distinct_envs_and_paths_are_fine() {
        let r = [res("a", "A", "ca"), res("b", "B", "cb")];
        check_env_collisions(&addr("c"), &r).expect("no env collision");
        check_mount_overlaps(&addr("c"), &r).expect("no overlap");
    }

    #[test]
    fn two_scratches_claiming_one_variable_name_both_declarations() {
        let r = [res("a", "GOCACHE", "ca"), res("b", "GOCACHE", "cb")];
        let err = check_env_collisions(&addr("c"), &r).expect_err("collision must fail");
        let msg = format!("{err:#}");
        assert!(msg.contains("GOCACHE"), "{msg}");
        assert!(
            msg.contains("//build:a") && msg.contains("//build:b"),
            "{msg}"
        );
        // The fix is on a declaration; say so, because the author is looking at
        // the consumer and there is nothing to change there.
        assert!(msg.contains("declarations"), "{msg}");
    }

    #[test]
    fn a_mount_nested_inside_another_is_rejected() {
        let r = [res("a", "A", ".cache"), res("b", "B", ".cache/go")];
        let err = check_mount_overlaps(&addr("c"), &r).expect_err("nesting must fail");
        assert!(format!("{err:#}").contains("overlap"));
    }

    #[test]
    fn identical_mounts_are_rejected_however_they_are_spelled() {
        for (x, y) in [("c", "c"), ("c", "./c"), ("c/", "c"), ("a/b", "a/./b")] {
            let r = [res("a", "A", x), res("b", "B", y)];
            check_mount_overlaps(&addr("c"), &r)
                .expect_err(&format!("{x:?} vs {y:?} must collide"));
        }
    }

    /// A string `starts_with` would call these an overlap and emit an error the
    /// author cannot act on, because there is nothing wrong.
    #[test]
    fn a_shared_name_prefix_is_not_an_overlap() {
        for (x, y) in [
            (".cache/go", ".cache/golang"),
            ("build", "buildkit"),
            ("a/bc", "a/bcd"),
        ] {
            let r = [res("a", "A", x), res("b", "B", y)];
            check_mount_overlaps(&addr("c"), &r)
                .unwrap_or_else(|e| panic!("{x:?} vs {y:?} must not collide: {e:#}"));
        }
    }

    #[test]
    fn sibling_paths_do_not_overlap() {
        assert!(!hcore::paths::paths_overlap("a/b", "a/c"));
        assert!(hcore::paths::paths_overlap("a", "a/b"));
        assert!(hcore::paths::paths_overlap("a/b", "a"));
    }

    /// Records every event a run emits, so a test can assert on the stream the
    /// TUI, the GHA hook and the stall watchdog all actually consume.
    #[derive(Default)]
    struct Rec {
        seen: parking_lot::Mutex<Vec<crate::engine::event::BuildEventKind>>,
    }

    impl crate::engine::hook::Hook for Rec {
        fn name(&self) -> String {
            "rec".into()
        }
        fn on_event(&self, ev: &hcore::events::BuildEvent) {
            self.seen.lock().push(ev.kind.clone());
        }
        fn on_close(&self) {}
    }

    /// An engine over `root` with a recording hook attached.
    fn recording_engine(root: &Path) -> (Arc<Engine>, Arc<Rec>) {
        let mut e = Engine::new(crate::engine::Config {
            parallelism: None,
            ..crate::engine::Config::for_tests(root)
        })
        .expect("engine");
        let rec = Arc::new(Rec::default());
        e.register_hook(Arc::clone(&rec) as Arc<dyn crate::engine::hook::Hook>)
            .expect("register hook");
        (Arc::new(e), rec)
    }

    fn resolved(access: Access) -> ResolvedScratch {
        ResolvedScratch {
            addr: addr("c"),
            def: ScratchDef {
                path: ".cache/x".into(),
                env: "C".into(),
                access,
                version: String::new(),
                remote: false,
                max_size: None,
            },
        }
    }

    /// The prepare span reaches the event stream with an outcome on it.
    ///
    /// This is what the stall watchdog counts as work and what the CI view turns
    /// into its one line; without the pair, a build warming a multi-GB cache
    /// looks idle to both.
    #[tokio::test]
    async fn preparing_a_scratch_emits_a_span_carrying_its_outcome() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let (engine, rec) = recording_engine(tmp.path());
        let rs = engine.new_state_with_events(true, None);
        let r = resolved(Access::Shared);

        let (_dir, prepared) = engine
            .prepare_scratch_dir(&rs, "//app:a", &r.slot(), &r, false)
            .await
            .expect("prepare");
        assert_eq!(prepared, Prepared::Cold, "nothing to warm from");

        let seen = rec.seen.lock();
        assert!(
            seen.iter().any(|k| matches!(
                k,
                crate::engine::event::BuildEventKind::ScratchPrepareStart { addr, scratch }
                    if addr == "//app:a" && scratch == &r.addr.format()
            )),
            "the start names both the consumer and the cache: {seen:?}",
        );
        let end = seen
            .iter()
            .find_map(|k| match k {
                crate::engine::event::BuildEventKind::ScratchPrepareEnd {
                    outcome, error, ..
                } => Some((outcome.clone(), error.clone())),
                _ => None,
            })
            .expect("an end event must close the span");
        assert_eq!(end, ("cold".to_string(), None));
    }

    /// A second run over a warm directory reports `warm`, so a consumer can tell
    /// "this build paid nothing" from "this build refilled the cache".
    #[tokio::test]
    async fn a_warm_lineage_reports_warm() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let (engine, _rec) = recording_engine(tmp.path());
        let rs = engine.new_state_with_events(true, None);
        let r = resolved(Access::Shared);

        let (dir, _) = engine
            .prepare_scratch_dir(&rs, "//app:a", &r.slot(), &r, false)
            .await
            .expect("first prepare");
        std::fs::write(dir.join("f"), b"warm").expect("write");

        let (_, prepared) = engine
            .prepare_scratch_dir(&rs, "//app:a", &r.slot(), &r, false)
            .await
            .expect("second prepare");
        assert_eq!(prepared, Prepared::Warm);
    }

    /// Dropping a cache for exceeding its cap is reported as an outcome, not
    /// only as a log line. It is the most consequential thing this module does —
    /// the next build runs cold — and a report that cannot see it cannot explain
    /// why.
    #[tokio::test]
    async fn dropping_an_oversized_cache_is_reported_as_an_outcome() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let (engine, _rec) = recording_engine(tmp.path());
        let rs = engine.new_state_with_events(true, None);
        let mut r = resolved(Access::Shared);
        r.def.max_size = Some("1B".into());

        let (dir, _) = engine
            .prepare_scratch_dir(&rs, "//app:a", &r.slot(), &r, false)
            .await
            .expect("first prepare");
        std::fs::write(dir.join("f"), vec![0u8; 4096]).expect("write");

        let (dir, prepared) = engine
            .prepare_scratch_dir(&rs, "//app:a", &r.slot(), &r, false)
            .await
            .expect("second prepare");
        assert_eq!(prepared, Prepared::DroppedOverMax);
        assert!(dir.is_dir(), "the directory is recreated, just empty");
        assert!(!dir.join("f").exists(), "the oversized contents are gone");
    }

    /// An audit is exempt from the cap: its directory is fresh by construction,
    /// so there is nothing over a cap and nothing to drop.
    #[tokio::test]
    async fn an_audit_is_not_subject_to_the_cap() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let (engine, _rec) = recording_engine(tmp.path());
        let rs = engine.new_state_with_events(true, None);
        let mut r = resolved(Access::Shared);
        r.def.max_size = Some("1B".into());

        let (_, prepared) = engine
            .prepare_scratch_dir(&rs, "//app:a", &r.slot(), &r, true)
            .await
            .expect("prepare");
        assert_eq!(prepared, Prepared::Audit);
    }

    /// `--no-scratch` is an audit, and says so on the stream. Without the
    /// outcome, a run with no cache reuse is indistinguishable from a broken
    /// cache — the report would read as an outage rather than a deliberate run.
    #[tokio::test]
    async fn the_audit_reports_itself_rather_than_looking_like_a_cold_cache() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let (engine, _rec) = recording_engine(tmp.path());
        let rs = engine.new_state_with_events(true, None);
        let r = resolved(Access::Shared);

        let (dir, prepared) = engine
            .prepare_scratch_dir(&rs, "//app:a", &r.slot(), &r, true)
            .await
            .expect("prepare");
        assert_eq!(prepared, Prepared::Audit);
        assert!(dir.is_dir(), "the audit still gets a real, empty directory");
    }

    /// A prepare cancelled mid-flight reports that it was interrupted, not that
    /// it completed and found nothing.
    ///
    /// `emit_scope`'s guard fires when the body future is *dropped* — Ctrl-C
    /// during a multi-GB pull — so the end event carries whatever the body had
    /// committed to. Reporting `cold` there would tell an operator the remote
    /// had nothing for them, which is both false and reassuring.
    ///
    /// The mid-flight park is *manufactured*, not hoped for. Every step of the
    /// prepare is a `hcore::blocking::run`, and a `spawn_blocking` job that
    /// finishes before its `JoinHandle` is first polled leaves that await
    /// ready — win that race at each step and the whole prepare completes in
    /// one poll, which is a cancellation of nothing. It flaked exactly that way
    /// on `linux/arm64`. So the test runs on a private runtime whose blocking
    /// pool is one thread, occupied for the duration: the pool is at its cap
    /// and FIFO, so the prepare's first job cannot start and the first poll is
    /// pending by construction.
    #[test]
    fn a_cancelled_prepare_is_not_reported_as_a_finished_one() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("test runtime");

        let (announce, started) = std::sync::mpsc::channel::<()>();
        let (release, held) = std::sync::mpsc::channel::<()>();
        rt.spawn_blocking(move || {
            announce.send(()).expect("the test is still waiting");
            let _ = held.recv();
        });
        started.recv().expect("the one blocking thread is occupied");

        let outcome = rt.block_on(async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let (engine, rec) = recording_engine(tmp.path());
            let rs = engine.new_state_with_events(true, None);
            let r = resolved(Access::Shared);

            // Poll once so the span opens and the end-guard arms, then drop the
            // future mid-flight — the shape a Ctrl-C produces. The poll parks on
            // the lineage probe, so nothing has committed to an outcome yet.
            let slot = r.slot();
            {
                let mut fut =
                    std::pin::pin!(engine.prepare_scratch_dir(&rs, "//app:a", &slot, &r, false));
                let waker = std::task::Waker::noop();
                let mut cx = std::task::Context::from_waker(waker);
                assert!(
                    std::future::Future::poll(fut.as_mut(), &mut cx).is_pending(),
                    "the prepare must still be in flight for this to be a cancellation",
                );
            }

            rec.seen
                .lock()
                .iter()
                .find_map(|k| match k {
                    crate::engine::event::BuildEventKind::ScratchPrepareEnd { outcome, .. } => {
                        Some(outcome.clone())
                    }
                    _ => None,
                })
                .expect("the span still closes when cancelled")
        });
        assert_eq!(outcome, INTERRUPTED);

        // Let the occupier go, so the runtime can be torn down.
        drop(release);
    }

    /// An uncontended acquire emits nothing.
    ///
    /// The notice is threshold-gated because the quiet case is overwhelmingly
    /// the common one: hundreds of targets sharing a cache would otherwise emit
    /// two events each saying "nothing was wrong".
    #[tokio::test]
    async fn an_uncontended_slot_emits_no_wait_notice() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let (engine, rec) = recording_engine(tmp.path());
        let rs = engine.new_state_with_events(true, None);
        let r = res("c", "C", ".cache/x");

        let guard = engine
            .acquire_slot_with_notice(&rs, "//app:a", &r.slot(), &r)
            .await
            .expect("acquire");
        drop(guard);

        assert!(
            !rec.seen.lock().iter().any(|k| matches!(
                k,
                crate::engine::event::BuildEventKind::ScratchLockWaitStart { .. }
            )),
            "an immediate acquire must stay silent",
        );
    }

    /// A slot that is genuinely held announces the wait, names the cache, and
    /// closes the span on acquire.
    ///
    /// This is the whole point: before it, a build serialized on a shared cache
    /// showed only an open `result` span — indistinguishable from a target
    /// queued for a worker — and neither the TUI nor the stall report could say
    /// what it was waiting for.
    #[tokio::test]
    async fn a_contended_slot_announces_the_wait_and_names_the_cache() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let (engine, rec) = recording_engine(tmp.path());
        let rs = engine.new_state_with_events(true, None);
        let r = res("c", "C", ".cache/x");
        let slot = r.slot();

        // Hold the slot, then race a second acquire past the notice threshold.
        let held = engine
            .acquire_slot_with_notice(&rs, "//app:holder", &slot, &r)
            .await
            .expect("first acquire");

        let waiter = {
            let (engine, rs, r, slot) = (
                Arc::clone(&engine),
                Arc::clone(&rs),
                r.clone(),
                slot.clone(),
            );
            tokio::spawn(async move {
                engine
                    .acquire_slot_with_notice(&rs, "//app:waiter", &slot, &r)
                    .await
                    .map(drop)
            })
        };

        tokio::time::sleep(SCRATCH_LOCK_NOTICE * 4).await;
        drop(held);
        waiter.await.expect("join").expect("second acquire");

        let seen = rec.seen.lock();
        assert!(
            seen.iter().any(|k| matches!(
                k,
                crate::engine::event::BuildEventKind::ScratchLockWaitStart {
                    addr, scratch, access, ..
                } if addr == "//app:waiter"
                    && scratch == &r.addr.format()
                    && access == "exclusive"
            )),
            "the blocked waiter must announce itself: {seen:?}",
        );
        assert!(
            seen.iter().any(|k| matches!(
                k,
                crate::engine::event::BuildEventKind::ScratchLockWaitEnd { addr, .. }
                    if addr == "//app:waiter"
            )),
            "the span must close on acquire, or the row never clears: {seen:?}",
        );
    }

    /// Contention *within* one process reports no holder pid.
    ///
    /// The stamp is this process's own, so naming it would point the reader at a
    /// rogue process when the fix is the `access` on the declaration. The
    /// renderer falls back to naming the access mode instead.
    #[tokio::test]
    async fn self_contention_names_no_holder_process() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let (engine, _rec) = recording_engine(tmp.path());
        let rs = engine.new_state_with_events(true, None);
        let r = res("c", "C", ".cache/x");
        let slot = r.slot();

        let held = engine
            .acquire_slot_with_notice(&rs, "//app:holder", &slot, &r)
            .await
            .expect("acquire");
        assert_eq!(
            engine.scratch_lock.holder_pid(&slot),
            None,
            "our own pid is not a useful holder to report",
        );
        drop(held);
    }

    /// Where a [`WedgedRemote`] stops answering.
    #[derive(Clone, Copy, Debug)]
    enum WedgeAt {
        /// Listing the lineage's heads.
        List,
        /// Reading a head's `.meta`.
        Meta,
        /// Opening the snapshot itself.
        Snapshot,
    }

    /// A remote that accepts requests and, from `at` on, never answers them —
    /// the shape of a cache behind a dead VPN, where a request is neither
    /// refused nor served.
    struct WedgedRemote {
        at: WedgeAt,
        meta: Vec<u8>,
    }

    #[async_trait::async_trait]
    impl crate::engine::remote_cache::stub::StreamStub for WedgedRemote {
        async fn open_read(
            &self,
            key: &str,
        ) -> anyhow::Result<Option<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>>> {
            match self.at {
                WedgeAt::Snapshot if key.ends_with(".meta") => {
                    Ok(Some(Box::pin(std::io::Cursor::new(self.meta.clone()))))
                }
                _ => std::future::pending().await,
            }
        }
        async fn open_write(
            &self,
            _key: &str,
        ) -> anyhow::Result<std::pin::Pin<Box<dyn tokio::io::AsyncWrite + Send>>> {
            anyhow::bail!("read-only")
        }
        async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
            std::future::pending().await
        }
        async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            match self.at {
                WedgeAt::List => std::future::pending().await,
                WedgeAt::Meta | WedgeAt::Snapshot => Ok(vec!["1.abc.meta".to_string()]),
            }
        }
    }

    /// A remote that has stopped answering costs a cold scratch, after a bounded
    /// wait — never a prepare that hangs while holding the slot.
    ///
    /// The prepare runs under the slot's lock, so a hung remote read here wedges
    /// every target sharing the cache and everything downstream of them. In the
    /// field that was a 45-minute stall with every worker idle, behind a cache
    /// whose artifact reads had already timed out and tripped the breaker: the
    /// scratch path went around both.
    ///
    /// Paused time, so the bound is checked without waiting it out: the clock
    /// jumps to the next timer whenever the runtime is idle. Without a bound on
    /// the remote read the only timer left is the guard's, and the test fails
    /// on it instead of hanging.
    #[tokio::test(start_paused = true)]
    async fn a_wedged_remote_starts_the_scratch_cold_instead_of_hanging() {
        for at in [WedgeAt::List, WedgeAt::Meta, WedgeAt::Snapshot] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let (mut engine, _rec) = recording_engine(tmp.path());
            let meta = borsh::to_vec(&crate::engine::scratch_remote::SnapshotMeta {
                format: crate::engine::scratch_remote::SNAPSHOT_FORMAT,
                scope: String::new(),
                generation: 1,
                parent_scope: String::new(),
                parent_generation: 0,
                bytes: 1,
                heph_version: "test".into(),
                producer: String::new(),
                content_hash: "abc".into(),
                produced_at: "/elsewhere".into(),
            })
            .expect("encode meta");
            let home = engine.home.to_path_buf();
            Arc::get_mut(&mut engine)
                .expect("engine is not shared yet")
                .remote_caches = crate::engine::RemoteCacheSet::backend_slot(
                Arc::new(WedgedRemote { at, meta }),
                home,
            );
            let rs = engine.new_state_with_events(true, None);
            let mut r = resolved(Access::Exclusive);
            r.def.remote = true;

            let started = tokio::time::Instant::now();
            let (dir, prepared) = tokio::time::timeout(
                std::time::Duration::from_secs(30 * 60),
                engine.prepare_scratch_dir(&rs, "//app:a", &r.slot(), &r, false),
            )
            .await
            .unwrap_or_else(|_| panic!("wedged at {at:?}: the prepare must not hang"))
            .expect("a dead remote is a cold cache, not a failed build");

            assert_eq!(prepared, Prepared::Cold, "wedged at {at:?}");
            assert!(dir.is_dir(), "wedged at {at:?}: the mount point must exist");
            let waited = started.elapsed();
            assert!(
                waited <= std::time::Duration::from_secs(2 * 60),
                "wedged at {at:?}: one wedged request is one metadata timeout, waited {waited:?}",
            );
        }
    }
}
